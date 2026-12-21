//! Bitbucket Cloud wiring of the daemon (SCM design §21.11, slice
//! 13-bbc-e): `kind = "bbc"` config refusals, and the sync role's
//! inventory and permission round against the scm crate's recorded
//! fixture through a strict replay transport (no network). What a
//! principal may read is checked with the same rules `SyncedVisibility`
//! applies ([`evaluate`] over the store's facts): pending → granted,
//! deny evidence → suspended, public → private → pending, unreadable
//! permissions → unsynced.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lanternfish_daemon::config::Config;
use lanternfish_daemon::engine::inventory;
use lanternfish_daemon::identity::{self, NoResolver};
use lanternfish_daemon::sync::HostSync;
use lanternfish_daemon::visibility::{SyncedConfig, evaluate};
use lanternfish_scm::gitx::GitOptions;
use lanternfish_scm::host::BoxFut;
use lanternfish_scm::http::{
    Method, ReplayKey, ReplayTransport, Request, Response, Transport, TransportError,
};
use lanternfish_scm::model::{AclUnit, HostId, HostRepoId, PrincipalId, RepoKey, UnixMillis};
use lanternfish_scm::store::{PermState, RepoState, Store};

mod enrolled_link;
mod log_sink;
mod rename_stand;

/// One permission round with a fresh budget (no throttle carried over).
/// A test that needs the loop's budget across rounds keeps its own
/// (`bbc_throttled_sweep_is_deferred_not_looped`).
fn round(store: &mut Store, hs: &HostSync, repo_due: bool, user_due: bool) -> anyhow::Result<()> {
    let mut budget = hs.budget()?;
    lanternfish_daemon::engine::perm_round(
        store,
        hs,
        repo_due,
        user_due,
        &mut budget,
        &std::sync::atomic::AtomicBool::new(false),
    )
}

const API: &str = "https://api.bbc.example.test";

fn stand() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../lanternfish-scm/tests/fixtures/bbcloud/stand.json"
    ))
    .unwrap()
}

fn uuid_of(kind: &str, name: &str) -> String {
    stand()[kind][name].as_str().unwrap().to_string()
}

fn enc(u: &str) -> String {
    u.replace('{', "%7B").replace('}', "%7D")
}

/// The scm fixture as a strict replay transport, matched per identity on
/// the `Authorization` value.
fn replay() -> ReplayTransport {
    replay_with(|_| {})
}

/// [`replay`] over a copy of the fixture edited by `edit`.
fn replay_with(edit: impl Fn(&mut serde_json::Value)) -> ReplayTransport {
    let mut v = stand();
    edit(&mut v);
    let mut t = ReplayTransport::new(API);
    for e in v["exchanges"].as_array().unwrap() {
        let headers = e["headers"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.as_str().unwrap().to_string()))
            .collect();
        t.add(
            ReplayKey {
                method: if e["method"] == "POST" {
                    Method::Post
                } else {
                    Method::Get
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
    for l in ["inv", "perms", "hooks", "alice", "bob"] {
        t.label_auth(&format!("Bearer {l}-token"), l);
    }
    t
}

/// A transport whose replay can be swapped between rounds.
#[derive(Debug)]
struct Swap(Mutex<Arc<ReplayTransport>>);

impl Transport for Swap {
    fn origin(&self) -> &str {
        API
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        let t = self.0.lock().unwrap().clone();
        Box::pin(async move { t.send(req).await })
    }
}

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
id = "bbc"
kind = "bbc"
base_url = "{API}"

[host.sync_identity]
cred_kind = "api_token"
secret = "file:{perms}"

[host.bbc]
workspaces = ["acme", "beta"]
git_base = "https://bbc.example.test"
page_len = 2

[host.bbc.inventory_identity]
cred_kind = "access_token"
secret = "file:{inv}"

[[host.bbc.user_token]]
account = "{alice_uuid}"
secret = "file:{alice}"

[[host.bbc.user_token]]
account = "{bob_uuid}"
secret = "file:{bob}"

[[principal]]
id = "alice"
links = {{ bbc = {{ id = "{alice_uuid}" }} }}

[[principal]]
id = "bob"
links = {{ bbc = {{ id = "{bob_uuid}" }} }}

[[principal]]
id = "dave"
links = {{ bbc = {{ id = "{dave_uuid}" }} }}
"#,
        data = dir.join("data").display(),
        tokens = secret(dir, "tokens.json", "{\"tokens\":[]}"),
        perms = secret(dir, "perms", "perms-token\n"),
        inv = secret(dir, "inv", "inv-token\n"),
        alice = secret(dir, "alice", "alice-token\n"),
        bob = secret(dir, "bob", "bob-token\n"),
        alice_uuid = uuid_of("accounts", "alice"),
        bob_uuid = uuid_of("accounts", "bob"),
        dave_uuid = uuid_of("accounts", "dave"),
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

#[test]
fn bbc_config_is_validated() {
    let _log = log_sink::shared();
    let dir = tempfile::tempdir().unwrap();
    let good = config_text(dir.path());
    let c = check(&good).unwrap();
    assert_eq!(c.hosts[0].bbc.as_ref().unwrap().workspaces.len(), 2);
    assert!(c.hosts[0].bbc.as_ref().unwrap().user_listing_denies);
    let alice = uuid_of("accounts", "alice");
    for (from, to, needle) in [
        (
            "cred_kind = \"api_token\"",
            "cred_kind = \"app_password\"",
            "app passwords were removed",
        ),
        (
            "cred_kind = \"api_token\"",
            "cred_kind = \"access_token\"",
            "sync_identity.cred_kind",
        ),
        (
            "workspaces = [\"acme\", \"beta\"]",
            "workspaces = []",
            "must not be empty",
        ),
        (
            "workspaces = [\"acme\", \"beta\"]",
            "workspaces = [\"acme\", \"ACME\"]",
            "invalid or repeated",
        ),
        (
            "git_base = \"https://bbc.example.test\"",
            "git_base = \"http://bbc.example.test\"",
            "bare https origin",
        ),
        (
            "page_len = 2\n",
            "page_len = 2\nworkspace_uuids = { gamma = \"{c0000000-0000-4000-8000-00000000000c}\" }\n",
            "not a configured workspace",
        ),
        (
            "page_len = 2\n",
            "page_len = 2\nworkspace_uuids = { acme = \"acme\" }\n",
            "must be a uuid",
        ),
        (
            "page_len = 2\n",
            "page_len = 2\nworkspace_uuids = { acme = \"{c0000000-0000-4000-8000-00000000000c}\", beta = \"{C0000000-0000-4000-8000-00000000000C}\" }\n",
            "pins two workspaces to one uuid",
        ),
        (
            &format!("links = {{ bbc = {{ id = \"{alice}\" }} }}"),
            "links = { bbc = \"alice\" }",
            "by username",
        ),
        (
            &format!("links = {{ bbc = {{ id = \"{alice}\" }} }}"),
            &format!(
                "links = {{ bbc = {{ id = \"{}\" }} }}",
                alice.to_ascii_uppercase()
            ),
            "canonical Bitbucket",
        ),
        (
            &format!("account = \"{alice}\""),
            &format!("account = \"{}\"", alice.trim_matches(['{', '}'])),
            "not a canonical uuid",
        ),
        (
            &format!("account = \"{alice}\"\n"),
            &format!("account = \"{alice}\"\nscopes = [\"account\"]\n"),
            "`repository` scope",
        ),
    ] {
        assert!(good.contains(from), "{from}");
        refused(&good.replacen(from, to, 1), needle);
    }
    // `[host.bbc]` is for bbc hosts only; a bbc sync host needs it.
    let gitea = good.replacen("kind = \"bbc\"", "kind = \"gitea\"", 1);
    refused(&gitea, "is for kind \"bbc\" only");
    let start = good.find("[host.bbc]").unwrap();
    let end = good.find("[[principal]]").unwrap();
    let mut without = good.clone();
    without.replace_range(start..end, "");
    refused(&without, "[host.bbc] (workspaces) is required");
}

struct Fx {
    _dir: tempfile::TempDir,
    store_path: std::path::PathBuf,
    swap: Arc<Swap>,
    hs: HostSync,
    store: Store,
}

fn fx() -> Fx {
    fx_git(|d| GitOptions::new(d.join("tmp")))
}

/// [`fx`] with the git options `git` gives for the fixture's directory.
fn fx_git(git: impl FnOnce(&Path) -> GitOptions) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let cfg = check(&config_text(dir.path())).unwrap();
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let swap = Arc::new(Swap(Mutex::new(Arc::new(replay()))));
    let hs = HostSync::bbc(&cfg, &cfg.hosts[0], swap.clone(), git(dir.path())).unwrap();
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    Fx {
        store_path: cfg.store_path(),
        _dir: dir,
        swap,
        hs,
        store,
    }
}

impl Fx {
    /// The repos `p` may read now, by repo name.
    fn readable(&self, p: &str) -> Vec<String> {
        let facts = self.store.perm_facts(&PrincipalId(p.into())).unwrap();
        let cfg = SyncedConfig {
            max_staleness: Duration::from_secs(86_400),
            host_max_staleness: Default::default(),
            public_visible_to_all: false,
            cache_ttl: Duration::from_secs(1),
            mirrors_root: self._dir.path().join("mirrors"),
        };
        let names: std::collections::BTreeMap<String, String> = ["app", "lib", "tools", "site"]
            .iter()
            .map(|n| (uuid_of("repos", n), n.to_string()))
            .collect();
        let mut out: Vec<String> = evaluate(&facts, UnixMillis::now(), &cfg)
            .units
            .keys()
            .map(|u| names[u.repo().repo.as_str()].clone())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    fn state(&self, name: &str) -> (RepoState, PermState) {
        let r = self.store.repo(&key(name)).unwrap().unwrap();
        (r.state, r.perm_state)
    }
}

fn key(name: &str) -> RepoKey {
    RepoKey::new(
        HostId::new("bbc").unwrap(),
        HostRepoId::new(uuid_of("repos", name)).unwrap(),
    )
}

fn json(code: u16, v: serde_json::Value) -> Response {
    Response {
        status: code,
        headers: vec![],
        body: serde_json::to_vec(&v).unwrap(),
    }
}

#[test]
fn bbc_round_pending_granted_suspended_narrowed() {
    let _log = log_sink::shared();
    let mut f = fx();
    // The loop runs as the inventory identity; the budget is the
    // adapter's own buckets.
    assert_eq!(f.hs.identity.id.0, "inventory");
    f.hs.budget().unwrap();

    // Inventory alone: every repo arrives pending (S1), nobody reads.
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    for n in ["app", "lib", "tools", "site"] {
        assert_eq!(f.state(n), (RepoState::Active, PermState::Pending), "{n}");
    }
    assert!(f.readable("alice").is_empty());

    // Repo sweep only: effective rows grant (group access folded in).
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(f.state("app").1, PermState::Ok);
    // Linked principals read the public `lib` through `Anonymous`.
    assert_eq!(f.readable("alice"), ["app", "lib", "site"]);
    assert_eq!(f.readable("bob"), ["app", "lib"]);
    assert_eq!(f.readable("dave"), ["lib"]);
    // `tools`: no granting row, committed incomplete, nobody reads it.
    assert_eq!(f.state("tools").1, PermState::Ok);
    assert!(
        !["alice", "bob", "dave"]
            .iter()
            .any(|p| f.readable(p).contains(&"tools".to_string()))
    );

    // User round: bob's own token lists no private repo, so the sweep's
    // grant on `app` is suspended (never deleted); alice keeps hers.
    round(&mut f.store, &f.hs, false, true).unwrap();
    assert_eq!(f.readable("bob"), ["lib"]);
    assert_eq!(f.readable("alice"), ["app", "lib", "site"]);
    let app = AclUnit::Repo { repo: key("app") };
    assert_eq!(
        f.store.suspensions(&app).unwrap(),
        vec![("account".to_string(), uuid_of("accounts", "bob"))]
    );
    // The next repo sweep still grants bob (the source the evidence
    // contradicts): it must not lift the suspension.
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(f.readable("bob"), ["lib"]);
    // A failed user sync (token rejected) leaves it in place.
    let mut t = replay();
    t.add(
        ReplayKey {
            method: Method::Get,
            path_and_query: "/2.0/user".into(),
            sudo: Some("bob".into()),
        },
        json(401, serde_json::json!({})),
    );
    *f.swap.0.lock().unwrap() = Arc::new(t);
    round(&mut f.store, &f.hs, false, true).unwrap();
    assert_eq!(f.readable("bob"), ["lib"]);
    // Bob's own listing names `app` again: lifted.
    let acme = enc(&uuid_of("workspaces", "acme"));
    let t = replay_with(|v| {
        let app_page = v["exchanges"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["sudo"] == "alice" && e["path"].as_str().unwrap().contains(&acme))
            .unwrap()["body"]
            .clone();
        for e in v["exchanges"].as_array_mut().unwrap() {
            if e["sudo"] == "bob" && e["path"].as_str().unwrap().contains(&acme) {
                e["body"] = app_page.clone();
            }
        }
    });
    *f.swap.0.lock().unwrap() = Arc::new(t);
    round(&mut f.store, &f.hs, false, true).unwrap();
    assert_eq!(f.readable("bob"), ["app", "lib"]);
    assert!(f.store.suspensions(&app).unwrap().is_empty());
    *f.swap.0.lock().unwrap() = Arc::new(replay());

    // `lib` turns private in the listing: pending at once, `Anonymous`
    // gone, before any permission call.
    let ws = uuid_of("workspaces", "acme");
    let t = replay_with(|v| {
        for e in v["exchanges"].as_array_mut().unwrap() {
            if let Some(rows) = e["body"]["values"].as_array_mut() {
                for r in rows {
                    if r["slug"] == "lib" {
                        r["is_private"] = true.into();
                    }
                }
            }
        }
    });
    *f.swap.0.lock().unwrap() = Arc::new(t);
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    assert_eq!(f.state("lib").1, PermState::Pending);
    assert_eq!(f.readable("dave"), Vec::<String>::new());

    // The permission endpoint stops answering for the sync account:
    // every acme repo becomes unsynced (deny), beta is untouched.
    let mut t = replay();
    t.add(
        ReplayKey {
            method: Method::Get,
            path_and_query: format!(
                "/2.0/workspaces/{}/permissions/repositories?pagelen=2&sort=repository.created_on&page=1",
                enc(&ws)
            ),
            sudo: Some("perms".into()),
        },
        json(
            403,
            serde_json::json!({"type": "error", "error": {"message": "Forbidden"}}),
        ),
    );
    *f.swap.0.lock().unwrap() = Arc::new(t);
    round(&mut f.store, &f.hs, true, false).unwrap();
    for n in ["app", "lib", "tools"] {
        assert_eq!(f.state(n).0, RepoState::Unsynced, "{n}");
    }
    assert_eq!(f.state("site").0, RepoState::Active);
    assert_eq!(f.readable("alice"), ["site"]);
}

// ---- restart, retraction and suspension regressions --------------------

/// Another `HostSync` over `f`'s store and config dir, as after a restart
/// (the adapter's in-memory repo locations are empty), with config text
/// edited by `edit`.
fn restart(f: &Fx, t: ReplayTransport, edit: impl Fn(String) -> String) -> (Arc<Swap>, HostSync) {
    let cfg = check(&edit(config_text(f._dir.path()))).unwrap();
    let swap = Arc::new(Swap(Mutex::new(Arc::new(t))));
    let hs = HostSync::bbc(
        &cfg,
        &cfg.hosts[0],
        swap.clone(),
        GitOptions::new(f._dir.path().join("tmp")),
    )
    .unwrap();
    (swap, hs)
}

impl Fx {
    fn readable_at(&self, p: &str, now: UnixMillis) -> Vec<String> {
        let facts = self.store.perm_facts(&PrincipalId(p.into())).unwrap();
        let cfg = SyncedConfig {
            max_staleness: Duration::from_secs(86_400),
            host_max_staleness: Default::default(),
            public_visible_to_all: false,
            cache_ttl: Duration::from_secs(1),
            mirrors_root: self._dir.path().join("mirrors"),
        };
        let names: std::collections::BTreeMap<String, String> = ["app", "lib", "tools", "site"]
            .iter()
            .map(|n| (uuid_of("repos", n), n.to_string()))
            .collect();
        let mut out: Vec<String> = evaluate(&facts, now, &cfg)
            .units
            .keys()
            .map(|u| names[u.repo().repo.as_str()].clone())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    fn last_sweep(&self) -> Option<UnixMillis> {
        self.store
            .perm_facts(&PrincipalId("alice".into()))
            .unwrap()
            .hosts[&HostId::new("bbc").unwrap()]
            .last_repo_sweep
    }

    fn setup(&mut self) {
        let mut unlisted = Default::default();
        inventory(&mut self.store, &self.hs, UnixMillis::now(), &mut unlisted)
            .unwrap()
            .unwrap();
        round(&mut self.store, &self.hs, true, true).unwrap();
    }
}

/// R124 B1 (control): an enrolled link (`principal add`, a store row, not
/// in the config) is probed by the real user round: `carol` has no
/// delegated token, so her round writes the complete, empty user snapshot
/// (R78). A revoked enrolled link (`owner`) is not probed.
#[test]
fn r124_enrolled_links_get_user_rounds() {
    let _log = log_sink::shared();
    let mut f = fx();
    let cfg = check(&config_text(f._dir.path())).unwrap();
    f.setup();
    let carol = uuid_of("accounts", "carol");
    let owner = uuid_of("accounts", "owner");
    assert!(enrolled_link::user_snap(&f.store, "bbc", &carol).is_none());
    enrolled_link::enroll(&mut f.store, &cfg, "carol", "bbc", &carol);
    enrolled_link::enroll(&mut f.store, &cfg, "owner", "bbc", &owner);
    enrolled_link::revoke(&mut f.store, &cfg, "owner");
    round(&mut f.store, &f.hs, false, true).unwrap();
    let s = enrolled_link::user_snap(&f.store, "bbc", &carol).expect("carol was not probed");
    assert!(s.complete);
    assert!(
        enrolled_link::user_snap(&f.store, "bbc", &owner).is_none(),
        "a revoked enrolled link was probed"
    );
    assert!(enrolled_link::probed(&f.store, "carol", "bbc"));
}

fn add(t: &mut ReplayTransport, sudo: &str, path: String, code: u16) {
    t.add(
        ReplayKey {
            method: Method::Get,
            path_and_query: path,
            sudo: Some(sudo.into()),
        },
        json(
            code,
            serde_json::json!({"type": "error", "error": {"message": "x"}}),
        ),
    );
}

fn acme_listing_page1() -> String {
    format!(
        "/2.0/repositories/{}?pagelen=2&sort=created_on&page=1",
        enc(&uuid_of("workspaces", "acme"))
    )
}

/// R110: one workspace failing no longer fails the listing; a test of a
/// failed listing fails both.
fn beta_listing_page1() -> String {
    format!(
        "/2.0/repositories/{}?pagelen=2&sort=created_on&page=1",
        enc(&uuid_of("workspaces", "beta"))
    )
}

fn acme_perm_sweep_page1() -> String {
    format!(
        "/2.0/workspaces/{}/permissions/repositories?pagelen=2&sort=repository.created_on&page=1",
        enc(&uuid_of("workspaces", "acme"))
    )
}

/// After a restart, a failed listing leaves the adapter without repo
/// locations: a refused permission sweep must still fail closed, and a
/// sweep that answers must not count as complete.
#[test]
fn bbc_restart_without_a_listing_fails_closed() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    assert_eq!(f.readable("alice"), ["app", "lib", "site"]);
    let before = f.last_sweep().unwrap();

    // Listing fails (5xx), sweep answers: nothing re-read, so the host's
    // permission freshness must not advance.
    let mut t = replay();
    add(&mut t, "inv", acme_listing_page1(), 500);
    add(&mut t, "inv", beta_listing_page1(), 500);
    let (_s, hs) = restart(&f, t, |s| s);
    assert_eq!(
        lanternfish_daemon::engine::bbc_seed(&f.store, &hs).unwrap(),
        4
    );
    let mut unlisted = Default::default();
    assert!(
        inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
            .unwrap()
            .is_none()
    );
    round(&mut f.store, &hs, true, false).unwrap();
    assert_eq!(f.last_sweep(), Some(before));
    assert_eq!(f.readable("alice"), ["app", "lib", "site"]);

    // Listing fails and the sweep is refused: every acme repo unsynced
    // (placed by the seed), beta's `site` untouched.
    let mut t = replay();
    add(&mut t, "inv", acme_listing_page1(), 500);
    add(&mut t, "inv", beta_listing_page1(), 500);
    add(&mut t, "perms", acme_perm_sweep_page1(), 403);
    let (_s, hs) = restart(&f, t, |s| s);
    lanternfish_daemon::engine::bbc_seed(&f.store, &hs).unwrap();
    let mut unlisted = Default::default();
    assert!(
        inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
            .unwrap()
            .is_none()
    );
    round(&mut f.store, &hs, true, false).unwrap();
    for n in ["app", "lib", "tools"] {
        assert_eq!(f.state(n).0, RepoState::Unsynced, "{n}");
    }
    assert_eq!(f.state("site").0, RepoState::Active);
    assert_eq!(f.readable("alice"), ["site"]);

    // Without a seed (an unplaceable repo): refused sweep of acme fails
    // every unplaced repo closed, `site` included.
    let mut t = replay();
    add(&mut t, "inv", acme_listing_page1(), 500);
    add(&mut t, "inv", beta_listing_page1(), 500);
    add(&mut t, "perms", acme_perm_sweep_page1(), 403);
    let (_s, hs) = restart(&f, t, |s| s);
    let mut unlisted = Default::default();
    inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted).unwrap();
    round(&mut f.store, &hs, true, false).unwrap();
    assert_eq!(f.state("site").0, RepoState::Unsynced);
    assert!(f.readable("alice").is_empty());
}

/// The fixture with `site` moved from workspace `beta` to `acme` (the
/// last row of acme's second listing page).
fn site_moved_to_acme(v: &mut serde_json::Value) {
    let acme = enc(&uuid_of("workspaces", "acme"));
    let beta = enc(&uuid_of("workspaces", "beta"));
    let ex = v["exchanges"].as_array_mut().unwrap();
    let mut site = serde_json::Value::Null;
    for e in ex.iter_mut() {
        let p = e["path"].as_str().unwrap().to_string();
        if e["sudo"] == "inv" && p.starts_with(&format!("/2.0/repositories/{beta}?pagelen=2")) {
            site = e["body"]["values"][0].clone();
            e["body"]["values"] = serde_json::json!([]);
            e["body"]["size"] = 0.into();
        }
    }
    site["full_name"] = "acme/site".into();
    site["workspace"] = serde_json::json!({
        "slug": "acme", "type": "workspace", "uuid": uuid_of("workspaces", "acme")
    });
    for e in ex.iter_mut() {
        let p = e["path"].as_str().unwrap().to_string();
        if e["sudo"] == "inv" && p.starts_with(&format!("/2.0/repositories/{acme}?pagelen=2")) {
            e["body"]["size"] = 4.into();
            if p.ends_with("page=2") {
                e["body"]["values"]
                    .as_array_mut()
                    .unwrap()
                    .push(site.clone());
            }
        }
    }
}

/// A workspace move made while the daemon was down is seen on the first
/// listing after the restart (the seed is the previous location), and
/// the repo's permissions are pending before anything is fetched.
#[test]
fn bbc_workspace_move_during_downtime_resets_permissions() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    assert!(f.readable("alice").contains(&"site".to_string()));
    let (_s, hs) = restart(&f, replay_with(site_moved_to_acme), |s| s);
    lanternfish_daemon::engine::bbc_seed(&f.store, &hs).unwrap();
    let mut unlisted = Default::default();
    inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    lanternfish_daemon::engine::bbc_moves(&mut f.store, &hs).unwrap();
    assert_eq!(f.state("site"), (RepoState::Active, PermState::Pending));
    assert!(!f.readable("alice").contains(&"site".to_string()));
}

/// R110 (audit A1): the reset of a workspace move is written with the new
/// location, not left to the in-memory move queue. If the sync role ends
/// between the inventory and `bbc_moves`, the restart's seed already says
/// the new workspace and no move is seen again: the repo must already be
/// pending, so the old workspace's grants never serve it.
#[test]
fn bbc_workspace_move_reset_survives_a_lost_move_queue() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    assert!(f.readable("alice").contains(&"site".to_string()));
    let (_s, hs) = restart(&f, replay_with(site_moved_to_acme), |s| s);
    lanternfish_daemon::engine::bbc_seed(&f.store, &hs).unwrap();
    let mut unlisted = Default::default();
    inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    // The role ends here: `bbc_moves` never runs, the queue is lost.
    drop(hs);
    assert_eq!(f.state("site"), (RepoState::Active, PermState::Pending));
    assert!(!f.readable("alice").contains(&"site".to_string()));
    // After the restart the seed places `site` in acme: no move again,
    // and it stays pending.
    let (_s, hs) = restart(&f, replay_with(site_moved_to_acme), |s| s);
    lanternfish_daemon::engine::bbc_seed(&f.store, &hs).unwrap();
    let mut unlisted = Default::default();
    inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    lanternfish_daemon::engine::bbc_moves(&mut f.store, &hs).unwrap();
    assert_eq!(f.state("site"), (RepoState::Active, PermState::Pending));
    assert!(!f.readable("alice").contains(&"site".to_string()));
}

/// The fixture with `app` moved to another project in its workspace,
/// in the listing and in the repo read.
fn app_moved_project(v: &mut serde_json::Value) {
    let app = uuid_of("repos", "app");
    let p2 = serde_json::json!({
        "key": "P9", "type": "project", "uuid": "{c0000000-0000-4000-8000-000000000099}"
    });
    for e in v["exchanges"].as_array_mut().unwrap() {
        let b = &mut e["body"];
        if b["uuid"] == app.as_str() {
            b["project"] = p2.clone();
        }
        if let Some(rows) = b["values"].as_array_mut() {
            for r in rows {
                if r["uuid"] == app.as_str() {
                    r["project"] = p2.clone();
                }
            }
        }
    }
}

fn app_perm_rows_page1() -> String {
    format!(
        "/2.0/workspaces/{}/permissions/repositories/{}?pagelen=2&page=1",
        enc(&uuid_of("workspaces", "acme")),
        enc(&uuid_of("repos", "app"))
    )
}

/// R110 (audit A2, A4): a project move queues a per-repo permission sync.
/// If that sync answers `PermsUnreadable` (403 under the perms identity),
/// the repo fails closed (`unsynced`), as the sweep and the other hosts
/// do, rather than keep serving the old project's grants.
#[test]
fn bbc_project_moved_repo_with_unreadable_perms_is_unsynced() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    assert!(f.readable("alice").contains(&"app".to_string()));
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(app_moved_project));
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    lanternfish_daemon::engine::bbc_moves(&mut f.store, &f.hs).unwrap();
    // A project move keeps the grants until the per-repo sync (§21.3).
    assert_eq!(f.state("app"), (RepoState::Active, PermState::Ok));
    let mut t = replay_with(app_moved_project);
    add(&mut t, "perms", app_perm_rows_page1(), 403);
    let t = Arc::new(t);
    *f.swap.0.lock().unwrap() = t.clone();
    round(&mut f.store, &f.hs, false, false).unwrap();
    assert!(
        perm_calls(&t).contains(&app_perm_rows_page1()),
        "{:?}",
        perm_calls(&t)
    );
    assert_eq!(f.state("app").0, RepoState::Unsynced);
    assert!(!f.readable("alice").contains(&"app".to_string()));
}

/// R110 (audit A2, A4): any other failed per-repo sync of a moved repo
/// keeps it queued, so the next round asks again instead of dropping the
/// resync until the next bulk sweep.
#[test]
fn bbc_project_moved_repo_whose_sync_fails_is_asked_again() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(app_moved_project));
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    lanternfish_daemon::engine::bbc_moves(&mut f.store, &f.hs).unwrap();
    let mut t = replay_with(app_moved_project);
    add(&mut t, "perms", app_perm_rows_page1(), 500);
    let t = Arc::new(t);
    *f.swap.0.lock().unwrap() = t.clone();
    round(&mut f.store, &f.hs, false, false).unwrap();
    assert!(perm_calls(&t).contains(&app_perm_rows_page1()));
    let t2 = Arc::new(replay_with(app_moved_project));
    *f.swap.0.lock().unwrap() = t2.clone();
    round(&mut f.store, &f.hs, false, false).unwrap();
    assert!(
        perm_calls(&t2).contains(&app_perm_rows_page1()),
        "the moved repo was dropped from the retarget queue: {:?}",
        perm_calls(&t2)
    );
}

/// R110 (audit A5): a 404 on the workspace permission sweep (the perms
/// account no longer sees the workspace) fails that workspace closed, as
/// a 403 does; the other workspace is untouched.
#[test]
fn bbc_sweep_404_fails_the_workspace_closed() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let mut t = replay();
    add(&mut t, "perms", acme_perm_sweep_page1(), 404);
    *f.swap.0.lock().unwrap() = Arc::new(t);
    round(&mut f.store, &f.hs, true, false).unwrap();
    for n in ["app", "lib", "tools"] {
        assert_eq!(f.state(n).0, RepoState::Unsynced, "{n}");
    }
    assert_eq!(f.state("site").0, RepoState::Active);
    assert_eq!(f.readable("alice"), ["site"]);
}

/// R110 (audit A3): a transient failure listing one workspace no longer
/// stops discovery in the others. acme's listing answers 500; beta's
/// `site` is still discovered (pending, nobody reads it yet).
#[test]
fn bbc_one_failing_workspace_does_not_stop_discovery_in_the_others() {
    let _log = log_sink::shared();
    let mut f = fx();
    let mut t = replay();
    add(&mut t, "inv", acme_listing_page1(), 500);
    *f.swap.0.lock().unwrap() = Arc::new(t);
    let mut unlisted = Default::default();
    let keys = inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .expect("beta was listed");
    assert_eq!(keys, vec![key("site")]);
    assert_eq!(f.state("site"), (RepoState::Active, PermState::Pending));
    assert!(f.store.repo(&key("app")).unwrap().is_none());
}

/// R110 (audit A3): only a workspace whose listing completed is upserted.
/// acme's page 2 fails: the rows its page 1 gave are not stored either,
/// and beta's `site` is.
#[test]
fn bbc_a_workspace_failing_on_page_two_upserts_none_of_its_rows() {
    let _log = log_sink::shared();
    let mut f = fx();
    let mut t = replay();
    add(
        &mut t,
        "inv",
        acme_listing_page1().replace("page=1", "page=2"),
        500,
    );
    *f.swap.0.lock().unwrap() = Arc::new(t);
    let mut unlisted = Default::default();
    let keys = inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .expect("beta was listed");
    assert_eq!(keys, vec![key("site")]);
    for n in ["app", "lib", "tools"] {
        assert!(f.store.repo(&key(n)).unwrap().is_none(), "{n}");
    }
    assert_eq!(f.state("site"), (RepoState::Active, PermState::Pending));
}

/// R110 review LOW-5: the last workspace failing (no workspace follows)
/// ends the listing partial: acme is listed, `site` is not stored, and
/// nothing stored becomes `gone`.
#[test]
fn bbc_the_last_workspace_failing_leaves_a_partial_listing() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let mut t = replay();
    add(&mut t, "inv", beta_listing_page1(), 500);
    *f.swap.0.lock().unwrap() = Arc::new(t);
    let mut unlisted = Default::default();
    let keys = inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .expect("acme was listed");
    assert_eq!(keys, vec![key("app"), key("lib"), key("tools")]);
    for n in ["app", "lib", "tools", "site"] {
        assert_eq!(f.state(n).0, RepoState::Active, "{n}");
    }
}

/// R110 review LOW-5: a transient failure of a workspace's uuid lookup
/// (its slug is not pinned yet) skips that workspace only.
#[test]
fn bbc_a_transient_uuid_lookup_failure_skips_that_workspace_only() {
    let _log = log_sink::shared();
    let mut f = fx();
    let mut t = replay();
    add(&mut t, "inv", "/2.0/workspaces/acme".into(), 500);
    *f.swap.0.lock().unwrap() = Arc::new(t);
    let mut unlisted = Default::default();
    let keys = inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .expect("beta was listed");
    assert_eq!(keys, vec![key("site")]);
    assert!(f.store.repo(&key("app")).unwrap().is_none());
}

/// R110 review LOW-5: a malformed page answer (a row naming another
/// workspace) is a `Protocol` answer for that workspace's pages only: it
/// is skipped, not host-wide.
#[test]
fn bbc_a_malformed_page_skips_its_workspace_only() {
    let _log = log_sink::shared();
    let mut f = fx();
    let acme_p1 = acme_listing_page1();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(|v| {
        for e in v["exchanges"].as_array_mut().unwrap() {
            if e["sudo"] == "inv" && e["path"] == acme_p1.as_str() {
                e["body"]["values"][0]["workspace"]["slug"] = "beta".into();
                e["body"]["values"][0]["full_name"] = "beta/app".into();
            }
        }
    }));
    let mut unlisted = Default::default();
    let keys = inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .expect("beta was listed");
    assert_eq!(keys, vec![key("site")]);
    assert!(f.store.repo(&key("app")).unwrap().is_none());
}

/// R110 review LOW-1: a workspace that fails on page two is stored exactly
/// as before even when page one showed a project move. The adapter has
/// learned that move (it only reads pages), so the retarget runs and may
/// only narrow: no reader gains a repo, and the stored row is untouched.
#[test]
fn bbc_a_page_two_failure_after_a_page_one_move_stores_nothing_new() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let before = format!("{:?}", f.store.repo(&key("app")).unwrap().unwrap());
    let readable = f.readable("alice");
    let mut t = replay_with(app_moved_project);
    add(
        &mut t,
        "inv",
        acme_listing_page1().replace("page=1", "page=2"),
        500,
    );
    *f.swap.0.lock().unwrap() = Arc::new(t);
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .expect("beta was listed");
    assert_eq!(
        format!("{:?}", f.store.repo(&key("app")).unwrap().unwrap()),
        before,
        "the failed workspace's stored row changed"
    );
    lanternfish_daemon::engine::bbc_moves(&mut f.store, &f.hs).unwrap();
    let after = f.readable("alice");
    assert!(
        after.iter().all(|n| readable.contains(n)),
        "a reader gained a repo: {readable:?} -> {after:?}"
    );
}

/// R110 (audit A3): the repos of a workspace whose listing failed are
/// not missed: however many listings fail, none becomes `gone`, and the
/// other workspace's repos stay as listed.
#[test]
fn bbc_a_failing_workspace_keeps_its_stored_repos() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let mut t = replay();
    add(&mut t, "inv", acme_listing_page1(), 500);
    *f.swap.0.lock().unwrap() = Arc::new(t);
    let mut unlisted = Default::default();
    for _ in 0..3 {
        inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted).unwrap();
    }
    for n in ["app", "lib", "tools", "site"] {
        assert_eq!(f.state(n).0, RepoState::Active, "{n}");
    }
}

/// An incomplete user listing (it names a repo the inventory does not
/// know) is no evidence about a repo it omits: it must not lift that
/// user's earlier suspension.
#[test]
fn bbc_incomplete_user_listing_keeps_suspensions() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let app = AclUnit::Repo { repo: key("app") };
    assert_eq!(f.readable("bob"), ["lib"]);
    assert_eq!(f.store.suspensions(&app).unwrap().len(), 1);
    let beta = enc(&uuid_of("workspaces", "beta"));
    let t = replay_with(|v| {
        for e in v["exchanges"].as_array_mut().unwrap() {
            if e["sudo"] == "bob" && e["path"].as_str().unwrap().contains(&beta) {
                e["body"] = serde_json::json!({"pagelen": 2, "size": 1, "page": 1, "values": [
                    {"uuid": "{d0000000-0000-4000-8000-0000000000fe}", "slug": "new",
                     "full_name": "beta/new", "is_private": true}
                ]});
            }
        }
    });
    *f.swap.0.lock().unwrap() = Arc::new(t);
    round(&mut f.store, &f.hs, false, true).unwrap();
    let bob = lanternfish_scm::model::SnapshotScope::User {
        account: lanternfish_scm::model::HostAccount {
            host: HostId::new("bbc").unwrap(),
            account: uuid_of("accounts", "bob"),
        },
    };
    assert!(!f.store.current_snapshot(&bob).unwrap().unwrap().complete);
    assert_eq!(f.store.suspensions(&app).unwrap().len(), 1);
    assert_eq!(f.readable("bob"), ["lib"]);
}

/// Grants only a user's own listing gave: retracted when that listing is
/// refused (403/404) or the token is removed; aged (D4) on a 401.
#[test]
fn bbc_user_scope_grants_are_retracted_or_age() {
    let _log = log_sink::shared();
    let beta = enc(&uuid_of("workspaces", "beta"));
    // The beta sweep grants nobody on `site`: alice reads it only through
    // her own listing.
    let no_beta_rows = |v: &mut serde_json::Value| {
        for e in v["exchanges"].as_array_mut().unwrap() {
            let p = e["path"].as_str().unwrap();
            if e["sudo"] == "perms"
                && p.starts_with(&format!(
                    "/2.0/workspaces/{beta}/permissions/repositories?pagelen=2"
                ))
            {
                e["body"]["values"] = serde_json::json!([]);
                e["body"]["size"] = 0.into();
            }
        }
    };
    let alice_beta =
        format!("/2.0/repositories/{beta}?q=is_private%3Dtrue&pagelen=2&sort=created_on&page=1");
    let alice = lanternfish_scm::model::SnapshotScope::User {
        account: lanternfish_scm::model::HostAccount {
            host: HostId::new("bbc").unwrap(),
            account: uuid_of("accounts", "alice"),
        },
    };

    for status in [403u16, 404] {
        let mut f = fx();
        *f.swap.0.lock().unwrap() = Arc::new(replay_with(no_beta_rows));
        f.setup();
        assert_eq!(f.readable("alice"), ["app", "lib", "site"]);
        let mut t = replay_with(no_beta_rows);
        add(&mut t, "alice", alice_beta.clone(), status);
        *f.swap.0.lock().unwrap() = Arc::new(t);
        round(&mut f.store, &f.hs, false, true).unwrap();
        assert_eq!(f.readable("alice"), ["app", "lib"], "{status}");
        // Access back: her complete listing grants it again.
        *f.swap.0.lock().unwrap() = Arc::new(replay_with(no_beta_rows));
        round(&mut f.store, &f.hs, false, true).unwrap();
        assert_eq!(f.readable("alice"), ["app", "lib", "site"], "{status}");
    }

    // 401: silence, the grant ages and D4 drops it past max_staleness.
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(no_beta_rows));
    f.setup();
    let mut t = replay_with(no_beta_rows);
    add(&mut t, "alice", "/2.0/user".into(), 401);
    *f.swap.0.lock().unwrap() = Arc::new(t);
    round(&mut f.store, &f.hs, false, true).unwrap();
    assert_eq!(f.readable("alice"), ["app", "lib", "site"]);
    let later = UnixMillis(UnixMillis::now().0 + 86_401_000);
    assert!(!f.readable_at("alice", later).contains(&"site".to_string()));

    // The token is removed from the config: retracted once.
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(no_beta_rows));
    f.setup();
    let alice_uuid = uuid_of("accounts", "alice");
    let (_s, hs) = restart(&f, replay_with(no_beta_rows), |s| {
        let block = s
            .split("[[host.bbc.user_token]]")
            .find(|b| b.contains(&alice_uuid))
            .unwrap()
            .to_string();
        s.replace(&format!("[[host.bbc.user_token]]{block}"), "\n")
    });
    round(&mut f.store, &hs, false, true).unwrap();
    assert_eq!(f.readable("alice"), ["app", "lib"]);
    // R78 (B3): she owns no suspension, so the retraction is the complete,
    // empty snapshot of a token-less account (her access is the sweep's
    // now), refreshed each user round. A user who owns a suspension keeps
    // the once-only incomplete retraction
    // (`bbc_removed_token_keeps_its_deny_evidence`).
    let s = f.store.current_snapshot(&alice).unwrap().unwrap();
    assert!(s.complete && s.grants.is_empty());
    round(&mut f.store, &hs, false, true).unwrap();
    let again = f.store.current_snapshot(&alice).unwrap().unwrap();
    assert!(again.complete && again.grants.is_empty());
    assert!(again.as_of > s.as_of);
    assert_eq!(f.readable("alice"), ["app", "lib"]);
}

// ---- R61 B2: the clone URL still names the repository -------------------

/// `app` renamed to `app-old` in every row of the fixture that describes it
/// (its uuid is unchanged).
fn rename_app(v: &mut serde_json::Value) {
    let app = uuid_of("repos", "app");
    fn walk(x: &mut serde_json::Value, app: &str) {
        match x {
            serde_json::Value::Object(o) => {
                if o.get("uuid").and_then(|u| u.as_str()) == Some(app) {
                    if o.contains_key("slug") {
                        o.insert("slug".into(), "app-old".into());
                    }
                    if o.contains_key("name") {
                        o.insert("name".into(), "app-old".into());
                    }
                    if let Some(f) = o.get("full_name").and_then(|f| f.as_str()) {
                        let f = f.replacen("/app", "/app-old", 1);
                        o.insert("full_name".into(), f.into());
                    }
                }
                for v in o.values_mut() {
                    walk(v, app);
                }
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(|v| walk(v, app)),
            _ => {}
        }
    }
    for e in v["exchanges"].as_array_mut().unwrap() {
        walk(&mut e["body"], &app);
    }
}

/// R61 B2 (two states). Bitbucket Cloud keys repos by uuid and clones by
/// `workspace/slug`.
///
/// State 1: `app` (`acme/app`) is listed, fetched and swept; alice reads
/// it. State 2, before the next listing succeeds: `app` is renamed to
/// `app-old` and a new repository takes `acme/app`. A fetch of `app` from
/// its stored clone URL then reaches the new repository; it must not (its
/// readers would be served another repository's code). The next listing
/// stores `app`'s new slug, and `app` fetches its own new commit there.
#[test]
fn bbc_renamed_repo_never_fetches_the_repo_now_at_its_old_slug() {
    let _log = log_sink::shared();
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    let git_base = "https://bbc.example.test";
    let mut f = fx_git(|d| rename_stand::via_local_remotes(d, r, git_base));
    let first = rename_stand::bare_with(r, "acme/app.git", "lft_bbc_app");
    let store_path = f.store_path.clone();
    let tip = |f: &Fx| rename_stand::main_tip(&f.store, &key("app"));

    // State 1.
    rename_stand::one_round(&f.hs, &store_path);
    assert_eq!(tip(&f).as_deref(), Some(first.as_str()));
    assert!(f.readable("alice").contains(&"app".to_string()));
    // R83 test 24: a listing after that poll confirms app at its URL, so
    // state 2's poll skips G and only P stands before the fetch.
    assert!(list_now(&mut f).is_some());
    let url = git_url(&f, "app");
    assert!(
        f.hs.confirmations
            .confirmed_since(&key("app"), &url)
            .is_some()
    );

    // State 2: renamed, a new repository at the old slug, listing fails.
    let mut t = replay_with(rename_app);
    add(&mut t, "inv", acme_listing_page1(), 500);
    *f.swap.0.lock().unwrap() = Arc::new(t);
    rename_stand::rename(r, "acme/app.git", "acme/app-old.git");
    let later = rename_stand::bare_with(r, "acme/app-old.git", "lft_bbc_app_b");
    let other = rename_stand::bare_with(r, "acme/app.git", "lft_bbc_new");
    rename_stand::make_due(&store_path, &[key("app")]);
    rename_stand::one_round(&f.hs, &store_path);
    assert_eq!(
        tip(&f).as_deref(),
        Some(first.as_str()),
        "LEAK: app fetched the new repository at its old slug"
    );
    assert!(rename_stand::holds_no(&f.store, &key("app"), &other));
    // R83 test 24: P refused before the fetch, so the mirror holds no
    // object of the other repository either.
    let mirror = f
        .store
        .repo(&key("app"))
        .unwrap()
        .unwrap()
        .mirror_path
        .unwrap();
    let has = std::process::Command::new("git")
        .args(["cat-file", "-e", &other])
        .current_dir(&mirror)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap()
        .success();
    assert!(
        !has,
        "the mirror holds an object of the repository at the old slug"
    );

    // Recovery at the next listing (and the control that this path
    // fetches): app's new slug is stored, and its own commit fetched.
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(rename_app));
    rename_stand::make_due(&store_path, &[key("app")]);
    rename_stand::one_round(&f.hs, &store_path);
    assert_eq!(tip(&f).as_deref(), Some(later.as_str()));
    assert!(rename_stand::holds_no(&f.store, &key("app"), &other));
}

/// The uuid another account's workspace has, and its one repository.
const OTHER_WS: &str = "{c0000000-0000-4000-8000-00000000000c}";
const OTHER_REPO: &str = "{c0000000-0000-4000-8000-0000000000c1}";

/// The fixture after workspace `acme` was renamed and another account
/// claimed the slug: `GET /2.0/workspaces/acme` answers that account's
/// workspace, whose listing holds a repository of its own (its rows name
/// the slug `acme`, so the M1 row check passes them).
fn slug_taken(v: &mut serde_json::Value) {
    let ex = v["exchanges"].as_array_mut().unwrap();
    let mut listing = None;
    for e in ex.iter_mut() {
        if e["path"] == "/2.0/workspaces/acme" {
            e["body"]["uuid"] = OTHER_WS.into();
        }
        if e["sudo"] == "inv" && e["path"] == acme_listing_page1() {
            listing = Some(e.clone());
        }
    }
    let mut l = listing.unwrap();
    l["path"] = format!(
        "/2.0/repositories/{}?pagelen=2&sort=created_on&page=1",
        enc(OTHER_WS)
    )
    .into();
    let mut row = l["body"]["values"][0].clone();
    row["uuid"] = OTHER_REPO.into();
    row["slug"] = "core".into();
    row["full_name"] = "acme/core".into();
    row["workspace"]["uuid"] = OTHER_WS.into();
    row["parent"] = serde_json::Value::Null;
    l["body"] = serde_json::json!({"pagelen": 2, "size": 1, "page": 1, "values": [row]});
    ex.push(l);
}

/// R61 follow-up: a restart must not resolve a workspace slug again. Our
/// workspace `acme` was listed once; after a restart its slug names
/// another account's workspace. Nothing of that workspace is listed or
/// stored, and acme is listed by the uuid it had.
#[test]
fn bbc_restart_never_lists_a_workspace_that_now_holds_the_slug() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    assert_eq!(f.readable("alice"), ["app", "lib", "site"]);

    let (_s, hs) = restart(&f, replay_with(slug_taken), |s| s);
    lanternfish_daemon::engine::bbc_seed(&f.store, &hs).unwrap();
    let mut unlisted = Default::default();
    let listed = inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted).unwrap();
    let other = RepoKey::new(
        HostId::new("bbc").unwrap(),
        HostRepoId::new(OTHER_REPO).unwrap(),
    );
    assert!(
        f.store.repo(&other).unwrap().is_none(),
        "LEAK: the workspace that now holds the slug acme was listed as ours"
    );
    assert!(listed.is_some(), "acme listed by its pinned uuid");
    for n in ["app", "lib", "tools", "site"] {
        assert_ne!(f.state(n).0, RepoState::Gone, "{n}");
    }
}

/// A configured pin that differs from the stored one is the operator
/// confirming a change (R61 follow-up): the stored pin is replaced, the
/// new uuid is listed, and the repos under the old one are not relabelled
/// (their own keys keep their own records).
#[test]
fn bbc_config_pin_confirms_a_changed_workspace() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let host = HostId::new("bbc").unwrap();
    assert_eq!(
        f.store.workspace_pins(&host).unwrap()["acme"],
        uuid_of("workspaces", "acme"),
        "first use pinned"
    );
    let app_before = f.store.repo(&key("app")).unwrap().unwrap();

    // A restart with no operator pin keeps the stored one.
    let (_s, hs) = restart(&f, replay_with(slug_taken), |s| s);
    lanternfish_daemon::engine::bbc_seed(&f.store, &hs).unwrap();
    let mut unlisted = Default::default();
    inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    assert_eq!(
        f.store.workspace_pins(&host).unwrap()["acme"],
        uuid_of("workspaces", "acme")
    );

    // The operator pins acme to the other uuid: confirmed.
    let pin = format!("page_len = 2\nworkspace_uuids = {{ acme = \"{OTHER_WS}\" }}\n");
    let (_s, hs) = restart(&f, replay_with(slug_taken), |s| {
        s.replacen("page_len = 2\n", &pin, 1)
    });
    lanternfish_daemon::engine::bbc_seed(&f.store, &hs).unwrap();
    let mut unlisted = Default::default();
    inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    assert_eq!(f.store.workspace_pins(&host).unwrap()["acme"], OTHER_WS);
    let other = RepoKey::new(host.clone(), HostRepoId::new(OTHER_REPO).unwrap());
    let core = f
        .store
        .repo(&other)
        .unwrap()
        .expect("the new uuid is listed");
    assert_eq!(core.repo_id, "bbc/acme/core");
    let app = f.store.repo(&key("app")).unwrap().unwrap();
    assert_eq!(app.repo_id, app_before.repo_id, "not relabelled");
    assert_eq!(app.clone_url, app_before.clone_url, "not relabelled");
}

/// R61 follow-up review g1: a stored pin refused at start leaves its slug
/// refused, never resolved by name. Workspace acme (uuid A) was renamed
/// to acme2; the operator added acme2 with A's uuid but kept acme in
/// `workspaces`, and another account claimed the slug acme. No path (the
/// listing, a location check, the permission sweeps, a workspace or repo
/// hook) may ever ask `GET /2.0/workspaces/acme`.
#[test]
fn bbc_a_refused_pin_never_resolves_its_slug() {
    let _log = log_sink::shared();
    use lanternfish_scm::host::{Identity, ReceiverTarget, SubScope};
    use lanternfish_scm::model::IdentityId;
    use lanternfish_scm::reconcile::GitLocation;

    let mut f = fx();
    f.setup();
    let dir = f._dir.path().to_path_buf();
    let hooks = secret(&dir, "hooks", "hooks-token\n");
    let acme_uuid = uuid_of("workspaces", "acme");
    let cfg_text = config_text(&dir)
        .replacen(
            "workspaces = [\"acme\", \"beta\"]",
            "workspaces = [\"acme\", \"acme2\", \"beta\"]",
            1,
        )
        .replacen(
            "page_len = 2\n",
            &format!(
                "page_len = 2\nworkspace_uuids = {{ acme2 = \"{acme_uuid}\" }}\n\n\
                 [host.bbc.hooks_identity]\ncred_kind = \"api_token\"\nsecret = \"file:{hooks}\"\n"
            ),
            1,
        );
    let cfg = check(&cfg_text).unwrap();
    let t = Arc::new(replay_with(slug_taken));
    let swap = Arc::new(Swap(Mutex::new(t.clone())));
    let hs = HostSync::bbc(&cfg, &cfg.hosts[0], swap, GitOptions::new(dir.join("tmp"))).unwrap();

    lanternfish_daemon::engine::bbc_seed(&f.store, &hs).unwrap();
    let mut unlisted = Default::default();
    let listed = inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted).unwrap();
    assert!(listed.is_none(), "the listing fails closed");
    let _ = round(&mut f.store, &hs, true, true);
    // A location check of an acme repo.
    let app = f.store.repo(&key("app")).unwrap().unwrap();
    let meta = lanternfish_scm::model::RepoMeta {
        key: app.key.clone(),
        repo_id: app.repo_id.clone(),
        clone_url: app.clone_url.clone(),
        default_branch: app.default_branch.clone(),
        visibility: app.visibility,
        archived: app.archived,
        disabled: app.disabled,
        fork_of: app.fork_of.clone(),
        repository_access_private: false,
        guest_audience: Default::default(),
        etag: None,
        updated_at: None,
    };
    let loc = lanternfish_daemon::sync::location(&hs).unwrap();
    assert!(loc.confirm_location(&meta, &app.clone_url).is_err());
    // Workspace and repo hooks.
    let hooks_id = Identity {
        id: IdentityId(lanternfish_daemon::sync::BBC_HOOKS.into()),
        host: HostId::new("bbc").unwrap(),
    };
    let secret_file = dir.join("hook-secret");
    std::fs::write(&secret_file, "0123456789abcdef0123456789abcdef").unwrap();
    std::fs::set_permissions(&secret_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let target = ReceiverTarget {
        url: "https://hooks.example.com/bbc/acme".into(),
        secret: Some(lanternfish_scm::cred::SecretRef::File(secret_file)),
    };
    for scope in [
        SubScope::Workspace("acme".into()),
        SubScope::Repo(HostRepoId::new(uuid_of("repos", "app")).unwrap()),
    ] {
        assert!(
            lanternfish_daemon::engine::block_on(hs.host().subscribe(&hooks_id, &scope, &target))
                .is_err(),
            "{scope:?}"
        );
    }
    let asked: Vec<String> = t
        .log()
        .iter()
        .map(|r| r.path_and_query.clone())
        .filter(|p| p == "/2.0/workspaces/acme")
        .collect();
    assert!(
        asked.is_empty(),
        "LEAK: the refused slug acme was resolved by name {} times",
        asked.len()
    );
}

/// R61 follow-up review g2: trust on first use must not freeze a takeover
/// that happened before the upgrade. The store holds acme's repositories
/// but no pin (a store from before the pins); the slug acme now names
/// another account's workspace, whose listing holds none of them. The pin
/// and the listing are refused, nothing of that workspace is stored, and
/// a later listing still refuses. Where the first listing does hold the
/// stored repositories, the first use is pinned as before.
#[test]
fn bbc_first_use_refuses_a_slug_whose_stored_repos_are_gone() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let host = HostId::new("bbc").unwrap();
    let unpin = |f: &Fx| {
        rusqlite::Connection::open(&f.store_path)
            .unwrap()
            .execute("DELETE FROM workspace_pin", [])
            .unwrap();
    };
    let other = RepoKey::new(host.clone(), HostRepoId::new(OTHER_REPO).unwrap());

    unpin(&f);
    for _ in 0..2 {
        let (s, hs) = restart(&f, replay_with(slug_taken), |s| s);
        lanternfish_daemon::engine::bbc_seed(&f.store, &hs).unwrap();
        let mut unlisted = Default::default();
        let listed = inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted).unwrap();
        // The refused workspace is never read again in this process: not
        // by a user token's listing either (re-read MEDIUM 1).
        let t = s.0.lock().unwrap().clone();
        let before = t.log().len();
        let _ = round(&mut f.store, &hs, true, true);
        let under_other: Vec<String> = t.log()[before..]
            .iter()
            .map(|r| r.path_and_query.clone())
            .filter(|p| p.contains(&enc(OTHER_WS)) || p.contains(OTHER_WS))
            .collect();
        assert!(
            under_other.is_empty(),
            "LEAK: the refused workspace was read after the refusal: {under_other:?}"
        );
        assert!(
            f.store.repo(&other).unwrap().is_none(),
            "LEAK: first use pinned the workspace that took the slug acme"
        );
        assert!(listed.is_none(), "the listing fails closed");
        assert!(
            !f.store.workspace_pins(&host).unwrap().contains_key("acme"),
            "no pin for acme"
        );
    }

    // The same pre-pin store whose slug still names its workspace: pinned.
    let (_s, hs) = restart(&f, replay(), |s| s);
    lanternfish_daemon::engine::bbc_seed(&f.store, &hs).unwrap();
    let mut unlisted = Default::default();
    inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    assert_eq!(
        f.store.workspace_pins(&host).unwrap()["acme"],
        uuid_of("workspaces", "acme")
    );
}

/// R61 follow-up re-read LOW 2: only a stored repository listed under
/// the slug itself vouches for its first use. acme's `app` was moved to
/// beta (another configured workspace, same repo uuid) and acme's slug
/// was taken over: `app` in beta's listing must not vouch for acme.
#[test]
fn bbc_first_use_is_not_vouched_for_by_another_workspace() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let host = HostId::new("bbc").unwrap();
    rusqlite::Connection::open(&f.store_path)
        .unwrap()
        .execute("DELETE FROM workspace_pin", [])
        .unwrap();
    let moved = |v: &mut serde_json::Value| {
        slug_taken(v);
        let beta = uuid_of("workspaces", "beta");
        let page1 = format!(
            "/2.0/repositories/{}?pagelen=2&sort=created_on&page=1",
            enc(&beta)
        );
        let ex = v["exchanges"].as_array_mut().unwrap();
        let mut app = ex
            .iter()
            .find(|e| e["sudo"] == "inv" && e["path"] == acme_listing_page1())
            .unwrap()["body"]["values"][0]
            .clone();
        assert_eq!(app["slug"], "app");
        app["full_name"] = "beta/app".into();
        app["workspace"]["uuid"] = beta.clone().into();
        app["workspace"]["slug"] = "beta".into();
        app["parent"] = serde_json::Value::Null;
        let e = ex
            .iter_mut()
            .find(|e| e["sudo"] == "inv" && e["path"] == page1)
            .unwrap();
        e["body"]["values"].as_array_mut().unwrap().push(app);
        e["body"]["size"] = 2.into();
    };
    let other = RepoKey::new(host.clone(), HostRepoId::new(OTHER_REPO).unwrap());
    let (_s, hs) = restart(&f, replay_with(moved), |s| s);
    lanternfish_daemon::engine::bbc_seed(&f.store, &hs).unwrap();
    let mut unlisted = Default::default();
    let listed = inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted).unwrap();
    assert!(
        !f.store.workspace_pins(&host).unwrap().contains_key("acme"),
        "LEAK: a repo listed under beta vouched for the slug acme"
    );
    assert!(
        f.store.repo(&other).unwrap().is_none(),
        "LEAK: first use pinned the workspace that took the slug acme"
    );
    assert!(listed.is_none(), "the listing fails closed");
}

/// R61 follow-up review g5: an operator pin equal to a first-use pin
/// records that the operator confirmed it (`source` becomes `config`).
#[test]
fn bbc_config_pin_equal_to_first_use_becomes_config() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let host = HostId::new("bbc").unwrap();
    assert_eq!(
        f.store.workspace_pin_from_config(&host, "acme").unwrap(),
        Some(false),
        "first use"
    );
    let pin = format!(
        "page_len = 2\nworkspace_uuids = {{ acme = \"{}\" }}\n",
        uuid_of("workspaces", "acme")
    );
    let (_s, hs) = restart(&f, replay(), |s| s.replacen("page_len = 2\n", &pin, 1));
    lanternfish_daemon::engine::bbc_seed(&f.store, &hs).unwrap();
    let mut unlisted = Default::default();
    inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    assert_eq!(
        f.store.workspace_pin_from_config(&host, "acme").unwrap(),
        Some(true),
        "confirmed by the operator"
    );
    assert_eq!(
        f.store.workspace_pin_from_config(&host, "beta").unwrap(),
        Some(false)
    );
}

// ---- R78 (a): token-less principals are answered complete --------------

/// An index with no repos: the host-level disclosure of a view needs none.
#[derive(Debug)]
struct NoRepos;

impl lanternfish_server::snapshot::IndexSnapshot for NoRepos {
    fn internal_generation(&self) -> u64 {
        1
    }
    fn content_rules(&self) -> &lanternfish_core::SkipRules {
        &lanternfish_core::SkipRules::LEGACY_D2
    }
    fn repos(&self) -> &[lanternfish_server::snapshot::RepoInfo] {
        &[]
    }
    fn refs(&self) -> &[lanternfish_server::snapshot::RefInfo] {
        &[]
    }
    fn repo_by_id(&self, _id: &str) -> Option<u32> {
        None
    }
    fn ref_by_name(&self, _repo: u32, _full: &str) -> Option<u32> {
        None
    }
    fn plan(
        &self,
        _q: &lanternfish_core::Query,
    ) -> anyhow::Result<lanternfish_server::snapshot::Plan> {
        anyhow::bail!("not used")
    }
    fn docs_of_refs(
        &self,
        _refs: &roaring::RoaringBitmap,
    ) -> anyhow::Result<Arc<roaring::RoaringBitmap>> {
        anyhow::bail!("not used")
    }
    fn content(&self, _doc: lanternfish_server::snapshot::DocId) -> anyhow::Result<&[u8]> {
        anyhow::bail!("not used")
    }
    fn expander(&self) -> anyhow::Result<Box<dyn lanternfish_server::snapshot::OccExpander + '_>> {
        anyhow::bail!("not used")
    }
    fn path(&self, _path_id: u32) -> anyhow::Result<&str> {
        anyhow::bail!("not used")
    }
    fn group_order_key(
        &self,
        _occ: lanternfish_server::snapshot::Occ,
    ) -> anyhow::Result<(u32, u32)> {
        anyhow::bail!("not used")
    }
    fn blob_key(
        &self,
        _doc: lanternfish_server::snapshot::DocId,
    ) -> anyhow::Result<lanternfish_core::BlobKey> {
        anyhow::bail!("not used")
    }
    fn doc_of_blob(
        &self,
        _key: &lanternfish_core::BlobKey,
    ) -> Option<lanternfish_server::snapshot::DocId> {
        None
    }
    fn lookup(
        &self,
        _ref_id: u32,
        _path: &str,
    ) -> anyhow::Result<Option<lanternfish_server::snapshot::DocId>> {
        anyhow::bail!("not used")
    }
}

impl Fx {
    /// The disclosure `p`'s answer carries at `clock`, through the serve
    /// role's own visibility over this store (`""`: complete).
    fn hint_at(&self, p: &str, clock: Arc<lanternfish_server::clock::ManualClock>) -> String {
        use lanternfish_server::visibility::Visibility as _;
        let v = lanternfish_daemon::visibility::SyncedVisibility::new(
            Arc::new(lanternfish_daemon::perms::StorePermSource::open(&self.store_path).unwrap()),
            clock,
            SyncedConfig {
                max_staleness: Duration::from_secs(86_400),
                host_max_staleness: Default::default(),
                public_visible_to_all: false,
                cache_ttl: Duration::from_millis(0),
                mirrors_root: self._dir.path().join("mirrors"),
            },
        );
        let view = v
            .view(&lanternfish_server::principal::Principal::user(p), &NoRepos)
            .unwrap();
        view.perm_stale()
            .map(|d| d.hint.clone())
            .unwrap_or_default()
    }
}

impl Fx {
    /// Everything `p`'s answer discloses at `clock` beyond its matches,
    /// through the serve role's own visibility over this store: the
    /// rendered `perm_stale` entry of `skipped[]` as JSON bytes (reason,
    /// count, scope and hint, "retry later" included), the permission
    /// staleness, and the repo-level disclosures of sync errors and stale
    /// repos. Not the readable refs, nor the pending (unindexed) repos
    /// among them: those are the principal's own readable set and differ
    /// by design.
    fn answer_at(&self, p: &str, clock: Arc<lanternfish_server::clock::ManualClock>) -> String {
        use lanternfish_server::visibility::Visibility as _;
        let v = lanternfish_daemon::visibility::SyncedVisibility::new(
            Arc::new(lanternfish_daemon::perms::StorePermSource::open(&self.store_path).unwrap()),
            clock,
            SyncedConfig {
                max_staleness: Duration::from_secs(86_400),
                host_max_staleness: Default::default(),
                public_visible_to_all: false,
                cache_ttl: Duration::from_millis(0),
                mirrors_root: self._dir.path().join("mirrors"),
            },
        );
        let view = v
            .view(&lanternfish_server::principal::Principal::user(p), &NoRepos)
            .unwrap();
        let entry = view.perm_stale().map(|d| {
            serde_json::to_string(&lanternfish_server::meta::perm_stale_entry(d)).unwrap()
        });
        format!(
            "perm_stale={entry:?} staleness_s={} sync_errors={:?} stale_repos={:?}",
            view.perm_staleness_s(),
            view.sync_errors(),
            view.stale_repos(),
        )
    }
}

fn clock_now() -> Arc<lanternfish_server::clock::ManualClock> {
    Arc::new(lanternfish_server::clock::ManualClock::new(
        std::time::SystemTime::now(),
    ))
}

/// The fixture with a granting row for `tools` (the sync account, its
/// admin): otherwise its empty effective listing leaves a repo snapshot
/// incomplete, which every principal's answer on the host discloses.
fn tools_row(v: &mut serde_json::Value) {
    let acme = enc(&uuid_of("workspaces", "acme"));
    for e in v["exchanges"].as_array_mut().unwrap() {
        let p = e["path"].as_str().unwrap().to_string();
        if e["sudo"] == "perms"
            && p.starts_with(&format!(
                "/2.0/workspaces/{acme}/permissions/repositories?pagelen=2&sort="
            ))
        {
            e["body"]["size"] = 6.into();
            if p.ends_with("page=3") {
                e["body"]["values"]
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({
                        "permission": "admin", "type": "repository_permission",
                        "repository": {"type": "repository", "uuid": uuid_of("repos", "tools")},
                        "user": {"type": "user", "uuid": uuid_of("accounts", "sync")}
                    }));
            }
        }
    }
}

/// B3: dave is linked with no delegated token, so the repo sweep is his
/// only source. Once a sweep and a user round have committed, his answer is
/// complete; it stays complete across user rounds; and it is incomplete
/// again (fail closed, disclosed) once the evidence is older than
/// `max_staleness`.
#[test]
fn bbc_tokenless_principal_is_answered_complete_after_a_sweep() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    // Nothing swept yet: disclosed.
    assert!(
        f.hint_at("dave", clock_now()).contains("host bbc:"),
        "before any round"
    );
    f.setup();
    assert_eq!(f.readable("dave"), ["lib"]);
    assert_eq!(
        f.hint_at("dave", clock_now()),
        "",
        "after sweep + user round"
    );
    // More user rounds keep it complete (the snapshot is refreshed, so its
    // own age never trips the bound while user rounds run).
    round(&mut f.store, &f.hs, false, true).unwrap();
    round(&mut f.store, &f.hs, true, true).unwrap();
    assert_eq!(f.hint_at("dave", clock_now()), "");
    // Past max_staleness with no further sweep: disclosed again.
    let late = clock_now();
    late.advance(Duration::from_secs(86_401));
    let h = f.hint_at("dave", late);
    assert!(h.contains("host bbc: permissions older than"), "{h}");
    // Alice and bob have tokens: their own user snapshots decide (alice's
    // listing is complete; bob's is too).
    assert_eq!(f.hint_at("alice", clock_now()), "");
}

/// B3 constraint: bob's deny evidence (his own listing omitted `app`) is
/// kept when his delegated token is removed from the config. The
/// token-less snapshot must not be complete for him, or committing it
/// would lift the suspension and the sweep would grant `app` again. He
/// keeps the disclosure instead.
#[test]
fn bbc_removed_token_keeps_its_deny_evidence() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    f.setup();
    let app = AclUnit::Repo { repo: key("app") };
    assert_eq!(f.readable("bob"), ["lib"]);
    assert_eq!(f.store.suspensions(&app).unwrap().len(), 1);
    let bob_uuid = uuid_of("accounts", "bob");
    // Only bob's `[[host.bbc.user_token]]` table: up to the blank line
    // (the principal blocks after it stay).
    let (_s, hs) = restart(&f, replay_with(tools_row), |s| {
        let at = s.find(&format!("account = \"{bob_uuid}\"")).unwrap();
        let start = s[..at].rfind("[[host.bbc.user_token]]").unwrap();
        let end = at + s[at..].find("\n\n").unwrap();
        format!("{}{}", &s[..start], &s[end..])
    });
    let mut unlisted = Default::default();
    inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    for _ in 0..2 {
        round(&mut f.store, &hs, true, true).unwrap();
        assert_eq!(f.store.suspensions(&app).unwrap().len(), 1);
        assert_eq!(f.readable("bob"), ["lib"]);
    }
    let bob = lanternfish_scm::model::SnapshotScope::User {
        account: lanternfish_scm::model::HostAccount {
            host: HostId::new("bbc").unwrap(),
            account: bob_uuid.clone(),
        },
    };
    assert!(!f.store.current_snapshot(&bob).unwrap().unwrap().complete);
    let h = f.hint_at("bob", clock_now());
    assert!(h.contains("host bbc: permission sync incomplete"), "{h}");
    // Dave, token-less from the start, owns no suspension: complete.
    assert_eq!(f.hint_at("dave", clock_now()), "");
}

/// R87 (R78 review L1): dave, token-less, holds the complete empty
/// snapshot. A delegated token is then configured for him and its first
/// listing fails. The token-less snapshot is no evidence about what that
/// token would grant, so his answers must say so (incomplete), not stay
/// complete on the sweep's grants until max_staleness.
#[test]
fn bbc_gained_token_whose_first_listing_fails_is_disclosed() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    f.setup();
    assert_eq!(f.hint_at("dave", clock_now()), "", "token-less: complete");
    let dave_uuid = uuid_of("accounts", "dave");
    let dave_secret = secret(f._dir.path(), "dave", "dave-token\n");
    // A token for dave; the replay knows no exchange for it, so his
    // listing fails.
    let (_s, hs) = restart(&f, replay_with(tools_row), |s| {
        let at = s.find("[[principal]]").unwrap();
        format!(
            "{}[[host.bbc.user_token]]\naccount = \"{dave_uuid}\"\nsecret = \"file:{dave_secret}\"\n\n{}",
            &s[..at],
            &s[at..]
        )
    });
    let mut unlisted = Default::default();
    inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    round(&mut f.store, &hs, true, true).unwrap();
    let h = f.hint_at("dave", clock_now());
    assert!(h.contains("host bbc: permission sync incomplete"), "{h:?}");
    // The sweep's grants are still served; only the disclosure changes.
    assert_eq!(f.readable("dave"), ["lib"]);
    // A second failing round keeps the disclosure.
    round(&mut f.store, &hs, false, true).unwrap();
    let h = f.hint_at("dave", clock_now());
    assert!(h.contains("host bbc: permission sync incomplete"), "{h:?}");
}

/// R87 (R78 review L2): an account linked through an IdP claim (not a
/// `[[principal]]` block) and with no delegated token gets the same
/// complete, empty user snapshot as an operator-linked one, so its answers
/// are not "not yet probed" for good.
#[test]
fn bbc_idp_linked_tokenless_account_gets_a_complete_user_snapshot() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    let p = PrincipalId("oidc:erin".into());
    f.store
        .assert_idp_link(
            &p,
            &HostId::new("bbc").unwrap(),
            "{e0000000-0000-4000-8000-0000000000e1}",
            UnixMillis(UnixMillis::now().0 + 3_600_000),
            UnixMillis(1018),
            UnixMillis::now(),
        )
        .unwrap();
    f.setup();
    // The view honours an IdP link only while the caller's token agrees
    // (`mask_idp_links`), so this checks the store: the user round wrote
    // erin's account the same complete, empty snapshot as dave's.
    let scope = |acct: &str| lanternfish_scm::model::SnapshotScope::User {
        account: lanternfish_scm::model::HostAccount {
            host: HostId::new("bbc").unwrap(),
            account: acct.into(),
        },
    };
    let erin = f
        .store
        .current_snapshot(&scope("{e0000000-0000-4000-8000-0000000000e1}"))
        .unwrap()
        .expect("an IdP-linked account gets a user snapshot");
    assert!(erin.complete && erin.grants.is_empty());
    let facts = f.store.perm_facts(&p).unwrap();
    assert_eq!(facts.links[0].user_snapshot.map(|(_, ok)| ok), Some(true));
}

// ---- R145: a claim-linked user reads complete at first sign-in -----------

/// The user scope of `acct` on the fixture's host.
fn user_scope(acct: &str) -> lanternfish_scm::model::SnapshotScope {
    lanternfish_scm::model::SnapshotScope::User {
        account: lanternfish_scm::model::HostAccount {
            host: HostId::new("bbc").unwrap(),
            account: acct.into(),
        },
    }
}

/// R145: an IdP claim links erin's token-less account only after the sync
/// role's first round (a new user's first sign-in). The account starts with
/// no user snapshot, and the next user round is an hour away. The loop
/// must still give it the token-less complete, empty snapshot within a few
/// ticks, without a second round (no host call is needed for it), so her
/// answers are not "not yet probed" until `user_sync_interval_s` passes.
#[test]
fn r145_claim_linked_tokenless_account_is_probed_before_the_next_user_round() {
    let _log = log_sink::shared();
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;
    let f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    let erin = "{e0000000-0000-4000-8000-0000000000e1}";
    let p = PrincipalId("oidc:erin".into());
    assert!(
        f.store
            .current_snapshot(&user_scope(erin))
            .unwrap()
            .is_none(),
        "no user snapshot before the claim"
    );
    let stop = AtomicBool::new(false);
    let rounds = AtomicUsize::new(0);
    let seen = Mutex::new(None);
    let store_path = f.store_path.clone();
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut st = Store::open(&store_path).unwrap();
            let t0 = Instant::now();
            while rounds.load(Ordering::SeqCst) == 0 && t0.elapsed() < Duration::from_secs(60) {
                std::thread::sleep(Duration::from_millis(10));
            }
            if rounds.load(Ordering::SeqCst) > 0 {
                // The writer's step for a canonical claim (R134).
                st.assert_idp_link(
                    &p,
                    &HostId::new("bbc").unwrap(),
                    erin,
                    UnixMillis(UnixMillis::now().0 + 3_600_000),
                    UnixMillis(1018),
                    UnixMillis::now(),
                )
                .unwrap();
                let t1 = Instant::now();
                while t1.elapsed() < Duration::from_secs(10) {
                    if let Some(c) = st.current_snapshot(&user_scope(erin)).unwrap() {
                        *seen.lock().unwrap() = Some(c);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            stop.store(true, Ordering::SeqCst);
        });
        let after = |_: &mut Store| {
            rounds.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        lanternfish_daemon::sync::run_host(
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
    assert_eq!(rounds.load(Ordering::SeqCst), 1, "one round only");
    let snap = seen
        .into_inner()
        .unwrap()
        .expect("a claim-linked token-less account is probed before the next user round");
    assert!(snap.complete && snap.grants.is_empty(), "{snap:?}");
    let facts = f.store.perm_facts(&p).unwrap();
    assert_eq!(facts.links[0].user_snapshot.map(|(_, ok)| ok), Some(true));
}

/// `principal add <name> --link bbc=<account> --no-host-check`, as the CLI
/// writes it: `Store::enroll_add` alone, with no reconcile after it (the
/// store method inserts the link row in its own transaction).
fn enroll_add_only(st: &mut Store, name: &str, account: &str) {
    let k = enrolled_link::key();
    let now = UnixMillis::now();
    st.enroll_add(
        &lanternfish_scm::store::EnrollAdd {
            principal_id: format!("eval:{name}"),
            display: name.into(),
            kind: "user".into(),
            token_mac: k.token_mac(&format!("token-of-{name}")),
            expires_at: now.0 + 86_400_000,
            unchecked: true,
            links: vec![(HostId::new("bbc").unwrap(), account.into())],
        },
        &k,
        now,
    )
    .unwrap();
}

/// A Bitbucket Cloud member enrolled with `principal add` (no delegated
/// token) after the sync role's first round gets the token-less complete,
/// empty snapshot at the loop's next tick, not at the next user round
/// (`user_sync_interval_s` away), as an IdP-claimed link does. The
/// round-end hook is the sync role's own (the config's and the enrolled
/// links reconciled with the enrollment key), so nothing but
/// `Store::enroll_add` links the account. Only one round runs.
#[test]
fn an_enrolled_tokenless_account_is_probed_at_the_next_tick() {
    let _log = log_sink::shared();
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;
    let f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    let cfg = check(&config_text(f._dir.path())).unwrap();
    let key = enrolled_link::key();
    let carol = uuid_of("accounts", "carol");
    assert!(
        enrolled_link::user_snap(&f.store, "bbc", &carol).is_none(),
        "no user snapshot before the enrolment"
    );
    let stop = AtomicBool::new(false);
    let rounds = AtomicUsize::new(0);
    let seen = Mutex::new(None);
    let store_path = f.store_path.clone();
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut st = Store::open(&store_path).unwrap();
            let t0 = Instant::now();
            while rounds.load(Ordering::SeqCst) == 0 && t0.elapsed() < Duration::from_secs(60) {
                std::thread::sleep(Duration::from_millis(10));
            }
            if rounds.load(Ordering::SeqCst) > 0 {
                enroll_add_only(&mut st, "carol", &carol);
                let t1 = Instant::now();
                while t1.elapsed() < Duration::from_secs(10) {
                    if let Some(c) = enrolled_link::user_snap(&st, "bbc", &carol) {
                        *seen.lock().unwrap() = Some(c);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            stop.store(true, Ordering::SeqCst);
        });
        let after = |st: &mut Store| {
            identity::apply_with(st, &cfg, &NoResolver, Some(&key), UnixMillis::now())?;
            rounds.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        lanternfish_daemon::sync::run_host(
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
    assert_eq!(rounds.load(Ordering::SeqCst), 1, "one round only");
    let snap = seen
        .into_inner()
        .unwrap()
        .expect("an enrolled token-less account is probed before the next user round");
    assert!(snap.complete && snap.grants.is_empty(), "{snap:?}");
    assert!(enrolled_link::probed(&f.store, "carol", "bbc"));
}

/// Fail closed: an enrolment revoked before the tick is not probed. The
/// real sync loop runs one round; a second account is enrolled after it
/// and probed at the next tick (so the tick's top-up has run), while the
/// revoked one, enrolled and revoked before the loop started, is not.
#[test]
fn a_revoked_enrolment_is_not_topped_up() {
    let _log = log_sink::shared();
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    let cfg = check(&config_text(f._dir.path())).unwrap();
    let key = enrolled_link::key();
    let (carol, owner) = (uuid_of("accounts", "carol"), uuid_of("accounts", "owner"));
    enroll_add_only(&mut f.store, "owner", &owner);
    assert!(
        f.store
            .enroll_revoke("eval:owner", &key, UnixMillis::now())
            .unwrap()
    );
    let stop = AtomicBool::new(false);
    let rounds = AtomicUsize::new(0);
    let seen = Mutex::new(None);
    let store_path = f.store_path.clone();
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut st = Store::open(&store_path).unwrap();
            let t0 = Instant::now();
            while rounds.load(Ordering::SeqCst) == 0 && t0.elapsed() < Duration::from_secs(60) {
                std::thread::sleep(Duration::from_millis(10));
            }
            if rounds.load(Ordering::SeqCst) > 0 {
                enroll_add_only(&mut st, "carol", &carol);
                let t1 = Instant::now();
                while t1.elapsed() < Duration::from_secs(10) {
                    if let Some(c) = enrolled_link::user_snap(&st, "bbc", &carol) {
                        *seen.lock().unwrap() = Some(c);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            stop.store(true, Ordering::SeqCst);
        });
        let after = |st: &mut Store| {
            identity::apply_with(st, &cfg, &NoResolver, Some(&key), UnixMillis::now())?;
            rounds.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        lanternfish_daemon::sync::run_host(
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
    assert_eq!(rounds.load(Ordering::SeqCst), 1, "one round only");
    assert!(
        seen.into_inner().unwrap().is_some(),
        "the enrolled account was probed at the tick"
    );
    assert!(
        enrolled_link::user_snap(&f.store, "bbc", &owner).is_none(),
        "a revoked enrolment was probed"
    );
}

/// Link `acct` to `principal` through an IdP claim, as the writer does.
fn claim(store: &mut Store, principal: &str, acct: &str) {
    store
        .assert_idp_link(
            &PrincipalId(principal.into()),
            &HostId::new("bbc").unwrap(),
            acct,
            UnixMillis(UnixMillis::now().0 + 3_600_000),
            UnixMillis(1018),
            UnixMillis::now(),
        )
        .unwrap();
}

/// R145, fail closed: the top-up writes the token-less snapshot only where
/// `bbc_users` would. An account with a delegated token (what its token
/// grants is unknown until its listing), or whose scope owns a suspension
/// (a complete snapshot would lift that deny evidence), stays never
/// probed until the user round. It is idempotent: a second tick writes
/// nothing, so repeated sign-ins cost nothing.
#[test]
fn r145_top_up_is_only_where_the_user_round_would_write() {
    let _log = log_sink::shared();
    use lanternfish_daemon::engine::bbc_tokenless_top_up;
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    f.setup();
    let (erin, frank, gina) = (
        "{e0000000-0000-4000-8000-0000000000e1}",
        "{e0000000-0000-4000-8000-0000000000e2}",
        "{e0000000-0000-4000-8000-0000000000e3}",
    );
    // frank has a delegated token (config); gina's scope owns deny evidence.
    let frank_secret = secret(f._dir.path(), "frank", "frank-token\n");
    let (_s, hs) = restart(&f, replay_with(tools_row), |s| {
        let at = s.find("[[principal]]").unwrap();
        format!(
            "{}[[host.bbc.user_token]]\naccount = \"{frank}\"\nsecret = \"file:{frank_secret}\"\n\n{}",
            &s[..at],
            &s[at..]
        )
    });
    f.store
        .suspend_grant(
            &user_scope(gina),
            &key("app"),
            &lanternfish_scm::model::Subject::Account(gina.into()),
            lanternfish_daemon::engine::BBC_USER_DENY,
            UnixMillis::now(),
            UnixMillis::now(),
        )
        .unwrap();
    for (p, a) in [
        ("oidc:erin", erin),
        ("oidc:frank", frank),
        ("oidc:gina", gina),
    ] {
        claim(&mut f.store, p, a);
    }
    let suspended = |st: &Store| {
        st.suspensions(&AclUnit::Repo { repo: key("app") })
            .unwrap()
            .len()
    };
    let before = suspended(&f.store);
    assert_eq!(bbc_tokenless_top_up(&mut f.store, &hs).unwrap(), 1);
    let e = f
        .store
        .current_snapshot(&user_scope(erin))
        .unwrap()
        .unwrap();
    assert!(e.complete && e.grants.is_empty());
    assert!(
        f.store
            .current_snapshot(&user_scope(frank))
            .unwrap()
            .is_none()
    );
    assert!(
        f.store
            .current_snapshot(&user_scope(gina))
            .unwrap()
            .is_none()
    );
    // R150 (R145 review NIT-2): gina's suspension is kept.
    assert_eq!(suspended(&f.store), before);
    // Again (a repeated sign-in, the next tick): nothing to write.
    assert_eq!(bbc_tokenless_top_up(&mut f.store, &hs).unwrap(), 0);
    assert_eq!(
        f.store
            .current_snapshot(&user_scope(erin))
            .unwrap()
            .unwrap()
            .snapshot_id,
        e.snapshot_id
    );
}

// ---- R150: R145 review follow-ups ----------------------------------------

/// R150 (R145 review LOW-1): the top-up writes only where the user round
/// would, and a round with no perms identity returns before `bbc_users`
/// (`no_perms_identity`). A host whose only identity is the inventory one
/// gets no token-less snapshot from the top-up either.
#[test]
fn r150_top_up_needs_a_perms_identity() {
    let _log = log_sink::shared();
    use lanternfish_daemon::engine::bbc_tokenless_top_up;
    use lanternfish_scm::cred::SecretRef;
    use lanternfish_scm::hosts::bbcloud::{BbcConfig, BbcCred, BbcHost, BbcIdentity, BbcRole};
    use lanternfish_scm::model::IdentityId;
    let mut f = fx();
    let inv = secret(f._dir.path(), "inv-only", "inv-token\n");
    let lanternfish_daemon::sync::Adapter::Bbc(s) = &mut f.hs.adapter else {
        panic!("a bbc host");
    };
    s.host = BbcHost::new(
        HostId::new("bbc").unwrap(),
        f.swap.clone(),
        [(
            IdentityId("inventory".into()),
            BbcIdentity {
                secret: SecretRef::File(inv.into()),
                cred: BbcCred::AccessToken,
                roles: [BbcRole::Inventory].into(),
                account_uuid: None,
            },
        )]
        .into(),
        BbcConfig {
            workspaces: vec!["acme".into()],
            git_base: "https://bbc.example.test".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.host.identity_for(BbcRole::Perms).is_none());
    let erin = "{e0000000-0000-4000-8000-0000000000e1}";
    claim(&mut f.store, "oidc:erin", erin);
    assert_eq!(bbc_tokenless_top_up(&mut f.store, &f.hs).unwrap(), 0);
    assert!(
        f.store
            .current_snapshot(&user_scope(erin))
            .unwrap()
            .is_none(),
        "no perms identity: left to the user round, which writes nothing either"
    );
}

/// R150 (R145 review LOW-4): an IdP link lapses 24 h after its token
/// (`idp_link_ttl_s`), and the user round stops refreshing the account's
/// token-less snapshot. When the user signs in again the link comes back
/// but the snapshot is old, so answers read "permissions older than" until
/// the next user round. The top-up re-dates that snapshot when it is older
/// than the user interval: the fact it states (no delegated token is
/// configured) is re-read from the live config at the write, so it is no
/// fresher than its evidence. Only the token-less snapshot itself is
/// re-dated: a young one, an incomplete one (a retraction), one committed
/// by another identity (a token's listing) and one whose scope owns a
/// suspension are left to the user round.
#[test]
fn r150_relinked_tokenless_account_is_re_dated_not_left_aged() {
    let _log = log_sink::shared();
    use lanternfish_daemon::engine::bbc_tokenless_top_up;
    use lanternfish_scm::guard::{GuardConfig, SweepObservation, assess};
    use lanternfish_scm::model::{Granularity, IdentityId, LossReason, PermSnapshot};
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    // The repos must be known for gina's suspension.
    f.setup();
    let now = UnixMillis::now();
    let every = i64::try_from(f.hs.user_sync_every.as_millis()).unwrap();
    let old = UnixMillis(now.0 - 2 * every);
    let young = UnixMillis(now.0 - every / 2);
    let (erin, hal, ivy, jo, gina) = (
        "{e0000000-0000-4000-8000-0000000000e1}",
        "{e0000000-0000-4000-8000-0000000000e4}",
        "{e0000000-0000-4000-8000-0000000000e5}",
        "{e0000000-0000-4000-8000-0000000000e6}",
        "{e0000000-0000-4000-8000-0000000000e3}",
    );
    // LOW-1 (R150 review): one guard each. `kay` is complete and empty but
    // holds one grant; `lou` is empty and incomplete with no loss reason;
    // `max` is complete and empty but carries a loss reason.
    let (kay, lou, max) = (
        "{e0000000-0000-4000-8000-0000000000e7}",
        "{e0000000-0000-4000-8000-0000000000e8}",
        "{e0000000-0000-4000-8000-0000000000e9}",
    );
    let sync_id = f.hs.identity.id.clone();
    let a = assess(&GuardConfig::default(), &SweepObservation::default());
    let mut put_with = |acct: &str,
                        as_of: UnixMillis,
                        complete: bool,
                        lossy: Vec<LossReason>,
                        grants: Vec<lanternfish_scm::model::Grant>,
                        identity: IdentityId| {
        f.store
            .commit_perm_snapshot(
                &PermSnapshot {
                    scope: user_scope(acct),
                    as_of,
                    granularity: Granularity::Repo,
                    grants,
                    visibility: None,
                    complete,
                    lossy,
                    identity,
                },
                &a,
                None,
                now,
            )
            .unwrap();
    };
    let removed = || {
        vec![LossReason::Other(
            lanternfish_daemon::engine::BBC_USER_TOKEN_REMOVED.into(),
        )]
    };
    let mut put = |acct: &str, as_of: UnixMillis, complete: bool, identity: IdentityId| {
        let lossy = if complete { vec![] } else { removed() };
        put_with(acct, as_of, complete, lossy, vec![], identity)
    };
    put(erin, old, true, sync_id.clone());
    put(hal, young, true, sync_id.clone());
    put(ivy, old, false, sync_id.clone());
    put(jo, old, true, IdentityId(format!("user:{jo}")));
    put(gina, old, true, sync_id.clone());
    let one_grant = vec![lanternfish_scm::model::Grant {
        subject: lanternfish_scm::model::Subject::Account(kay.into()),
        unit: lanternfish_scm::model::AclUnit::Repo { repo: key("app") },
        level: None,
        evidence_as_of: None,
    }];
    put_with(kay, old, true, vec![], one_grant, sync_id.clone());
    put_with(lou, old, false, vec![], vec![], sync_id.clone());
    put_with(max, old, true, removed(), vec![], sync_id.clone());
    f.store
        .suspend_grant(
            &user_scope(gina),
            &key("app"),
            &lanternfish_scm::model::Subject::Account(gina.into()),
            lanternfish_daemon::engine::BBC_USER_DENY,
            UnixMillis::now(),
            UnixMillis::now(),
        )
        .unwrap();
    let id_of = |st: &Store, acct: &str| {
        st.current_snapshot(&user_scope(acct))
            .unwrap()
            .unwrap()
            .snapshot_id
    };
    let kept: Vec<_> = [hal, ivy, jo, gina, kay, lou, max]
        .iter()
        .map(|a| (*a, id_of(&f.store, a)))
        .collect();
    // The users sign in again: their IdP links come back.
    for (p, acct) in [
        ("oidc:erin", erin),
        ("oidc:hal", hal),
        ("oidc:ivy", ivy),
        ("oidc:jo", jo),
        ("oidc:gina", gina),
        ("oidc:kay", kay),
        ("oidc:lou", lou),
        ("oidc:max", max),
    ] {
        claim(&mut f.store, p, acct);
    }
    assert_eq!(bbc_tokenless_top_up(&mut f.store, &f.hs).unwrap(), 1);
    let e = f
        .store
        .current_snapshot(&user_scope(erin))
        .unwrap()
        .unwrap();
    assert!(e.as_of.0 >= now.0, "re-dated: {e:?}");
    assert!(e.complete && e.grants.is_empty() && e.identity == sync_id);
    for (acct, id) in &kept {
        assert_eq!(id_of(&f.store, acct), *id, "{acct} is left to the round");
    }
    // Now young: the next tick writes nothing.
    assert_eq!(bbc_tokenless_top_up(&mut f.store, &f.hs).unwrap(), 0);
    assert_eq!(id_of(&f.store, erin), e.snapshot_id);
}

// ---- R78 (b): the permission round under the loop's budget ---------------

/// The permission-endpoint requests a transport saw.
fn perm_calls(t: &ReplayTransport) -> Vec<String> {
    t.log()
        .into_iter()
        .map(|r| r.path_and_query)
        .filter(|p| p.contains("/permissions/repositories"))
        .collect()
}

/// B4: a 429 on the sweep pauses the perms bucket in the loop's budget.
/// The round stops at once (the second workspace is not asked), and the
/// next round, inside the pause, sends nothing at all: deferred, not
/// 429-looped. The skip is honest: the host's freshness does not advance,
/// so past max_staleness access closes and the answer says so.
#[test]
fn bbc_throttled_sweep_is_deferred_not_looped() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    f.setup();
    let swept = f.last_sweep().expect("first sweep finished");
    assert_eq!(f.hint_at("dave", clock_now()), "");

    let acme = enc(&uuid_of("workspaces", "acme"));
    let mut t = replay_with(tools_row);
    t.add(
        ReplayKey {
            method: Method::Get,
            path_and_query: format!(
                "/2.0/workspaces/{acme}/permissions/repositories?pagelen=2&sort=repository.created_on&page=1"
            ),
            sudo: Some("perms".into()),
        },
        json(429, serde_json::json!({"type": "error", "error": {"message": "Rate limit"}})),
    );
    let t = Arc::new(t);
    *f.swap.0.lock().unwrap() = t.clone();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut budget = f.hs.budget().unwrap();
    lanternfish_daemon::engine::perm_round(&mut f.store, &f.hs, true, false, &mut budget, &stop)
        .unwrap();
    // One call, the 429; beta's sweep was never asked.
    assert_eq!(perm_calls(&t).len(), 1, "{:?}", perm_calls(&t));

    // The next round inside the pause sends nothing to the host.
    let t2 = Arc::new(replay_with(tools_row));
    *f.swap.0.lock().unwrap() = t2.clone();
    lanternfish_daemon::engine::perm_round(&mut f.store, &f.hs, true, false, &mut budget, &stop)
        .unwrap();
    assert!(perm_calls(&t2).is_empty(), "{:?}", perm_calls(&t2));
    assert!(t2.log().is_empty(), "{:?}", t2.log());

    // Honest: freshness did not advance, so the evidence ages out.
    assert_eq!(f.last_sweep(), Some(swept));
    let later = UnixMillis(UnixMillis::now().0 + 86_401_000);
    assert!(f.readable_at("alice", later).is_empty());
    let late = clock_now();
    late.advance(Duration::from_secs(86_401));
    let h = f.hint_at("dave", late);
    assert!(h.contains("host bbc: permissions older than"), "{h}");

    // A fresh budget (the pause over): the round runs again.
    let t3 = Arc::new(replay_with(tools_row));
    *f.swap.0.lock().unwrap() = t3.clone();
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert!(!perm_calls(&t3).is_empty());
    assert!(f.last_sweep() > Some(swept));
}

/// S3: a sweep row for a repo the inventory does not list is a discovery
/// hint, counted for the operator (gauge) once every workspace answered.
#[test]
fn bbc_discovery_hints_are_counted() {
    let _log = log_sink::shared();
    let beta = enc(&uuid_of("workspaces", "beta"));
    let unknown = |v: &mut serde_json::Value| {
        for e in v["exchanges"].as_array_mut().unwrap() {
            let p = e["path"].as_str().unwrap().to_string();
            if e["sudo"] == "perms"
                && p.starts_with(&format!(
                    "/2.0/workspaces/{beta}/permissions/repositories?pagelen=2&sort="
                ))
            {
                e["body"]["size"] = 2.into();
                e["body"]["values"]
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({
                        "permission": "read", "type": "repository_permission",
                        "repository": {"type": "repository",
                                       "uuid": "{d0000000-0000-4000-8000-0000000000fd}"},
                        "user": {"type": "user", "uuid": uuid_of("accounts", "alice")}
                    }));
            }
        }
    };
    let mut f = fx();
    let hints = |f: &Fx| match &f.hs.adapter {
        lanternfish_daemon::sync::Adapter::Bbc(s) => s.status.lock().unwrap().discovery_hints,
        _ => unreachable!(),
    };
    assert_eq!(hints(&f), None);
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(unknown));
    f.setup();
    assert_eq!(hints(&f), Some(1));
    // Still there next sweep (persisting: logged at warn); the hint grants
    // nothing.
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(hints(&f), Some(1));
    assert_eq!(f.readable("alice"), ["app", "lib", "site"]);
    // Gone from the rows: zero.
    *f.swap.0.lock().unwrap() = Arc::new(replay());
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(hints(&f), Some(0));
}

/// R154: beta's permission rows give `who` read on a repo the inventory
/// does not list (the R142 audit's MEDIUM-1 scenario).
fn undiscovered_row(who: &'static str) -> impl Fn(&mut serde_json::Value) {
    let beta = enc(&uuid_of("workspaces", "beta"));
    move |v: &mut serde_json::Value| {
        for e in v["exchanges"].as_array_mut().unwrap() {
            let p = e["path"].as_str().unwrap().to_string();
            if e["sudo"] == "perms"
                && p.starts_with(&format!(
                    "/2.0/workspaces/{beta}/permissions/repositories?pagelen=2&sort="
                ))
            {
                e["body"]["size"] = 2.into();
                e["body"]["values"]
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({
                        "permission": "read", "type": "repository_permission",
                        "repository": {"type": "repository",
                                       "uuid": "{d0000000-0000-4000-8000-0000000000fd}"},
                        "user": {"type": "user", "uuid": uuid_of("accounts", who)}
                    }));
            }
        }
    }
}

/// The disclosure of a host whose permission account lists repositories
/// the inventory cannot (R154).
const UNDISCOVERED: &str = "repositories the permission account lists are not indexed";

/// R154 (R142 audit MEDIUM-1, hard rule "nothing silently partial"): a
/// repo the perms sweep lists but the inventory does not is never indexed.
/// Once its hint persists across two finished passes, every answer on the
/// host says so (`perm_stale`, so `complete: false`); one pass alone (a
/// repo created mid-sweep) does not. A restart keeps it, and a pass with no
/// hints clears it. The hint never grants.
#[test]
fn r154_undiscovered_repos_make_answers_incomplete() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(undiscovered_row("alice")));
    f.setup();
    // One finished pass: possibly a repo created mid-sweep, not yet said.
    let h = f.hint_at("alice", clock_now());
    assert!(!h.contains(UNDISCOVERED), "{h}");
    // The second finished pass still sees it: every answer on the host
    // says so, the reader's and a non-reader's alike.
    round(&mut f.store, &f.hs, true, false).unwrap();
    for p in ["alice", "bob", "dave"] {
        let h = f.hint_at(p, clock_now());
        assert!(h.contains(UNDISCOVERED), "{p}: {h}");
    }
    assert_eq!(f.readable("alice"), ["app", "lib", "site"]);
    // A restart (a new sync role over the same store) keeps it: its first
    // pass cannot tell a persisting hint from a new one.
    let cfg = check(&config_text(f._dir.path())).unwrap();
    f.hs = HostSync::bbc(
        &cfg,
        &cfg.hosts[0],
        f.swap.clone(),
        GitOptions::new(f._dir.path().join("tmp")),
    )
    .unwrap();
    // Its first pass needs a listing (a pass does not finish over repos
    // with no listing row in this process).
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    round(&mut f.store, &f.hs, true, false).unwrap();
    let lanternfish_daemon::sync::Adapter::Bbc(s) = &f.hs.adapter else {
        unreachable!()
    };
    // The pass finished (the gauge is set) and the clause is kept.
    assert_eq!(s.status.lock().unwrap().discovery_hints, Some(1));
    let h = f.hint_at("alice", clock_now());
    assert!(h.contains(UNDISCOVERED), "{h}");
    // The inventory account gets read (the row goes): one finished pass
    // with no hints clears it.
    *f.swap.0.lock().unwrap() = Arc::new(replay());
    round(&mut f.store, &f.hs, true, false).unwrap();
    let lanternfish_daemon::sync::Adapter::Bbc(s) = &f.hs.adapter else {
        unreachable!()
    };
    assert_eq!(s.status.lock().unwrap().discovery_hints, Some(0));
    for p in ["alice", "bob", "dave"] {
        let h = f.hint_at(p, clock_now());
        assert!(!h.contains(UNDISCOVERED), "{p}: {h}");
    }
}

/// R154, the red of the audit's scenario: with nothing else to disclose
/// (`tools`, the stand's only private repo with no reading row, made public
/// so no snapshot is incomplete), an answer that misses the undiscovered
/// repo was complete (`""`). Now, after the second finished pass, it names
/// exactly the host-wide condition, for the reader (alice) and a
/// token-less non-reader (dave) alike.
#[test]
fn r154_an_undiscovered_repo_alone_makes_answers_incomplete() {
    let _log = log_sink::shared();
    let mut f = fx();
    let row = undiscovered_row("alice");
    let tools = uuid_of("repos", "tools");
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(move |v: &mut serde_json::Value| {
        row(v);
        for e in v["exchanges"].as_array_mut().unwrap() {
            if let Some(vals) = e["body"]["values"].as_array_mut() {
                for r in vals {
                    if r["uuid"] == tools.as_str() && r["is_private"] == true {
                        r["is_private"] = false.into();
                    }
                }
            }
        }
    }));
    f.setup();
    // One finished pass: nothing to disclose yet.
    assert_eq!(f.hint_at("dave", clock_now()), "");
    round(&mut f.store, &f.hs, true, false).unwrap();
    let want = format!("host bbc: {UNDISCOVERED}");
    assert_eq!(f.hint_at("dave", clock_now()), want);
    assert_eq!(f.hint_at("alice", clock_now()), want);
}

/// R154, hidden equals absent: the clause is a host-wide fact. A principal
/// who can read the undiscovered repo on the host and one who cannot get
/// byte-identical disclosures, in a world where the repo is theirs and one
/// where it is someone else's.
#[test]
fn r154_undiscovered_clause_is_the_same_for_readers_and_non_readers() {
    let _log = log_sink::shared();
    let world = |who: &'static str| {
        let mut f = fx();
        *f.swap.0.lock().unwrap() = Arc::new(replay_with(undiscovered_row(who)));
        f.setup();
        round(&mut f.store, &f.hs, true, false).unwrap();
        let c = clock_now();
        (f.hint_at("alice", c.clone()), f.hint_at("bob", c), f)
    };
    let (alice_a, bob_a, _fa) = world("alice");
    let (alice_b, bob_b, _fb) = world("bob");
    assert!(alice_a.contains(UNDISCOVERED), "{alice_a}");
    assert_eq!(alice_a, alice_b, "alice: her repo vs bob's");
    assert_eq!(bob_a, bob_b, "bob: alice's repo vs his");
    assert_eq!(alice_a, bob_a, "a reader vs a non-reader");
}

/// `tools` made public, as in R154's quiet world: nothing else is
/// disclosed, so the baseline answer is complete (`""`).
fn pub_tools(v: &mut serde_json::Value) {
    let tools = uuid_of("repos", "tools");
    for e in v["exchanges"].as_array_mut().unwrap() {
        if let Some(vals) = e["body"]["values"].as_array_mut() {
            for r in vals {
                if r["uuid"] == tools.as_str() && r["is_private"] == true {
                    r["is_private"] = false.into();
                }
            }
        }
    }
}

/// The inventory account loses read on beta's `site`: its listing of beta
/// answers, empty. The permission sweep still names `site` (alice reads
/// it).
fn drop_site(v: &mut serde_json::Value) {
    let beta = enc(&uuid_of("workspaces", "beta"));
    for e in v["exchanges"].as_array_mut().unwrap() {
        let p = e["path"].as_str().unwrap().to_string();
        if e["sudo"] == "inv" && p.starts_with(&format!("/2.0/repositories/{beta}?pagelen=2")) {
            e["body"]["values"] = serde_json::json!([]);
            e["body"]["size"] = 0.into();
        }
    }
}

/// The generative world's beta repos: `site` (the stand's) and two more,
/// all private, in listing order.
const GEN_REPOS: [(&str, &str); 3] = [
    ("site", "{d0000000-0000-4000-8000-000000000004}"),
    ("x", "{d0000000-0000-4000-8000-0000000000e1}"),
    ("y", "{d0000000-0000-4000-8000-0000000000e2}"),
];

/// How beta's inventory listing answers in one generative step.
#[derive(Debug, Clone, Copy, PartialEq)]
enum GenListing {
    Answers,
    /// Page 1 answers 500: nothing of beta is read.
    FailsFirst,
    /// The last page answers 500 (page 1's rows were read).
    FailsLast,
}

/// One step of the generative world: which beta repos the inventory
/// account lists, which the permission sweep names (alice reads them),
/// and how the listing answers.
#[derive(Debug, Clone)]
struct GenStep {
    listed: [bool; 3],
    named: [bool; 3],
    listing: GenListing,
}

/// The stand edited to `step`'s beta (with `tools` public, so nothing
/// else is disclosed).
fn gen_world(step: &GenStep) -> ReplayTransport {
    let beta_uuid = uuid_of("workspaces", "beta");
    let beta = enc(&beta_uuid);
    let stand = stand();
    let site_row = stand["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| {
            e["sudo"] == "inv"
                && e["path"]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("/2.0/repositories/{beta}?pagelen=2"))
        })
        .unwrap()["body"]["values"][0]
        .clone();
    let repo_row = |i: usize| {
        let (slug, uuid) = GEN_REPOS[i];
        let mut r = site_row.clone();
        r["uuid"] = uuid.into();
        r["slug"] = slug.into();
        r["name"] = slug.into();
        r["full_name"] = format!("beta/{slug}").into();
        r["created_on"] = format!("2026-01-0{}T00:00:00.000000+00:00", i + 1).into();
        r
    };
    let perm_row = |i: usize| {
        serde_json::json!({
            "permission": "read", "type": "repository_permission",
            "repository": {"type": "repository", "uuid": GEN_REPOS[i].1,
                           "full_name": format!("beta/{}", GEN_REPOS[i].0)},
            "user": {"type": "user", "uuid": uuid_of("accounts", "alice")}
        })
    };
    // Pages of two, with `next` links, as the host gives them.
    let pages = |base: &str, rows: Vec<serde_json::Value>| -> Vec<(String, serde_json::Value)> {
        let n = rows.len();
        let count = n.div_ceil(2).max(1);
        (0..count)
            .map(|p| {
                let path = format!("{base}&page={}", p + 1);
                let mut body = serde_json::json!({
                    "page": p + 1, "pagelen": 2, "size": n,
                    "values": rows.iter().skip(p * 2).take(2).cloned().collect::<Vec<_>>(),
                });
                if p + 1 < count {
                    body["next"] = format!("{API}{base}&page={}", p + 2).into();
                }
                (path, body)
            })
            .collect()
    };
    let inv_base = format!("/2.0/repositories/{beta}?pagelen=2&sort=created_on");
    let perm_base = format!(
        "/2.0/workspaces/{beta}/permissions/repositories?pagelen=2&sort=repository.created_on"
    );
    let inv_pages = pages(
        &inv_base,
        (0..3).filter(|i| step.listed[*i]).map(repo_row).collect(),
    );
    let perm_pages = pages(
        &perm_base,
        (0..3).filter(|i| step.named[*i]).map(perm_row).collect(),
    );
    let fail = match step.listing {
        GenListing::Answers => None,
        GenListing::FailsFirst => Some(inv_pages[0].0.clone()),
        GenListing::FailsLast => Some(inv_pages.last().unwrap().0.clone()),
    };
    let tools = uuid_of("repos", "tools");
    let mut t = replay_with(move |v: &mut serde_json::Value| {
        let ex = v["exchanges"].as_array_mut().unwrap();
        ex.retain(|e| {
            let p = e["path"].as_str().unwrap();
            !(p.starts_with(&inv_base) || p.starts_with(&perm_base))
        });
        for e in ex.iter_mut() {
            if let Some(vals) = e["body"]["values"].as_array_mut() {
                for r in vals {
                    if r["uuid"] == tools.as_str() && r["is_private"] == true {
                        r["is_private"] = false.into();
                    }
                }
            }
        }
        for (sudo, pages) in [("inv", &inv_pages), ("perms", &perm_pages)] {
            for (path, body) in pages.iter() {
                ex.push(serde_json::json!({
                    "method": "GET", "path": path, "sudo": sudo, "status": 200,
                    "headers": {"content-type": "application/json"}, "body": body,
                }));
            }
        }
    });
    if let Some(p) = fail {
        add(&mut t, "inv", p, 500);
    }
    t
}

/// R142 final pass A, the independent oracle: seeded sequences of beta's
/// listing states (listed, lost read, regained, deleted, listing failed
/// on its first or its last page), with permission rows that may or may
/// not name each repo. One step is a sync round as the daemon runs it:
/// the inventory, the revival of what it listed again, a permission
/// round. The oracle knows nothing of the passes, the memo or the
/// adapter; after every step it checks, from the world and the store
/// alone:
/// - P1 (zero false negatives): a repo the permission sweep has named
///   while it was not in the index (stored `Gone`, or never stored) for
///   two steps in a row is disclosed: every principal's answer carries
///   the undiscovered clause (R154's two-pass window is the documented
///   residual).
/// - P2 (no false "gone"): a repo is stored `Gone` only if the last
///   listing of beta that answered whole left it out.
/// - P3 (the clause goes away): after a step whose listing answered and
///   listed every repo the sweep named, nobody's answer carries it.
/// - Hidden equals absent: alice (a reader of every named repo), bob and
///   dave (readers of none) get the same clause.
#[test]
fn r142a_generative_listing_states_never_hide_a_named_repo() {
    let _log = log_sink::shared();
    use rand::{Rng, SeedableRng};
    let seeds: u64 = std::env::var("R142A_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(24);
    // Steps whose listing failed after page 1, where page 1 named a repo
    // the store held `Gone` (the path m4 and "late" break).
    let mut gone_reread = 0u32;
    for seed in 0..seeds {
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(0x142a_0000 + seed);
        let mut f = fx();
        let mut unlisted = Default::default();
        // Every repo listed and read once: the index holds them.
        let mut step = GenStep {
            listed: [true; 3],
            named: [true; 3],
            listing: GenListing::Answers,
        };
        let mut streak = [0u32; 3];
        // A repo set `Gone` at a step whose sweep named it, and named in
        // every step since while still absent (fixes LOW-1).
        let mut just_gone = [false; 3];
        let mut last_answered = [true; 3];
        let mut trace = Vec::new();
        for n in 0..12 {
            let users = n > 0 && rng.random_bool(0.5);
            if n > 0 {
                for i in 0..3 {
                    // listed+named, lost read, deleted, listed unread.
                    let (l, r) = match rng.random_range(0..8) {
                        0..=3 => (true, true),
                        4..=5 => (false, true),
                        6 => (false, false),
                        _ => (true, false),
                    };
                    step.listed[i] = l;
                    step.named[i] = r;
                }
                // Biased toward the part-read path (review LOW-2): a
                // listing that fails on its last page after page 1 named
                // a gone repo again. It is drawn more often while a repo
                // is gone, and lists every repo, so page 1 (`site`, `x`)
                // is read and page 2 (`y`) fails.
                let any_gone = GEN_REPOS
                    .iter()
                    .any(|(slug, _)| gen_state(&f, slug) == Some(RepoState::Gone));
                step.listing = match (any_gone, rng.random_range(0..6)) {
                    (_, 0) => GenListing::FailsFirst,
                    (_, 1) | (true, 2..=3) => GenListing::FailsLast,
                    _ => GenListing::Answers,
                };
                if step.listing == GenListing::FailsLast {
                    step.listed = [true; 3];
                }
            }
            trace.push(step.clone());
            let before: Vec<Option<RepoState>> = GEN_REPOS
                .iter()
                .map(|(slug, _)| gen_state(&f, slug))
                .collect();
            if step.listing == GenListing::FailsLast
                && (0..2).any(|i| before[i] == Some(RepoState::Gone))
            {
                gone_reread += 1;
            }
            *f.swap.0.lock().unwrap() = Arc::new(gen_world(&step));
            let keys = inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
                .unwrap()
                .expect("acme was listed");
            lanternfish_daemon::sync::revive(&mut f.store, &keys, UnixMillis::now()).unwrap();
            round(&mut f.store, &f.hs, true, users).unwrap();
            let answered = step.listing == GenListing::Answers;
            if answered {
                last_answered = step.listed;
            }
            let c = clock_now();
            let hints: Vec<String> = ["alice", "bob", "dave"]
                .iter()
                .map(|p| f.hint_at(p, c.clone()))
                .collect();
            let ctx = format!("seed {seed} step {n}: {trace:#?}\nhints {hints:?}");
            let mut must = false;
            for (i, (slug, _)) in GEN_REPOS.iter().enumerate() {
                let state = gen_state(&f, slug);
                let absent = matches!(state, None | Some(RepoState::Gone));
                let went = state == Some(RepoState::Gone)
                    && matches!(before[i], Some(s) if s != RepoState::Gone);
                streak[i] = if absent && step.named[i] {
                    streak[i] + 1
                } else {
                    0
                };
                just_gone[i] = absent && step.named[i] && (went || just_gone[i]);
                must |= streak[i] >= 2 || just_gone[i];
                if state == Some(RepoState::Gone) {
                    assert!(
                        !last_answered[i],
                        "P2: {} gone while the last whole listing named it\n{ctx}",
                        GEN_REPOS[i].0
                    );
                }
            }
            if must {
                for h in &hints {
                    assert!(h.contains(UNDISCOVERED), "P1: undisclosed\n{ctx}");
                }
            }
            let all_listed = (0..3).all(|i| !step.named[i] || step.listed[i]);
            if answered && all_listed {
                for h in &hints {
                    assert!(!h.contains(UNDISCOVERED), "P3: stale clause\n{ctx}");
                }
            }
            // Hidden equals absent: the non-readers' answers name nothing
            // of the repos; alice's may add her own listing's clause (a
            // user round's listing named a repo the index lacks), never
            // remove the host-wide one.
            assert_eq!(hints[1], hints[2], "hidden equals absent\n{ctx}");
            assert_eq!(
                hints[0].contains(UNDISCOVERED),
                hints[1].contains(UNDISCOVERED),
                "host-wide clause\n{ctx}"
            );
        }
    }
    eprintln!("part-read listings that named a gone repo again: {gone_reread}");
    assert!(
        gone_reread > 0,
        "the generator never re-read a gone repo in a part-read listing"
    );
}

/// The stored state of the generative world's beta repo `slug`.
fn gen_state(f: &Fx, slug: &str) -> Option<RepoState> {
    let (_, uuid) = GEN_REPOS.iter().find(|(s, _)| *s == slug).unwrap();
    let k = RepoKey::new(
        HostId::new("bbc").unwrap(),
        HostRepoId::new(uuid.to_string()).unwrap(),
    );
    f.store.repo(&k).unwrap().map(|r| r.state)
}

/// R142 final pass A, the class: `site` is `Gone` (lost read), then a
/// beta listing fails after page 1, which names `site` again (the adapter
/// reads it) while the store keeps beta as it was, then complete listings
/// leave it out again. The round still treats `site` as unknown, so its
/// row is a hint and the clause appears; it does not stay known to the
/// adapter for good (mutant m4: forgetting only at the `Gone` write).
#[test]
fn r142a_a_gone_repo_read_again_by_a_failed_listing_is_still_disclosed() {
    let _log = log_sink::shared();
    let mut f = fx();
    let mut unlisted = Default::default();
    let mut step_with = |f: &mut Fx, listed: [bool; 3], listing: GenListing| {
        let step = GenStep {
            listed,
            named: [true; 3],
            listing,
        };
        *f.swap.0.lock().unwrap() = Arc::new(gen_world(&step));
        let keys = inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
            .unwrap()
            .expect("acme was listed");
        lanternfish_daemon::sync::revive(&mut f.store, &keys, UnixMillis::now()).unwrap();
        round(&mut f.store, &f.hs, true, false).unwrap();
    };
    // No user round runs here, so each answer may also say its principal
    // is not yet probed; the host-wide clause must be there for all.
    let disclosed = |f: &Fx, at: &str| {
        for p in ["alice", "bob", "dave"] {
            let h = f.hint_at(p, clock_now());
            assert!(h.contains(UNDISCOVERED), "{at}: {p}: {h}");
        }
        // Hidden equals absent (re-read 2 NIT-2): the whole disclosure,
        // byte for byte.
        let c = clock_now();
        let alice = f.answer_at("alice", c.clone());
        for p in ["bob", "dave"] {
            assert_eq!(f.answer_at(p, c.clone()), alice, "{at}: {p}");
        }
    };
    step_with(&mut f, [true; 3], GenListing::Answers);
    for _ in 0..2 {
        step_with(&mut f, [false, true, true], GenListing::Answers);
    }
    assert_eq!(
        f.store.repo(&key("site")).unwrap().unwrap().state,
        RepoState::Gone
    );
    disclosed(&f, "the gone step");
    // The step where `site`'s streak of named-while-absent steps reaches
    // 2: a "late" forget (after the sweep) leaves it known here, so the
    // pass has no hint and clears the clause.
    step_with(&mut f, [true; 3], GenListing::FailsLast);
    assert_eq!(
        f.store.repo(&key("site")).unwrap().unwrap().state,
        RepoState::Gone,
        "a part-read listing revives nothing"
    );
    disclosed(&f, "the part-read step");
    for n in 0..2 {
        step_with(&mut f, [false, true, true], GenListing::Answers);
        disclosed(&f, &format!("complete listing {n} after the part-read"));
    }
}

/// R142 final pass A, MEDIUM-1 (hard rule "zero false negatives"): an
/// indexed repo the inventory account loses read on goes `Gone` after two
/// complete listings. Its permission rows used to stay out of the
/// discovery hints for as long as the sync role ran (the adapter still
/// knew its uuid), so readers got `complete: true` with no match. Now the
/// adapter forgets a repo the store sets `Gone`, the rows become hints,
/// and R154's host-wide clause appears after two finished passes, the
/// same words for a reader (alice), a non-reader (bob) and a token-less
/// principal (dave).
#[test]
fn r142a_a_repo_the_inventory_loses_is_disclosed() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(pub_tools));
    f.setup();
    assert_eq!(f.hint_at("alice", clock_now()), "", "baseline complete");
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(|v: &mut serde_json::Value| {
        pub_tools(v);
        drop_site(v);
    }));
    let mut unlisted = Default::default();
    for _ in 0..2 {
        inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
            .unwrap()
            .expect("listed");
    }
    assert_eq!(
        f.store.repo(&key("site")).unwrap().unwrap().state,
        RepoState::Gone
    );
    for _ in 0..3 {
        round(&mut f.store, &f.hs, true, false).unwrap();
    }
    let lanternfish_daemon::sync::Adapter::Bbc(s) = &f.hs.adapter else {
        unreachable!()
    };
    let hints = s.status.lock().unwrap().discovery_hints;
    let want = format!("host bbc: {UNDISCOVERED}");
    let alice = f.hint_at("alice", clock_now());
    eprintln!("hints={hints:?} alice's hint: {alice:?}");
    assert_eq!(hints, Some(1));
    assert_eq!(alice, want);
    // Hidden equals absent: the same text for those who cannot read it,
    // also after a user round (alice's own listing still names `site`).
    for p in ["bob", "dave"] {
        assert_eq!(f.hint_at(p, clock_now()), want, "{p}");
    }
    round(&mut f.store, &f.hs, false, true).unwrap();
    for p in ["bob", "dave"] {
        assert_eq!(f.hint_at(p, clock_now()), want, "{p} after a user round");
    }
    let alice = f.hint_at("alice", clock_now());
    assert!(alice.contains(UNDISCOVERED), "{alice}");
}

/// R142 final pass A fixes, LOW-1: a repo the daemon itself just dropped
/// from the index (two complete listings without it) is not a flapping
/// sweep hint, so R154's two-pass window does not apply to it. The first
/// finished pass whose sweep names it discloses it, in the same sync
/// iteration as the `Gone` write, with no extra pass: the same words for
/// a reader (alice), a non-reader (bob) and a token-less principal
/// (dave). When the inventory account regains read, the next round's
/// answer is complete again (no stuck clause).
#[test]
fn r142a_a_repo_just_gone_is_disclosed_at_the_first_pass_naming_it() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(pub_tools));
    f.setup();
    assert_eq!(f.hint_at("alice", clock_now()), "", "baseline complete");
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(|v: &mut serde_json::Value| {
        pub_tools(v);
        drop_site(v);
    }));
    let mut unlisted = Default::default();
    // The daemon's order: inventory, revive, permission round.
    for _ in 0..2 {
        let keys = inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
            .unwrap()
            .expect("listed");
        lanternfish_daemon::sync::revive(&mut f.store, &keys, UnixMillis::now()).unwrap();
        if f.store.repo(&key("site")).unwrap().unwrap().state != RepoState::Gone {
            round(&mut f.store, &f.hs, true, false).unwrap();
            assert_eq!(f.hint_at("bob", clock_now()), "", "still indexed");
        }
    }
    assert_eq!(
        f.store.repo(&key("site")).unwrap().unwrap().state,
        RepoState::Gone
    );
    // One round: the first sweep that names `site` since it went.
    round(&mut f.store, &f.hs, true, false).unwrap();
    let want = format!("host bbc: {UNDISCOVERED}");
    for p in ["alice", "bob", "dave"] {
        assert_eq!(f.hint_at(p, clock_now()), want, "{p} at the first pass");
    }
    // Hidden equals absent (re-read 2 NIT-2): the whole disclosure, byte
    // for byte, not only the hint: alice reads `site`, bob and dave do not.
    let c = clock_now();
    let alice = f.answer_at("alice", c.clone());
    assert!(alice.contains(&want), "{alice}");
    for p in ["bob", "dave"] {
        assert_eq!(f.answer_at(p, c.clone()), alice, "{p} at the first pass");
    }
    // Regained read: listed again, revived, and the next round clears it.
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(pub_tools));
    let keys = inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .expect("listed");
    lanternfish_daemon::sync::revive(&mut f.store, &keys, UnixMillis::now()).unwrap();
    assert_ne!(
        f.store.repo(&key("site")).unwrap().unwrap().state,
        RepoState::Gone
    );
    for n in 0..3 {
        round(&mut f.store, &f.hs, true, false).unwrap();
        for p in ["alice", "bob", "dave"] {
            assert_eq!(
                f.hint_at(p, clock_now()),
                "",
                "{p} round {n} after regaining read"
            );
        }
        let c = clock_now();
        let alice = f.answer_at("alice", c.clone());
        for p in ["bob", "dave"] {
            assert_eq!(
                f.answer_at(p, c.clone()),
                alice,
                "{p} round {n} after regaining read"
            );
        }
    }
}

/// R132's world: beta's inventory listing answers 500 every time (R110
/// lists acme alone), and beta's `site` has no permission row, so the
/// sweep names nothing in beta and gives no discovery hint. `tools` is made
/// public as in R154's quiet world, so nothing else is disclosed. With
/// `site_public`, `site` is public: every principal could read it if it
/// were indexed.
fn r132_world(site_public: bool, beta_blocked: bool) -> ReplayTransport {
    let mut t = replay_with(r132_edit(site_public));
    if beta_blocked {
        add(&mut t, "inv", beta_listing_page1(), 500);
    }
    t
}

/// [`r132_world`]'s edit of the stand, with no listing fault.
fn r132_edit(site_public: bool) -> impl Fn(&mut serde_json::Value) {
    let beta = enc(&uuid_of("workspaces", "beta"));
    let tools = uuid_of("repos", "tools");
    let site = uuid_of("repos", "site");
    move |v: &mut serde_json::Value| {
        for e in v["exchanges"].as_array_mut().unwrap() {
            let p = e["path"].as_str().unwrap().to_string();
            if e["sudo"] == "perms"
                && p.starts_with(&format!(
                    "/2.0/workspaces/{beta}/permissions/repositories?pagelen=2"
                ))
            {
                e["body"]["values"] = serde_json::json!([]);
                e["body"]["size"] = 0.into();
            }
            if let Some(vals) = e["body"]["values"].as_array_mut() {
                for r in vals {
                    let public =
                        r["uuid"] == tools.as_str() || (site_public && r["uuid"] == site.as_str());
                    if public && r["is_private"] == true {
                        r["is_private"] = false.into();
                    }
                }
            }
        }
    }
}

/// One sync round as the daemon runs it: the inventory, then a
/// permission round (a bulk pass of one round).
fn r132_round(f: &mut Fx, users: bool) {
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .expect("acme was listed");
    round(&mut f.store, &f.hs, true, users).unwrap();
}

/// Whether the store holds the inventory's source of the flag.
fn inv_flag(path: &Path) -> bool {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM store_meta WHERE key = 'undiscovered_inv:bbc')",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

/// One inventory attempt with no permission round after it.
fn r132_list(f: &mut Fx) -> Option<Vec<RepoKey>> {
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted).unwrap()
}

/// R132 (from R110's A3 ruling; hard rule "nothing silently partial"): a
/// workspace whose inventory listing keeps failing hides every repository
/// created in it. R154's hints catch one only if a permission row names
/// it; a public repository with no row gave nothing, and every answer
/// said `complete: true` while it was missing. Now the inventory is its
/// own source of the flag: the attempt that leaves beta unlisted sets it,
/// so every answer on the host carries R154's clause, the same words for
/// everyone. An attempt that lists every workspace clears it.
#[test]
fn r132_a_blocked_workspace_inventory_makes_answers_incomplete() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(r132_world(true, true));
    r132_round(&mut f, true);
    let want = format!("host bbc: {UNDISCOVERED}");
    // At once: the attempt itself is the evidence, no pass count.
    for p in ["dave", "alice", "bob"] {
        assert_eq!(f.hint_at(p, clock_now()), want, "{p}");
    }
    r132_round(&mut f, false);
    assert_eq!(f.hint_at("dave", clock_now()), want);
    assert!(f.store.repo(&key("site")).unwrap().is_none());
    // A restart keeps it (the flag is in the store), and its first
    // attempt, before beta has been listed, cannot clear it.
    let cfg = check(&config_text(f._dir.path())).unwrap();
    f.hs = HostSync::bbc(
        &cfg,
        &cfg.hosts[0],
        f.swap.clone(),
        GitOptions::new(f._dir.path().join("tmp")),
    )
    .unwrap();
    r132_round(&mut f, false);
    assert_eq!(f.hint_at("dave", clock_now()), want);
    // beta's listing answers again: `site` is stored, and that attempt
    // clears the clause.
    *f.swap.0.lock().unwrap() = Arc::new(r132_world(true, false));
    r132_list(&mut f).expect("listed");
    assert!(f.store.repo(&key("site")).unwrap().is_some());
    for p in ["dave", "alice"] {
        let h = f.hint_at(p, clock_now());
        assert!(!h.contains(UNDISCOVERED), "{p}: {h}");
    }
}

/// R132 review MEDIUM-1: a complete listing first, then attempts whose
/// listing fails as a whole (every workspace). The clause appears after
/// the first failed attempt, with no permission pass in between, and
/// stays while they fail.
#[test]
fn r132_a_whole_listing_failure_after_a_complete_one_discloses_at_once() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(r132_world(true, false));
    r132_round(&mut f, true);
    let h = f.hint_at("dave", clock_now());
    assert!(!h.contains(UNDISCOVERED), "{h}");
    let mut t = r132_world(true, true);
    add(&mut t, "inv", acme_listing_page1(), 500);
    *f.swap.0.lock().unwrap() = Arc::new(t);
    assert!(r132_list(&mut f).is_none());
    let want = format!("host bbc: {UNDISCOVERED}");
    assert_eq!(f.hint_at("dave", clock_now()), want);
    // An unknown principal is told the same clause (beside "not linked").
    let h = f.hint_at("carol", clock_now());
    assert!(h.contains(UNDISCOVERED), "{h}");
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert!(r132_list(&mut f).is_none());
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(f.hint_at("dave", clock_now()), want);
}

/// R132: a deferred listing (the budget has no room) lists nothing, so
/// the attempt sets the flag; the next complete one clears it.
#[test]
fn r132_a_deferred_listing_discloses_until_one_lists_every_workspace() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(r132_world(true, false));
    r132_round(&mut f, true);
    let mut budget = f.hs.budget().unwrap();
    let b = listing_bucket(&f);
    budget.throttle(&b, Duration::from_secs(600), now_s());
    let mut unlisted = Default::default();
    assert_eq!(list_metered(&mut f, &mut budget, &mut unlisted), None);
    let want = format!("host bbc: {UNDISCOVERED}");
    assert_eq!(f.hint_at("dave", clock_now()), want);
    // A permission pass alone does not clear it.
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(f.hint_at("dave", clock_now()), want);
    let mut budget = f.hs.budget().unwrap();
    assert!(list_metered(&mut f, &mut budget, &mut unlisted).is_some());
    let h = f.hint_at("dave", clock_now());
    assert!(!h.contains(UNDISCOVERED), "{h}");
}

/// R132: a refused listing (a store with acme's repositories but no pin,
/// and the slug acme now names another account's workspace: first use is
/// refused) sets the flag like a failure. The source is cleared by hand
/// before the second attempt, so the attempt's own end sets it, not the
/// process's start.
#[test]
fn r132_a_refused_listing_discloses() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let host = HostId::new("bbc").unwrap();
    assert!(!inv_flag(&f.store_path));
    rusqlite::Connection::open(&f.store_path)
        .unwrap()
        .execute("DELETE FROM workspace_pin", [])
        .unwrap();
    let (_s, hs) = restart(&f, replay_with(slug_taken), |s| s);
    f.hs = hs;
    lanternfish_daemon::engine::bbc_seed(&f.store, &f.hs).unwrap();
    for _ in 0..2 {
        f.store
            .set_undiscovered_inventory(&host, false, UnixMillis::now())
            .unwrap();
        assert!(r132_list(&mut f).is_none(), "the listing is refused");
        assert!(inv_flag(&f.store_path));
        let h = f.hint_at("dave", clock_now());
        assert!(h.contains(UNDISCOVERED), "{h}");
    }
}

/// R132: a workspace listed except one leaves the flag set; clearing
/// needs an attempt that lists every configured workspace, not a clean
/// permission pass.
#[test]
fn r132_clearing_needs_every_workspace_listed() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(r132_world(true, true));
    r132_list(&mut f).expect("acme was listed");
    assert!(inv_flag(&f.store_path));
    for _ in 0..3 {
        round(&mut f.store, &f.hs, true, true).unwrap();
        assert!(inv_flag(&f.store_path), "a pass does not clear it");
    }
    r132_list(&mut f).expect("acme was listed");
    assert!(inv_flag(&f.store_path), "a listing missing beta does not");
    *f.swap.0.lock().unwrap() = Arc::new(r132_world(true, false));
    r132_list(&mut f).expect("listed");
    assert!(!inv_flag(&f.store_path));
}

/// R132: a transport that records, at each request, whether the store
/// holds the inventory's source of the flag.
#[derive(Debug)]
struct FlagProbe {
    inner: Arc<Swap>,
    store_path: std::path::PathBuf,
    seen: Mutex<Vec<bool>>,
}

impl Transport for FlagProbe {
    fn origin(&self) -> &str {
        API
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        self.seen.lock().unwrap().push(inv_flag(&self.store_path));
        self.inner.send(req)
    }
}

/// R132: the time from startup to the first listing counts as unlisted.
/// The previous process listed every workspace and cleared the flag; a
/// new process sets it as the host starts, before any call, it stays set
/// for every request of the first attempt, and the attempt clears it by
/// listing every workspace.
#[test]
fn r132_startup_counts_as_unlisted_until_the_first_listing() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(r132_world(true, false));
    r132_round(&mut f, true);
    assert!(!inv_flag(&f.store_path));
    let probe = Arc::new(FlagProbe {
        inner: f.swap.clone(),
        store_path: f.store_path.clone(),
        seen: Default::default(),
    });
    let cfg = check(&config_text(f._dir.path())).unwrap();
    f.hs = HostSync::bbc(
        &cfg,
        &cfg.hosts[0],
        probe.clone(),
        GitOptions::new(f._dir.path().join("tmp")),
    )
    .unwrap();
    lanternfish_daemon::engine::bbc_seed(&f.store, &f.hs).unwrap();
    // The sync role's start sets it before any call (the credential check
    // and a throttle wait come before the first listing).
    lanternfish_daemon::engine::bbc_inventory_startup(&mut f.store, &f.hs).unwrap();
    assert!(inv_flag(&f.store_path), "not set at the host's start");
    assert!(probe.seen.lock().unwrap().is_empty());
    r132_list(&mut f).expect("listed");
    let seen = probe.seen.lock().unwrap().clone();
    assert!(!seen.is_empty());
    assert!(
        seen.iter().all(|s| *s),
        "a request of the first attempt went out with the flag clear: {seen:?}"
    );
    assert!(!inv_flag(&f.store_path), "the complete listing clears it");
    // A later attempt does not set it as it begins.
    probe.seen.lock().unwrap().clear();
    r132_list(&mut f).expect("listed");
    let seen = probe.seen.lock().unwrap().clone();
    assert!(!seen.is_empty() && seen.iter().all(|s| !*s), "{seen:?}");
}

/// R132, hidden equals absent: the disclosure is the host-wide bit. In one
/// world beta's blocked inventory hides a public repository; in the other
/// it hides a private one only bob reads (a permission row, so also an
/// R154 hint). Alice's, bob's and an unknown principal's (carol) whole
/// hints are byte-identical across the worlds, and bob's (the hidden
/// repo's reader in the second) equals alice's.
#[test]
fn r132_blocked_inventory_discloses_the_same_whatever_is_hidden() {
    let _log = log_sink::shared();
    let world = |site_public: bool| {
        let mut f = fx();
        let mut t = r132_world(site_public, true);
        if !site_public {
            t = {
                let beta = enc(&uuid_of("workspaces", "beta"));
                let site = uuid_of("repos", "site");
                let tools = uuid_of("repos", "tools");
                let mut t = replay_with(move |v: &mut serde_json::Value| {
                    for e in v["exchanges"].as_array_mut().unwrap() {
                        let p = e["path"].as_str().unwrap().to_string();
                        if e["sudo"] == "perms"
                            && p.starts_with(&format!(
                                "/2.0/workspaces/{beta}/permissions/repositories?pagelen=2"
                            ))
                        {
                            e["body"]["values"] = serde_json::json!([{
                                "permission": "read", "type": "repository_permission",
                                "repository": {"type": "repository", "uuid": site.as_str()},
                                "user": {"type": "user", "uuid": uuid_of("accounts", "bob")}
                            }]);
                            e["body"]["size"] = 1.into();
                        }
                        // Only bob reads it: alice's own listing does
                        // not name it (else her own snapshot is
                        // incomplete, a fact about her, not about R132).
                        let alice = e["sudo"] == "alice";
                        if alice && let Some(vals) = e["body"]["values"].as_array_mut() {
                            let before = vals.len();
                            vals.retain(|r| r["uuid"] != site.as_str());
                            let gone = (before - vals.len()) as u64;
                            if let Some(n) = e["body"]["size"].as_u64() {
                                e["body"]["size"] = (n - gone).into();
                            }
                        }
                        if let Some(vals) = e["body"]["values"].as_array_mut() {
                            for r in vals {
                                if r["uuid"] == tools.as_str() && r["is_private"] == true {
                                    r["is_private"] = false.into();
                                }
                            }
                        }
                    }
                });
                add(&mut t, "inv", beta_listing_page1(), 500);
                t
            };
        }
        *f.swap.0.lock().unwrap() = Arc::new(t);
        r132_round(&mut f, true);
        r132_round(&mut f, false);
        let c = clock_now();
        [
            f.hint_at("alice", c.clone()),
            f.hint_at("bob", c.clone()),
            f.hint_at("carol", c),
        ]
    };
    let a = world(true);
    let b = world(false);
    assert!(a[0].contains(UNDISCOVERED), "{}", a[0]);
    assert!(a[2].contains(UNDISCOVERED), "{}", a[2]);
    assert_eq!(a, b, "a public repo hidden vs bob's private one");
    assert_eq!(b[0], b[1], "a non-reader vs the hidden repo's reader");
}

/// R154 re-read NIT-1: a memo the sync role cannot parse sets the flag at
/// the next finished pass (fail closed), and a clean pass clears it.
#[test]
fn r132_an_unreadable_memo_sets_the_flag() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(r132_world(true, false));
    f.store
        .set_undiscovered_memo(&HostId::new("bbc").unwrap(), "{not json")
        .unwrap();
    r132_round(&mut f, true);
    let want = format!("host bbc: {UNDISCOVERED}");
    assert_eq!(f.hint_at("dave", clock_now()), want);
    r132_round(&mut f, false);
    let h = f.hint_at("dave", clock_now());
    assert!(!h.contains(UNDISCOVERED), "{h}");
}

/// R154 re-read LOW-A: a store fault reading the memo (here a value
/// that is not text) no longer fails the round before the finished pass's
/// evidence is counted. R132 review LOW-1: it sets the flag at once (fail
/// closed, as for a memo that does not parse), and the store's memo is
/// not overwritten, so counts kept from before a restart are not wiped.
#[test]
fn r132_a_memo_read_fault_keeps_the_pass_evidence() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(undiscovered_row("alice")));
    {
        let c = rusqlite::Connection::open(&f.store_path).unwrap();
        c.execute(
            "INSERT INTO store_meta (key, value) VALUES ('undiscovered_prev:bbc', x'ff00')",
            [],
        )
        .unwrap();
    }
    f.setup();
    let h = f.hint_at("alice", clock_now());
    assert!(h.contains(UNDISCOVERED), "{h}");
    let memo_is_blob = |f: &Fx| -> bool {
        rusqlite::Connection::open(&f.store_path)
            .unwrap()
            .query_row(
                "SELECT typeof(value) = 'blob' FROM store_meta WHERE key = 'undiscovered_prev:bbc'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert!(memo_is_blob(&f), "the store's memo was overwritten");
    round(&mut f.store, &f.hs, true, false).unwrap();
    let h = f.hint_at("alice", clock_now());
    assert!(h.contains(UNDISCOVERED), "{h}");
    assert!(memo_is_blob(&f));
}

/// The store's window memo as SQLite holds it: its type and, for text,
/// the text.
fn raw_memo(f: &Fx) -> (String, Option<String>) {
    rusqlite::Connection::open(&f.store_path)
        .unwrap()
        .query_row(
            "SELECT typeof(value), CASE typeof(value) WHEN 'text' THEN value END \
             FROM store_meta WHERE key = 'undiscovered_prev:bbc'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

/// R142 final pass A fixes, re-read 2 LOW-3 (mutant b): the `Gone` seed
/// (`seed_gone_hints`) must not write over a window memo it cannot read
/// (`fault`: a store fault, a value that is not text) or parse. Written
/// over, the next finished pass reads a valid memo and never applies
/// R154's fail-closed rule for an unreadable one
/// (`bbc_discovery_memo_unreadable`). `site` is public with no permission
/// row (R132's quiet world), so once `Gone` it is never a hint and the
/// seed alone cannot set the clause: only the unreadable memo can.
fn gone_seed_over_an_unreadable_memo(fault: bool) {
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(r132_world(true, false));
    {
        let c = rusqlite::Connection::open(&f.store_path).unwrap();
        let v = if fault { "x'ff00'" } else { "'{not json'" };
        c.execute(
            &format!(
                "INSERT OR REPLACE INTO store_meta (key, value) VALUES ('undiscovered_prev:bbc', {v})"
            ),
            [],
        )
        .unwrap();
    }
    let before = raw_memo(&f);
    r132_list(&mut f).expect("listed");
    assert!(f.store.repo(&key("site")).unwrap().is_some());
    // The inventory account loses read on `site`: two complete listings
    // without it set it `Gone` (the seed), before any finished pass.
    let quiet = r132_edit(true);
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(move |v: &mut serde_json::Value| {
        quiet(v);
        drop_site(v);
    }));
    let mut unlisted = Default::default();
    for _ in 0..2 {
        inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
            .unwrap()
            .expect("listed");
    }
    assert_eq!(
        f.store.repo(&key("site")).unwrap().unwrap().state,
        RepoState::Gone
    );
    assert_eq!(raw_memo(&f), before, "the seed wrote over the memo");
    assert!(!inv_flag(&f.store_path), "every workspace was listed");
    // The first finished pass: the memo is unreadable, so the clause is
    // set, the same words for everyone.
    round(&mut f.store, &f.hs, true, true).unwrap();
    let want = format!("host bbc: {UNDISCOVERED}");
    for p in ["alice", "bob", "dave"] {
        assert_eq!(f.hint_at(p, clock_now()), want, "{p}");
    }
    if fault {
        assert_eq!(raw_memo(&f), before, "a store fault keeps the memo");
    }
}

#[test]
fn r142a_a_gone_seed_never_writes_over_an_unparseable_memo() {
    let _log = log_sink::shared();
    gone_seed_over_an_unreadable_memo(false);
}

#[test]
fn r142a_a_gone_seed_never_writes_over_an_unreadable_memo() {
    let _log = log_sink::shared();
    gone_seed_over_an_unreadable_memo(true);
}

/// R87 (R78 review L5): a partial sweep's hints are not left in the
/// adapter for the next round to relabel as `user_listing`. acme's sweep
/// fails (a 500), beta's answers with a repo the inventory does not list:
/// the hint is dropped with the partial sweep, and the gauge keeps the
/// last complete sweep's count (none yet).
#[test]
fn bbc_partial_sweep_hints_are_not_carried_over() {
    let _log = log_sink::shared();
    let acme = enc(&uuid_of("workspaces", "acme"));
    let beta = enc(&uuid_of("workspaces", "beta"));
    let unknown = |v: &mut serde_json::Value| {
        for e in v["exchanges"].as_array_mut().unwrap() {
            let p = e["path"].as_str().unwrap().to_string();
            if e["sudo"] == "perms"
                && p.starts_with(&format!(
                    "/2.0/workspaces/{beta}/permissions/repositories?pagelen=2&sort="
                ))
            {
                e["body"]["size"] = 2.into();
                e["body"]["values"]
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({
                        "permission": "read", "type": "repository_permission",
                        "repository": {"type": "repository",
                                       "uuid": "{d0000000-0000-4000-8000-0000000000fd}"},
                        "user": {"type": "user", "uuid": uuid_of("accounts", "alice")}
                    }));
            }
        }
    };
    let mut f = fx();
    let mut t = replay_with(unknown);
    add(
        &mut t,
        "perms",
        format!(
            "/2.0/workspaces/{acme}/permissions/repositories?pagelen=2&sort=repository.created_on&page=1"
        ),
        500,
    );
    *f.swap.0.lock().unwrap() = Arc::new(t);
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    round(&mut f.store, &f.hs, true, false).unwrap();
    let lanternfish_daemon::sync::Adapter::Bbc(s) = &f.hs.adapter else {
        unreachable!()
    };
    assert_eq!(s.status.lock().unwrap().discovery_hints, None);
    assert!(
        s.take_discovered().is_empty(),
        "a partial sweep's hints must not wait for the next round"
    );
}

/// R87 (R78 review L3 i): a per-repo permission sync charges every page of
/// the repo's rows, not only the first. `app` has two pages of rows; made
/// pending again after the first sweep, the next round syncs it on its own
/// and must charge the perms bucket for both pages it sends.
#[test]
fn bbc_per_repo_sync_charges_every_page() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    f.setup();
    // Back to pending: unsynced, then active.
    let now = UnixMillis::now();
    f.store
        .set_repo_state(&key("app"), RepoState::Unsynced, "t", now)
        .unwrap();
    f.store
        .set_repo_state(&key("app"), RepoState::Active, "t", now)
        .unwrap();
    let t = Arc::new(replay_with(tools_row));
    *f.swap.0.lock().unwrap() = t.clone();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut budget = f.hs.budget().unwrap();
    lanternfish_daemon::engine::perm_round(&mut f.store, &f.hs, false, false, &mut budget, &stop)
        .unwrap();
    // Two pages and the re-read of page 1 after page 2 (R111, A6).
    let sent = perm_calls(&t).len();
    assert_eq!(sent, 3, "{:?}", perm_calls(&t));
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let charged = budget.usage(
        &lanternfish_scm::cost::BucketId("rest:sync".into()),
        lanternfish_scm::cost::Tier::PermActive,
        secs,
    );
    assert_eq!(charged, sent as f64, "every page sent is charged");
}

/// The requests a transport saw from one identity (its replay label).
fn sent_by(t: &ReplayTransport, label: &str) -> usize {
    t.log()
        .into_iter()
        .filter(|r| {
            r.headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("authorization")
                    && v.expose() == format!("Bearer {label}-token")
            })
        })
        .count()
}

/// Usage of `bucket` in the permission-active tier, now.
fn charged(budget: &mut lanternfish_scm::cost::Budget, bucket: &str) -> f64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    budget.usage(
        &lanternfish_scm::cost::BucketId(bucket.into()),
        lanternfish_scm::cost::Tier::PermActive,
        secs,
    )
}

/// R87 (R78 review L3 iii): a credential check charges at least the REST
/// calls it sends, to the bucket of the token that sends them. A first
/// round with nothing pending runs only the checks. A hooks identity's
/// check is REST on the hooks token: charged to `rest:hooks`, not the
/// hooks-management bucket.
#[test]
fn bbc_credential_checks_charge_what_they_send() {
    let _log = log_sink::shared();
    let mut f = fx();
    let hooks = secret(f._dir.path(), "hooks", "hooks-token\n");
    let (_s, hs) = restart(&f, replay_with(tools_row), |s| {
        let at = s.find("[[host.bbc.user_token]]").unwrap();
        format!(
            "{}[host.bbc.hooks_identity]\ncred_kind = \"api_token\"\nsecret = \"file:{hooks}\"\n\n{}",
            &s[..at],
            &s[at..]
        )
    });
    let t = Arc::new(replay_with(tools_row));
    *_s.0.lock().unwrap() = t.clone();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut budget = hs.budget().unwrap();
    lanternfish_daemon::engine::perm_round(&mut f.store, &hs, false, false, &mut budget, &stop)
        .unwrap();
    for (label, bucket) in [("perms", "rest:sync"), ("hooks", "rest:hooks")] {
        let sent = sent_by(&t, label);
        assert!(sent > 0, "{label}: checked");
        assert!(
            charged(&mut budget, bucket) >= sent as f64,
            "{label}: sent {sent}, charged {} to {bucket}",
            charged(&mut budget, bucket)
        );
    }
}

/// R124 operator UX review round 1 M2: a credential check's line keeps the
/// line's own `role` (`sync`) and names the identity as `identity_role`,
/// as `perm_sweep_failed` and `inventory_failed` do. A field named `role`
/// would overwrite the line's role (`log::render`), and readers of the log
/// that select `"role":"sync"` (the quick start's `host_problems`) would
/// never see the check.
#[test]
fn bbc_credential_check_lines_keep_the_sync_role() {
    let _log = log_sink::alone();
    let mut f = fx();
    let hooks = secret(f._dir.path(), "hooks", "hooks-token\n");
    let (_s, hs) = restart(&f, replay_with(tools_row), |s| {
        let at = s.find("[[host.bbc.user_token]]").unwrap();
        format!(
            "{}[host.bbc.hooks_identity]\ncred_kind = \"api_token\"\nsecret = \"file:{hooks}\"\n\n{}",
            &s[..at],
            &s[at..]
        )
    });
    *_s.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut budget = hs.budget().unwrap();
    lanternfish_daemon::log::hold();
    lanternfish_daemon::engine::perm_round(&mut f.store, &hs, false, false, &mut budget, &stop)
        .unwrap();
    let lines = lanternfish_daemon::log::take_held();
    let checks: Vec<serde_json::Value> = lines
        .iter()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|v| v["event"] == "bbc_credential_check")
        .collect();
    assert!(!checks.is_empty(), "{lines:?}");
    let mut roles: Vec<&str> = Vec::new();
    for v in &checks {
        assert_eq!(v["role"], "sync", "{v}");
        roles.push(v["identity_role"].as_str().unwrap_or_else(|| panic!("{v}")));
    }
    roles.sort();
    assert!(
        roles.contains(&"perms") && roles.contains(&"hooks"),
        "{roles:?}"
    );
}

/// R87 (R78 review L3 ii): with one token for both roles, the perms
/// identity's check charges at least what it sends. (The daemon gives each
/// identity one role, so a check sends `/2.0/user`, the workspace listing
/// and one lookup and one probe per workspace: the estimate's 2 + 2 per
/// workspace. A guard, passing before R87 too.)
#[test]
fn bbc_one_token_credential_check_charges_what_it_sends() {
    let _log = log_sink::shared();
    let mut f = fx();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let (_s, hs) = restart(&f, replay(), |s| {
        let at = s.find("[host.bbc.inventory_identity]").unwrap();
        let end = at + s[at..].find("\n\n").unwrap();
        format!("{}{}", &s[..at], &s[end..])
    });
    let mut t = replay_with(tools_row);
    for ws in ["acme", "beta"] {
        let u = enc(&uuid_of("workspaces", ws));
        add(
            &mut t,
            "perms",
            format!("/2.0/repositories/{u}?pagelen=1&page=1"),
            200,
        );
    }
    let t = Arc::new(t);
    *_s.0.lock().unwrap() = t.clone();
    let mut budget = hs.budget().unwrap();
    lanternfish_daemon::engine::perm_round(&mut f.store, &hs, false, false, &mut budget, &stop)
        .unwrap();
    let sent = sent_by(&t, "perms");
    assert!(
        charged(&mut budget, "rest:sync") >= sent as f64,
        "one token: sent {sent}, charged {}",
        charged(&mut budget, "rest:sync")
    );
}

// ---- R78 (c): credential checks at start and daily -----------------------

/// `[host.sync_identity]` of the test config with `expires_at = v`.
fn with_expiry(s: String, v: &str) -> String {
    s.replace(
        "[host.sync_identity]\ncred_kind = \"api_token\"\n",
        &format!("[host.sync_identity]\ncred_kind = \"api_token\"\nexpires_at = \"{v}\"\n"),
    )
}

/// The token gauges of `hs`: role → (ok, days_left).
fn tokens(hs: &HostSync) -> std::collections::BTreeMap<String, (Option<bool>, Option<i64>)> {
    match &hs.adapter {
        lanternfish_daemon::sync::Adapter::Bbc(s) => s
            .status
            .lock()
            .unwrap()
            .ops("bbc")
            .tokens
            .into_iter()
            .map(|t| (t.role, (t.ok, t.days_left)))
            .collect(),
        _ => unreachable!(),
    }
}

#[test]
fn bbc_expires_at_is_validated() {
    let _log = log_sink::shared();
    let dir = tempfile::tempdir().unwrap();
    let text = config_text(dir.path());
    assert!(text.contains("[host.sync_identity]\ncred_kind = \"api_token\"\n"));
    check(&with_expiry(text.clone(), "2027-01-31")).unwrap();
    check(&with_expiry(text.clone(), "2027-01-31T12:00:00Z")).unwrap();
    refused(
        &with_expiry(text.clone(), "next spring"),
        "is not YYYY-MM-DD",
    );
    // R78: the perms identity's hourly limit is configurable, in range.
    let limit = |v: &str| {
        text.replace(
            "[host.bbc]\nworkspaces",
            &format!("[host.bbc]\nperms_rest_per_hour = {v}\nworkspaces"),
        )
    };
    assert!(text.contains("[host.bbc]\nworkspaces"));
    check(&limit("500.0")).unwrap();
    refused(&limit("0.0"), "bbc.perms_rest_per_hour must be 1..=10000");
    refused(
        &limit("20000.0"),
        "bbc.perms_rest_per_hour must be 1..=10000",
    );
    refused(
        &text.replace(
            "[host.bbc.inventory_identity]\ncred_kind = \"access_token\"\n",
            "[host.bbc.inventory_identity]\ncred_kind = \"access_token\"\nexpires_at = \"31/01/2027\"\n",
        ),
        "bbc.inventory_identity",
    );
}

/// R74 Track A F9: `check-config` warns when a Bitbucket Cloud host's
/// `max_staleness_s` (the `[perms]` value or the host's own) is at or below
/// the revocation bound's fixed floor, `repo_sweep_interval_s` + 600 s +
/// 900 s: no workspace size fits, and the message names the floor and the
/// fix. Not a refusal: the daemon stays fail closed, and a short bound is
/// how the stand watches evidence age out.
#[test]
fn bbc_staleness_below_the_bound_floor_warns() {
    let _log = log_sink::alone();
    let dir = tempfile::tempdir().unwrap();
    let text = config_text(dir.path());
    let floor_warnings = |t: &str| -> Vec<String> {
        check(t)
            .unwrap()
            .warnings()
            .into_iter()
            .filter(|w| w.contains("fixed floor"))
            .collect()
    };
    assert!(floor_warnings(&text).is_empty(), "the default 86400 s fits");
    let at = "\n[[host]]\nid = \"bbc\"\n";
    assert!(text.contains(at));
    let perms = |v: &str| {
        text.replacen(
            at,
            &format!("\n[perms]\nrepo_sweep_interval_s = 300\nmax_staleness_s = {v}\n{at}"),
            1,
        )
    };
    // The floor at 300 s is 1,800 s.
    assert!(floor_warnings(&perms("1801")).is_empty());
    for v in ["600", "1800"] {
        let w = floor_warnings(&perms(v));
        assert_eq!(w.len(), 1, "{v}: {w:?}");
        assert!(
            w[0].contains(&format!("host bbc: max_staleness_s = {v} is at or below")),
            "{w:?}"
        );
        assert!(w[0].contains("fixed floor of 1800 s"), "{w:?}");
        assert!(w[0].contains("no workspace size fits"), "{w:?}");
        assert!(
            w[0].contains(&format!(
                "the {} s round wait + the {} s inventory interval",
                lanternfish_daemon::bbc::BOUND_W_S,
                lanternfish_daemon::bbc::BOUND_L_S
            )),
            "{w:?}"
        );
        assert!(w[0].contains("raise max_staleness_s above 1800 s"), "{w:?}");
    }
    // The host's own override is the one judged.
    let host = text.replacen(at, &format!("{at}max_staleness_s = 600\n"), 1);
    let w = floor_warnings(&host);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("fixed floor of 2400 s"), "{w:?}");
    let fits = perms("600").replacen(at, &format!("{at}max_staleness_s = 86400\n"), 1);
    assert!(floor_warnings(&fits).is_empty());

    // The sync role's start logs it too, for an operator who skips
    // `check-config` (design decision on F9).
    let logged = |t: &str| -> Vec<serde_json::Value> {
        lanternfish_daemon::log::hold();
        lanternfish_daemon::run::log_bbc_floor_warnings(&check(t).unwrap());
        lanternfish_daemon::log::take_held()
            .iter()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["event"] == "bbc_max_staleness_below_floor")
            .collect()
    };
    assert!(logged(&text).is_empty());
    let ev = logged(&perms("600"));
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(ev[0]["level"], "warn", "{ev:?}");
    assert_eq!(ev[0]["role"], "sync", "{ev:?}");
    let detail = ev[0]["detail"].as_str().unwrap();
    assert!(detail.contains("fixed floor of 1800 s"), "{detail}");
}

/// S1: every sync identity is checked at the first round, by role, with
/// the declared expiry as days left; not again within the day.
#[test]
fn bbc_credentials_are_checked_with_declared_expiry() {
    let _log = log_sink::shared();
    let mut f = fx();
    let at = std::time::SystemTime::now() + Duration::from_secs(40 * 86_400 + 3_600);
    let (swap, hs) = restart(&f, replay(), |s| {
        with_expiry(s, &lanternfish_core::time::rfc3339(at))
    });
    f.hs = hs;
    f.swap = swap;
    assert!(tokens(&f.hs).is_empty(), "nothing checked before a round");
    f.setup();
    let t = tokens(&f.hs);
    assert_eq!(t["perms"], (Some(true), Some(40)), "{t:?}");
    // Accepted, but no expiry declared: ok, days unknown.
    assert_eq!(t["inventory"], (Some(true), None), "{t:?}");
    // Not checked again within the day: no /2.0/user call next round.
    let t2 = Arc::new(replay());
    *f.swap.0.lock().unwrap() = t2.clone();
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert!(
        !t2.log().iter().any(|r| r.path_and_query == "/2.0/user"),
        "{:?}",
        t2.log()
    );
}

/// S1: a dead perms token (401 everywhere) is named: the sweep failure
/// carries the role, and the gauge says not ok until a check passes.
#[test]
fn bbc_dead_perms_token_is_named() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    assert_eq!(tokens(&f.hs)["perms"].0, Some(true));
    let acme = enc(&uuid_of("workspaces", "acme"));
    let mut t = replay();
    add(
        &mut t,
        "perms",
        format!(
            "/2.0/workspaces/{acme}/permissions/repositories?pagelen=2&sort=repository.created_on&page=1"
        ),
        401,
    );
    add(&mut t, "perms", "/2.0/user".into(), 401);
    *f.swap.0.lock().unwrap() = Arc::new(t);
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(tokens(&f.hs)["perms"].0, Some(false));
    // The next round checks it (refused, the reason logged): still not ok.
    // While it keeps failing it is not re-checked every round.
    let t = Arc::new({
        let mut t = replay();
        add(
            &mut t,
            "perms",
            format!(
                "/2.0/workspaces/{acme}/permissions/repositories?pagelen=2&sort=repository.created_on&page=1"
            ),
            401,
        );
        add(&mut t, "perms", "/2.0/user".into(), 401);
        t
    });
    *f.swap.0.lock().unwrap() = t.clone();
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(tokens(&f.hs)["perms"], (Some(false), None));
    let user_calls = |t: &ReplayTransport| {
        t.log()
            .iter()
            .filter(|r| r.path_and_query == "/2.0/user")
            .count()
    };
    assert_eq!(user_calls(&t), 1);
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(user_calls(&t), 1, "not re-checked while failing");
    // The token works again: the sweep clears the refusal and the next
    // round's check passes.
    *f.swap.0.lock().unwrap() = Arc::new(replay());
    round(&mut f.store, &f.hs, true, false).unwrap();
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(tokens(&f.hs)["perms"].0, Some(true));
    assert_eq!(tokens(&f.hs)["inventory"].0, Some(true));
}

/// The inventory access token's check: one listing page of acme.
fn inv_probe() -> String {
    format!(
        "/2.0/repositories/{}?pagelen=1&page=1",
        enc(&uuid_of("workspaces", "acme"))
    )
}

/// Whether the inventory identity sent `r`.
fn by_inv(r: &lanternfish_scm::http::Request) -> bool {
    r.header("Authorization")
        .is_some_and(|v| v.expose() == "Bearer inv-token")
}

/// R74 Track A F7: the inventory token refused, its check refused too
/// (so the next check waits the retry interval), and the listing failing.
fn dead_inventory_token(f: &mut Fx) {
    f.setup();
    assert_eq!(tokens(&f.hs)["inventory"].0, Some(true));
    let mut t = replay();
    add(&mut t, "inv", acme_listing_page1(), 401);
    add(&mut t, "inv", beta_listing_page1(), 401);
    // The access token's check probes the listing (`/2.0/user` is
    // expected to refuse it).
    add(&mut t, "inv", inv_probe(), 401);
    *f.swap.0.lock().unwrap() = Arc::new(t);
    let mut unlisted = Default::default();
    assert!(
        inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
            .unwrap()
            .is_none()
    );
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(tokens(&f.hs)["inventory"].0, Some(false));
}

/// R74 Track A F7: once the inventory token works again, a listing of
/// every workspace clears the refusal and the same round's check passes,
/// so `lf_bbc_credential_ok{role="inventory"}` is 1 again within one round,
/// not after the 600 s retry interval (as the perms token after a sweep).
#[test]
fn bbc_inventory_token_recovers_within_a_round() {
    let _log = log_sink::shared();
    let mut f = fx();
    dead_inventory_token(&mut f);
    let t = Arc::new(replay());
    *f.swap.0.lock().unwrap() = t.clone();
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .expect("listed");
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(tokens(&f.hs)["inventory"].0, Some(true));
    assert!(
        t.log()
            .iter()
            .any(|r| r.path_and_query == inv_probe() && by_inv(r)),
        "the passing answer is a check's, not the listing's"
    );
}

/// R74 Track A F7 review LOW-2 (fail closed): the last check passed, a
/// listing refused the token, the forced re-check answered nothing (a 500),
/// and the next full listing cleared the refusal. The gauge stays 0 until
/// a check passes: the listing alone does not turn it back to 1.
#[test]
fn bbc_inventory_gauge_stays_0_until_a_check_passes() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    assert_eq!(tokens(&f.hs)["inventory"].0, Some(true));
    let mut t = replay();
    add(&mut t, "inv", acme_listing_page1(), 401);
    add(&mut t, "inv", beta_listing_page1(), 401);
    add(&mut t, "inv", inv_probe(), 500);
    *f.swap.0.lock().unwrap() = Arc::new(t);
    let mut unlisted = Default::default();
    assert!(
        inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
            .unwrap()
            .is_none()
    );
    assert_eq!(tokens(&f.hs)["inventory"].0, Some(false));
    // The re-check answers nothing about the token.
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(tokens(&f.hs)["inventory"].0, Some(false));
    // A full listing now clears the refusal, but no check has passed.
    let t = Arc::new(replay());
    *f.swap.0.lock().unwrap() = t.clone();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .expect("listed");
    assert_eq!(
        tokens(&f.hs)["inventory"].0,
        Some(false),
        "a listing alone is not a passing check"
    );
    // The next round's check passes: now it reads 1.
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(tokens(&f.hs)["inventory"].0, Some(true));
    assert!(
        t.log()
            .iter()
            .any(|r| r.path_and_query == inv_probe() && by_inv(r)),
        "the passing answer is a check's"
    );
}

/// R74 Track A F7 review NIT-1 (guard): a one-token host (no
/// `inventory_identity`) is unaffected: the perms token that lists keeps its
/// refusal after a good listing, until a sweep clears it.
#[test]
fn bbc_one_token_listing_does_not_clear_the_perms_refusal() {
    let _log = log_sink::shared();
    let mut f = fx();
    let (swap, hs) = restart(&f, replay_with(one_token), one_token_config);
    let mut unlisted = Default::default();
    inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    round(&mut f.store, &hs, true, false).unwrap();
    assert_eq!(tokens(&hs)["perms"].0, Some(true));
    let mut t = replay_with(one_token);
    add(&mut t, "perms", acme_listing_page1(), 401);
    add(&mut t, "perms", beta_listing_page1(), 401);
    *swap.0.lock().unwrap() = Arc::new(t);
    assert!(
        inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
            .unwrap()
            .is_none()
    );
    assert_eq!(tokens(&hs)["perms"].0, Some(false));
    *swap.0.lock().unwrap() = Arc::new(replay_with(one_token));
    inventory(&mut f.store, &hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .expect("listed");
    assert_eq!(
        tokens(&hs)["perms"].0,
        Some(false),
        "a listing does not clear the perms token's refusal"
    );
}

/// R74 Track A F7 (fail closed): a partial listing (beta fails) proves
/// nothing about the token: the refusal stands and no check is brought
/// forward.
#[test]
fn bbc_inventory_partial_listing_keeps_the_refusal() {
    let _log = log_sink::shared();
    let mut f = fx();
    dead_inventory_token(&mut f);
    let mut t = replay();
    add(&mut t, "inv", beta_listing_page1(), 500);
    let t = Arc::new(t);
    *f.swap.0.lock().unwrap() = t.clone();
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .expect("acme was listed");
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(tokens(&f.hs)["inventory"].0, Some(false));
    assert!(
        !t.log()
            .iter()
            .any(|r| r.path_and_query == inv_probe() && by_inv(r)),
        "not re-checked before the retry interval"
    );
}

/// REST calls by the inventory identity under one repo
/// (`/2.0/repositories/{ws}/{repo}…`: the location check, the read after a
/// fetch, and any pull-request pages), by repo uuid as sent.
fn repo_reads(t: &ReplayTransport) -> std::collections::BTreeMap<String, u32> {
    let mut out = std::collections::BTreeMap::new();
    for r in t.log() {
        let path = r.path_and_query.split('?').next().unwrap_or_default();
        let inv = r
            .header("Authorization")
            .is_some_and(|v| v.expose() == "Bearer inv-token");
        let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        if inv && segs.len() >= 4 && segs[1] == "repositories" {
            *out.entry(segs[3].to_string()).or_default() += 1;
        }
    }
    out
}

/// R95 (`docs/design/estimator.md` §7): the estimator's REST cost of a
/// first fetch, an idle poll and a poll that fetches, against a replayed
/// reconcile of every stand repo through local bare remotes. When the
/// location check moves (R83) or a read is added, this goes red instead of
/// the estimate silently drifting.
#[test]
fn bbc_reconcile_rest_costs_match_the_estimator() {
    let _log = log_sink::shared();
    use lanternfish_daemon::estimate::BBC_POLL_COST;
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    let f = fx_git(|d| rename_stand::via_local_remotes(d, r, "https://bbc.example.test"));
    // The stand answers the location check of `app` only, so its calls are
    // the ones counted; the other repos' attempts fail and are not.
    rename_stand::bare_with(r, "acme/app.git", "lft_cost_app");
    let store_path = f.store_path.clone();
    let app = enc(&uuid_of("repos", "app"));
    let fresh = || {
        let t = Arc::new(replay());
        *f.swap.0.lock().unwrap() = t.clone();
        t
    };
    let calls = |t: &ReplayTransport| repo_reads(t).get(&app).copied().unwrap_or(0);

    // The first fetch.
    let t = fresh();
    rename_stand::one_round(&f.hs, &store_path);
    let first_tip = rename_stand::main_tip(&f.store, &key("app"));
    assert!(first_tip.is_some(), "app fetched");
    assert_eq!(
        calls(&t),
        BBC_POLL_COST.first_fetch,
        "first fetch: {:?}",
        t.log()
            .iter()
            .map(|r| &r.path_and_query)
            .collect::<Vec<_>>()
    );

    // An idle poll: nothing changed on the remote.
    let t = fresh();
    rename_stand::make_due(&store_path, &[key("app")]);
    rename_stand::one_round(&f.hs, &store_path);
    assert_eq!(
        calls(&t),
        BBC_POLL_COST.idle_poll,
        "idle poll: {:?}",
        t.log()
            .iter()
            .map(|r| &r.path_and_query)
            .collect::<Vec<_>>()
    );

    // A poll that fetches: a new commit.
    let work = r.join("work").join("acme/app.git");
    std::fs::write(work.join("f.txt"), "lft_cost_app_2\n").unwrap();
    rename_stand::git_in(&work, &["add", "f.txt"]);
    rename_stand::git_in(
        &work,
        &[
            "-c",
            "user.email=t@example.test",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "two",
        ],
    );
    let bare = r.join("remotes").join("acme/app.git");
    rename_stand::git_in(
        &work,
        &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
    );
    let t = fresh();
    rename_stand::make_due(&store_path, &[key("app")]);
    rename_stand::one_round(&f.hs, &store_path);
    assert_ne!(
        rename_stand::main_tip(&f.store, &key("app")),
        first_tip,
        "app fetched again"
    );
    assert_eq!(
        calls(&t),
        BBC_POLL_COST.fetching_poll,
        "fetching poll: {:?}",
        t.log()
            .iter()
            .map(|r| &r.path_and_query)
            .collect::<Vec<_>>()
    );
}

/// R95: the estimator's sweep verdict says the sweep is metered (B4, R78)
/// only while it is: a perms bucket with no room sends no sweep call.
#[test]
fn bbc_sweep_metering_matches_the_estimator() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let t = Arc::new(replay());
    *f.swap.0.lock().unwrap() = t.clone();
    let mut budget = f.hs.budget().unwrap();
    let lanternfish_daemon::sync::Adapter::Bbc(b) = &f.hs.adapter else {
        unreachable!("a bbc host")
    };
    let perms =
        lanternfish_scm::host::CodeHost::cost(&b.host, &lanternfish_scm::host::Op::SyncPermsRepo).0
            [0]
        .0
        .clone();
    budget.throttle(
        &perms,
        Duration::from_secs(3600),
        UnixMillis::now().0 as f64 / 1000.0,
    );
    let stop = std::sync::atomic::AtomicBool::new(false);
    lanternfish_daemon::engine::perm_round(&mut f.store, &f.hs, true, false, &mut budget, &stop)
        .unwrap();
    let metered = perm_calls(&t).is_empty();
    assert_eq!(
        metered,
        lanternfish_daemon::estimate::SWEEP_METERED,
        "sweep calls with no budget room: {:?}",
        perm_calls(&t)
    );
}

// ---- R87: the refused workspace lookup (Stop::Credential) ----------------

/// R87 (R81 review M1): the one path where the sweep stops on a refused
/// credential. A workspace with no pin yet (none configured, no listing or
/// check has resolved it since start) is looked up by its slug with the
/// perms token; a 401 there
/// is a credential failure, not `PermsUnreadable`, so the round stops: the
/// second workspace is never asked, nothing is committed as swept, and the
/// perms token is reported refused.
#[test]
fn bbc_refused_workspace_lookup_stops_the_round() {
    let _log = log_sink::shared();
    let mut f = fx();
    let mut t = replay_with(tools_row);
    // Both tokens are refused the lookup. The workspace uuids are cached per
    // adapter, so a lookup any identity's check makes resolves them for
    // the sweep too: the sweep looks a slug up only when nothing has.
    add(&mut t, "perms", "/2.0/workspaces/acme".into(), 401);
    add(&mut t, "inv", "/2.0/workspaces/acme".into(), 401);
    let t = Arc::new(t);
    *f.swap.0.lock().unwrap() = t.clone();
    // No listing first: the slug is not resolved, so the sweep looks it up.
    round(&mut f.store, &f.hs, true, false).unwrap();
    let paths: Vec<String> = t.log().into_iter().map(|r| r.path_and_query).collect();
    let beta = enc(&uuid_of("workspaces", "beta"));
    assert!(
        !paths
            .iter()
            .any(|p| p == "/2.0/workspaces/beta" || p.contains(&beta)),
        "beta must not be asked: {paths:?}"
    );
    // The stop's reason is the sweep's own refused lookup: the perms token
    // asked for acme twice, once in its credential check and once in the
    // sweep (the inventory token's check asked once more, apart).
    let perms_acme = t
        .log()
        .into_iter()
        .filter(|r| {
            r.path_and_query == "/2.0/workspaces/acme"
                && r.headers.iter().any(|(k, v)| {
                    k.eq_ignore_ascii_case("authorization") && v.expose() == "Bearer perms-token"
                })
        })
        .count();
    assert_eq!(perms_acme, 2, "{paths:?}");
    assert!(perm_calls(&t).is_empty(), "{:?}", perm_calls(&t));
    assert_eq!(f.last_sweep(), None, "nothing swept");
    assert_eq!(
        tokens(&f.hs)["perms"].0,
        Some(false),
        "perms reported refused"
    );
}

/// R112: the inventory listing under the loop's budget.
fn list_metered(
    f: &mut Fx,
    budget: &mut lanternfish_scm::cost::Budget,
    unlisted: &mut std::collections::BTreeSet<RepoKey>,
) -> Option<Vec<RepoKey>> {
    lanternfish_daemon::engine::inventory_metered(
        &mut f.store,
        &f.hs,
        UnixMillis::now(),
        unlisted,
        budget,
        &std::sync::atomic::AtomicBool::new(false),
        &mut Default::default(),
    )
    .unwrap()
}

fn listing_bucket(f: &Fx) -> lanternfish_scm::error::BucketId {
    use lanternfish_scm::host::Op;
    f.hs.host().cost(&Op::ListRepos).0[0].0.clone()
}

fn now_s() -> f64 {
    UnixMillis::now().0 as f64 / 1000.0
}

/// R112 (audit A7): every call the inventory listing sends is metered on
/// the inventory bucket, on `Tier::Meta`: the workspace uuid lookups and
/// every page, so metered use equals what Bitbucket counts.
#[test]
fn bbc_inventory_meters_every_call_it_sends() {
    let _log = log_sink::shared();
    let mut f = fx();
    let mut budget = f.hs.budget().unwrap();
    let t = Arc::new(replay());
    *f.swap.0.lock().unwrap() = t.clone();
    let mut unlisted = Default::default();
    assert!(list_metered(&mut f, &mut budget, &mut unlisted).is_some());
    let sent = t.log().len();
    assert!(sent > 2, "a multi-page listing over two workspaces: {sent}");
    let b = listing_bucket(&f);
    assert_eq!(
        budget.usage(&b, lanternfish_scm::cost::Tier::Meta, now_s()),
        sent as f64,
        "metered calls equal the calls sent"
    );
}

/// R112 re-read N1: the gate clamps the listing's up-front charge to the
/// bucket's limit, so with a limit below the last listing's calls the
/// credit is what was charged, not the listing's size: every call sent is
/// still metered.
#[test]
fn bbc_a_listing_larger_than_the_limit_meters_every_call() {
    let _log = log_sink::shared();
    let mut f = fx();
    let mut budget = f.hs.budget().unwrap();
    let mut unlisted = Default::default();
    *f.swap.0.lock().unwrap() = Arc::new(replay());
    assert!(list_metered(&mut f, &mut budget, &mut unlisted).is_some());
    let b = listing_bucket(&f);
    // A fresh hour, and a learned limit of two calls: below the listing.
    let mut budget = f.hs.budget().unwrap();
    budget.learn_limit(&b, 2.0);
    let t = Arc::new(replay());
    *f.swap.0.lock().unwrap() = t.clone();
    let _ = list_metered(&mut f, &mut budget, &mut unlisted);
    let sent = t.log().len();
    assert!(sent >= 1, "the charged pages go out");
    let used = budget.usage(&b, lanternfish_scm::cost::Tier::Meta, now_s());
    assert!(
        used >= sent as f64,
        "sent {sent}, metered {used}: pages went out on credit never charged"
    );
}

/// R115 (a), R112 review L5: every listing call is charged before it is
/// sent, the R111 page re-read and the workspace lookup included, so the
/// listing never spends past the bucket's limit. A true-up after the send
/// recorded the re-read only once it was out: with a learned limit of two
/// calls, the second page and its re-read went out on room never charged.
#[test]
fn bbc_a_listing_never_sends_past_the_limit() {
    let _log = log_sink::shared();
    let mut f = fx();
    let mut budget = f.hs.budget().unwrap();
    let mut unlisted = Default::default();
    *f.swap.0.lock().unwrap() = Arc::new(replay());
    assert!(list_metered(&mut f, &mut budget, &mut unlisted).is_some());
    let b = listing_bucket(&f);
    for limit in [2.0, 3.0] {
        let mut budget = f.hs.budget().unwrap();
        budget.learn_limit(&b, limit);
        let t = Arc::new(replay());
        *f.swap.0.lock().unwrap() = t.clone();
        assert_eq!(
            list_metered(&mut f, &mut budget, &mut unlisted),
            None,
            "a listing larger than the limit defers"
        );
        let sent = t.log().len() as f64;
        let used = budget.usage(&b, lanternfish_scm::cost::Tier::Meta, now_s());
        assert!(
            sent <= limit && used <= limit,
            "limit {limit}: sent {sent}, metered {used}: calls went out past the limit"
        );
        assert_eq!(used, sent, "limit {limit}: every call sent is metered");
    }
}

/// R112 (audit A7): while the inventory bucket is paused after a 429, the
/// listing sends nothing and changes nothing: no repo counts as missed,
/// no state moves.
#[test]
fn bbc_a_throttled_bucket_lists_nothing() {
    let _log = log_sink::shared();
    let mut f = fx();
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    let before: Vec<_> = ["app", "lib", "tools", "site"]
        .iter()
        .map(|n| f.state(n))
        .collect();
    let mut budget = f.hs.budget().unwrap();
    let b = listing_bucket(&f);
    budget.throttle(&b, Duration::from_secs(600), now_s());
    let t = Arc::new(replay());
    *f.swap.0.lock().unwrap() = t.clone();
    let unlisted_before = unlisted.clone();
    assert_eq!(list_metered(&mut f, &mut budget, &mut unlisted), None);
    assert!(t.log().is_empty(), "nothing sent while throttled");
    assert_eq!(unlisted, unlisted_before);
    let after: Vec<_> = ["app", "lib", "tools", "site"]
        .iter()
        .map(|n| f.state(n))
        .collect();
    assert_eq!(after, before);
}

/// R112 review L3: a listing needs room for as many calls as the last
/// complete one sent before it sends page 1. Without it, it defers at
/// once and sends nothing, instead of spending pages it throws away.
#[test]
fn bbc_a_listing_without_room_for_the_last_one_sends_nothing() {
    let _log = log_sink::shared();
    use lanternfish_scm::cost::{Cost, Tier};
    let mut f = fx();
    let mut budget = f.hs.budget().unwrap();
    let t = Arc::new(replay());
    *f.swap.0.lock().unwrap() = t.clone();
    let mut unlisted = Default::default();
    assert!(list_metered(&mut f, &mut budget, &mut unlisted).is_some());
    let n = t.log().len() as f64;
    assert!(n > 2.0, "a multi-page listing: {n}");
    // Leave room for two calls: two pages, not the whole listing.
    let b = listing_bucket(&f);
    let limit = budget.limit(&b).unwrap();
    let used = budget.usage(&b, Tier::Meta, now_s());
    budget.record(Tier::Hot, &Cost::one(&b.0, limit - used - 2.0), now_s());
    let t = Arc::new(replay());
    *f.swap.0.lock().unwrap() = t.clone();
    let started = std::time::Instant::now();
    assert_eq!(list_metered(&mut f, &mut budget, &mut unlisted), None);
    assert!(t.log().is_empty(), "sent {} pages first", t.log().len());
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "waited {:?} for room an hour away",
        started.elapsed()
    );
}

/// R112 review M1: a transport that, before each request, reads what the
/// store holds of the budget's spent REST calls, as a process killed at
/// that moment would leave it.
#[derive(Debug)]
struct Probe {
    inner: Arc<ReplayTransport>,
    store_path: std::path::PathBuf,
    /// (requests sent before this one, REST calls the store holds as spent).
    seen: Mutex<Vec<(u64, f64)>>,
}

fn stored_rest_spent(path: &Path) -> f64 {
    let c = rusqlite::Connection::open(path).unwrap();
    let json: Option<String> = c
        .query_row("SELECT memo_json FROM host_budget", [], |r| r.get(0))
        .ok();
    let Some(json) = json else { return 0.0 };
    let memo: Vec<lanternfish_scm::cost::BucketMemo> = serde_json::from_str(&json).unwrap();
    memo.iter()
        .filter(|m| m.bucket.0.starts_with("rest:") || m.bucket.0.starts_with("hooks-mgmt:"))
        .flat_map(|m| m.spent.iter().map(|e| e.2))
        .sum()
}

impl Transport for Probe {
    fn origin(&self) -> &str {
        API
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        let n = self.inner.log().len() as u64;
        let stored = stored_rest_spent(&self.store_path);
        self.seen.lock().unwrap().push((n, stored));
        let t = self.inner.clone();
        Box::pin(async move { t.send(req).await })
    }
}

/// R112 review M1: through the sync loop's own round (the listing, the
/// first round's reconciles, the credential checks, the permission round)
/// with the spent figures written at every save point, a process killed
/// before any listing page, reconcile call or permission page leaves at
/// most the call before it out of the store; and the stop at the end of
/// the round leaves every call sent in it.
#[test]
fn bbc_the_loop_saves_what_it_sends() {
    let _log = log_sink::shared();
    // Write the spent figures at every save point, so a missing one shows.
    let (log, seen, _) = probed_round(0.0);
    assert!(log.len() > 5, "a whole round: {}", log.len());
    // The credential checks run as one unit, a few calls per identity
    // (`/2.0/user`, the workspaces, a one-row probe of each), saved with
    // the next charge. Every other call is a listing page, a reconcile's
    // or a charged permission page, each saved before the next is sent.
    let check =
        |p: &str| p == "/2.0/user" || p.starts_with("/2.0/user/") || p.contains("pagelen=1&");
    let mut checked = 0;
    for (r, (n, stored)) in log.iter().zip(seen.iter()) {
        if check(&r.path_and_query) {
            continue;
        }
        checked += 1;
        assert!(
            *n as f64 - stored <= 1.0,
            "killed before request {n} ({}): the store held {stored} of {n} sent",
            r.path_and_query
        );
    }
    assert!(checked > 15, "pages, reconciles and the sweep: {checked}");

    // At the production cadence, the stop at the end of the round writes
    // every call the round sent, but the uuid lookups no charge covers
    // (review L2): at most one per workspace.
    let (log, _, stored) = probed_round(lanternfish_daemon::sync::SPENT_SAVE_CALLS);
    let sent = log.len() as f64;
    assert!(
        sent > lanternfish_daemon::sync::SPENT_SAVE_CALLS,
        "past one cadence: {sent}"
    );
    assert!(
        stored >= sent - 2.0,
        "the stop left {stored} of {sent} calls in the store"
    );
}

/// One round of the sync loop over a [`Probe`], with the spent figures
/// written every `spent_save_calls` calls: what it sent, what the store
/// held before each request, and what it holds after the stop.
fn probed_round(spent_save_calls: f64) -> (Vec<Request>, Vec<(u64, f64)>, f64) {
    let f = fx();
    let cfg = check(&config_text(f._dir.path())).unwrap();
    let probe = Arc::new(Probe {
        inner: Arc::new(replay()),
        store_path: f.store_path.clone(),
        seen: Mutex::new(Vec::new()),
    });
    let mut hs = HostSync::bbc(
        &cfg,
        &cfg.hosts[0],
        probe.clone(),
        GitOptions::new(f._dir.path().join("tmp")),
    )
    .unwrap();
    hs.spent_save_calls = spent_save_calls;
    rename_stand::one_round(&hs, &f.store_path);
    let seen = probe.seen.lock().unwrap().clone();
    (probe.inner.log(), seen, stored_rest_spent(&f.store_path))
}

/// R112 (audit A9): a header-less 429 pauses the bucket for the adapter's
/// backoff, 60 s and then 120 s on the next one, through both the
/// permission round and the inventory listing (each bucket its own step).
#[test]
fn bbc_headerless_429s_back_off_through_the_round_and_the_listing() {
    let _log = log_sink::shared();
    let mut f = fx();
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    let blocked_for = |budget: &lanternfish_scm::cost::Budget| {
        let now = now_s();
        let m: Vec<_> = budget
            .memo(now)
            .into_iter()
            .filter_map(|m| m.blocked_until)
            .collect();
        assert_eq!(m.len(), 1, "one bucket paused: {m:?}");
        (m[0] - now).round() as i64
    };
    let mut t = replay();
    add(&mut t, "perms", acme_perm_sweep_page1(), 429);
    // R115: the second round starts at beta (the workspace not reached in
    // the first, design §3.2), so beta answers 429 too.
    add(&mut t, "perms", sweep_page1("beta"), 429);
    add(&mut t, "inv", acme_listing_page1(), 429);
    *f.swap.0.lock().unwrap() = Arc::new(t);
    for want in [60, 120] {
        let mut budget = f.hs.budget().unwrap();
        let _ = lanternfish_daemon::engine::perm_round(
            &mut f.store,
            &f.hs,
            true,
            false,
            &mut budget,
            &std::sync::atomic::AtomicBool::new(false),
        );
        assert!((blocked_for(&budget) - want).abs() <= 2, "round: {want}");
    }
    for want in [60, 120] {
        let mut budget = f.hs.budget().unwrap();
        assert_eq!(list_metered(&mut f, &mut budget, &mut unlisted), None);
        assert!((blocked_for(&budget) - want).abs() <= 2, "listing: {want}");
    }
}

// ---- R83 step 2: listing confirmations (location-check-cost.md §6) ----------

/// Clocks a test moves by hand, for the confirmation map.
#[derive(Debug)]
struct ConfirmFake {
    base: std::time::Instant,
    ms: Mutex<u64>,
    wall0: UnixMillis,
}

impl ConfirmFake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            base: std::time::Instant::now(),
            ms: Mutex::new(0),
            wall0: UnixMillis::now(),
        })
    }
    fn tick(&self, d: Duration) {
        *self.ms.lock().unwrap() += d.as_millis() as u64;
    }
}

impl lanternfish_daemon::confirm::ConfirmClock for ConfirmFake {
    fn wall(&self) -> UnixMillis {
        UnixMillis(self.wall0.0 + *self.ms.lock().unwrap() as i64)
    }
    fn mono(&self) -> std::time::Instant {
        self.base + Duration::from_millis(*self.ms.lock().unwrap())
    }
}

/// The git URL the reconciler would use for `name`, from the store.
fn git_url(f: &Fx, name: &str) -> String {
    let rec = f.store.repo(&key(name)).unwrap().unwrap();
    let meta = lanternfish_scm::reconcile::meta_of(&rec);
    f.hs.host()
        .git_remote(&meta, &f.hs.identity)
        .unwrap()
        .url
        .as_str()
        .to_string()
}

/// A schedule row for `name` whose last successful poll was `at`.
fn polled_at(f: &mut Fx, name: &str, at: UnixMillis) {
    let mut s = lanternfish_scm::schedule::Scheduler::new(Default::default(), 1);
    s.add_repo(&key(name), at);
    let row = s
        .plan_success(&key(name), lanternfish_scm::model::ChangeCause::Poll, 0, at)
        .unwrap();
    f.store.put_schedule(&row).unwrap();
}

fn list_now(f: &mut Fx) -> Option<Vec<RepoKey>> {
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted).unwrap()
}

/// `GET /2.0/repositories/{workspace}/{repo}`: the location check's read.
fn get_repo_calls(t: &ReplayTransport) -> usize {
    t.log()
        .into_iter()
        .filter(|r| {
            let p = &r.path_and_query;
            p.starts_with("/2.0/repositories/") && !p.contains('?') && p.matches('/').count() == 4
        })
        .count()
}

/// R83 test 14: a listing that fails on page 2 confirms nothing, not even
/// the repos page 1 showed.
#[test]
fn a_listing_that_fails_on_page_two_confirms_nothing() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let polled = UnixMillis(UnixMillis::now().0 - 60_000);
    polled_at(&mut f, "app", polled);
    let url = git_url(&f, "app");
    // A complete listing confirms (the control).
    assert!(list_now(&mut f).is_some());
    assert_eq!(
        f.hs.confirmations.confirmed_since(&key("app"), &url),
        Some(polled)
    );
    // Evicted, then a listing whose page 2 fails confirms nothing.
    f.hs.confirmations.evict(&key("app"));
    let mut t = replay();
    add(
        &mut t,
        "inv",
        acme_listing_page1().replace("page=1", "page=2"),
        500,
    );
    // R110: one workspace failing no longer fails the listing, so beta
    // fails too.
    add(&mut t, "inv", beta_listing_page1(), 500);
    *f.swap.0.lock().unwrap() = Arc::new(t);
    assert!(list_now(&mut f).is_none());
    assert_eq!(f.hs.confirmations.confirmed_since(&key("app"), &url), None);
    // R110: a partial listing (acme's page 2 fails, beta listed) confirms
    // nothing either.
    let mut t = replay();
    add(
        &mut t,
        "inv",
        acme_listing_page1().replace("page=1", "page=2"),
        500,
    );
    *f.swap.0.lock().unwrap() = Arc::new(t);
    assert!(list_now(&mut f).is_some());
    assert_eq!(f.hs.confirmations.confirmed_since(&key("app"), &url), None);
}

/// R83 test 18: only listings confirm. Once the entry ages out, a passing
/// location check leaves the repo unconfirmed.
#[test]
fn a_passing_check_does_not_refresh_the_confirmation() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let clock = ConfirmFake::new();
    f.hs.confirmations.set_clock(clock.clone());
    let polled = UnixMillis(UnixMillis::now().0 - 60_000);
    polled_at(&mut f, "app", polled);
    let url = git_url(&f, "app");
    assert!(list_now(&mut f).is_some());
    assert_eq!(
        f.hs.confirmations.confirmed_since(&key("app"), &url),
        Some(polled)
    );
    clock.tick(f.hs.confirmations.max_age() + Duration::from_secs(1));
    assert_eq!(f.hs.confirmations.confirmed_since(&key("app"), &url), None);
    let rec = f.store.repo(&key("app")).unwrap().unwrap();
    let meta = lanternfish_scm::reconcile::meta_of(&rec);
    let loc = lanternfish_daemon::sync::location(&f.hs).unwrap();
    use lanternfish_scm::reconcile::GitLocation;
    loc.confirm_location(&meta, &url).unwrap();
    assert_eq!(
        f.hs.confirmations.confirmed_since(&key("app"), &url),
        None,
        "a passing check confirms nothing"
    );
}

/// R83 test 20: the daemon's location check evicts on any non-`Ok`
/// answer, for every path that asks it.
#[test]
fn location_evicts_on_any_non_ok_check() {
    let _log = log_sink::shared();
    let mut f = fx();
    f.setup();
    let polled = UnixMillis(UnixMillis::now().0 - 60_000);
    polled_at(&mut f, "app", polled);
    let url = git_url(&f, "app");
    assert!(list_now(&mut f).is_some());
    assert_eq!(
        f.hs.confirmations.confirmed_since(&key("app"), &url),
        Some(polled)
    );
    let rec = f.store.repo(&key("app")).unwrap().unwrap();
    let meta = lanternfish_scm::reconcile::meta_of(&rec);
    let loc = lanternfish_daemon::sync::location(&f.hs).unwrap();
    use lanternfish_scm::reconcile::GitLocation;
    // The URL the check is asked about is not the repo's: refused.
    assert!(
        loc.confirm_location(&meta, "https://bbc.example.test/acme/other.git")
            .is_err()
    );
    assert_eq!(
        f.hs.confirmations.confirmed_since(&key("app"), &url),
        None,
        "evicted by the refusal"
    );
}

/// R83 test 22: `location_max_age_s` and `confirm_lag_max_s` are
/// accepted up to their ceilings (3,600 s and 14,400 s) and refused above.
#[test]
fn location_max_age_above_the_ceiling_is_refused() {
    let _log = log_sink::shared();
    let dir = tempfile::tempdir().unwrap();
    let base = config_text(dir.path());
    let with = |extra: &str| format!("{base}\n[sync]\n{extra}\n");
    check(&with(
        "location_max_age_s = 3600\nconfirm_lag_max_s = 14400",
    ))
    .unwrap();
    refused(&with("location_max_age_s = 3601"), "location_max_age_s");
    refused(&with("confirm_lag_max_s = 14401"), "confirm_lag_max_s");
}

/// R83 test 23: only an adapter listed in the match confirms by listing:
/// Bitbucket Cloud. The default arm (here plain git) never does.
#[test]
fn only_listed_adapters_confirm_by_listing() {
    let _log = log_sink::shared();
    let f = fx();
    assert!(lanternfish_daemon::sync::confirms_by_listing(&f.hs.adapter));
    let plain = lanternfish_daemon::sync::Adapter::Plain(
        lanternfish_scm::hosts::plain_git::PlainGitHost::new(
            HostId::new("p").unwrap(),
            vec![],
            GitOptions::new("/nonexistent"),
        )
        .unwrap(),
    );
    assert!(!lanternfish_daemon::sync::confirms_by_listing(&plain));
}

/// R83 test 25: in a quiet round after a successful listing, Bitbucket
/// Cloud makes no `GetRepo` call for the repos it polls.
#[test]
fn bbc_a_quiet_round_after_a_listing_reads_no_repo() {
    let _log = log_sink::shared();
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    let git_base = "https://bbc.example.test";
    let f = fx_git(|d| rename_stand::via_local_remotes(d, r, git_base));
    let first = rename_stand::bare_with(r, "acme/app.git", "lft_bbc_app");
    let store_path = f.store_path.clone();
    rename_stand::one_round(&f.hs, &store_path);
    assert_eq!(
        rename_stand::main_tip(&f.store, &key("app")).as_deref(),
        Some(first.as_str())
    );

    // A fresh transport, so its log holds the quiet round only.
    let t = Arc::new(replay());
    *f.swap.0.lock().unwrap() = t.clone();
    rename_stand::make_due(&store_path, &[key("app")]);
    rename_stand::one_round(&f.hs, &store_path);
    assert_eq!(get_repo_calls(&t), 0, "no GetRepo in a quiet round");
}

// ---- R111 (audit A8): a sweep the budget stops is disclosed ---------------

/// A8. A sweep that cannot finish inside one round's budget restarts at
/// page 1 every round and never commits (fail closed), but until R111
/// nothing said why: `bbc_sweep_over_budget` ran only after a sweep every
/// workspace answered. Now a budget stop logs the warning (R115 step (f)
/// moved the gauge to the pass bound, item 16); the
/// stopped workspace still commits nothing and the next is not asked.
/// The perms bucket here holds two calls; acme's sweep needs more.
#[test]
fn bbc_sweep_stopped_by_the_budget_is_disclosed() {
    let _log = log_sink::alone();
    use lanternfish_daemon::sync::Adapter;
    use lanternfish_scm::cost::{BucketKind, Budget, TierShares};
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    f.setup();
    let swept = f.last_sweep().expect("first sweep finished");
    let Adapter::Bbc(s) = &mut f.hs.adapter else {
        unreachable!()
    };
    assert_eq!(s.status.lock().unwrap().sweep_over_budget, None);
    s.round_wait_max = Duration::ZERO;
    let defaults = s.host.default_buckets();
    // A budget whose sync bucket allows only `calls` an hour.
    let tight = |calls: f64| {
        let mut buckets = defaults.clone();
        for b in &mut buckets {
            if b.id.0 == "rest:sync"
                && let BucketKind::Window { limit, .. } = &mut b.kind
            {
                *limit = calls;
            }
        }
        Budget::new(buckets, TierShares::default(), 0.0).unwrap()
    };
    let mut budget = tight(2.0);
    let t = Arc::new(replay_with(tools_row));
    *f.swap.0.lock().unwrap() = t.clone();
    let stop = std::sync::atomic::AtomicBool::new(false);
    lanternfish_daemon::log::hold();
    lanternfish_daemon::engine::perm_round(&mut f.store, &f.hs, true, false, &mut budget, &stop)
        .unwrap();
    let held: Vec<serde_json::Value> = lanternfish_daemon::log::take_held()
        .iter()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let acme = enc(&uuid_of("workspaces", "acme"));
    let beta = enc(&uuid_of("workspaces", "beta"));
    let calls = perm_calls(&t);
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(
        calls
            .iter()
            .all(|c| c.contains(&acme) && !c.contains(&beta))
    );
    let Adapter::Bbc(s) = &f.hs.adapter else {
        unreachable!()
    };
    // R115 step (f), §7: the stop is disclosed by `bbc_sweep_over_budget`
    // (warn), once, naming the budget and the pages read (review MEDIUM-1:
    // the line, not the gauge, is the disclosure now). Mutation: "delete
    // the warn in `sweep_stopped`".
    let stops: Vec<&serde_json::Value> = held
        .iter()
        .filter(|v| v["event"] == "bbc_sweep_over_budget" && v["stopped"] == "budget")
        .collect();
    assert_eq!(stops.len(), 1, "{held:?}");
    assert_eq!(stops[0]["level"], "warn");
    assert_eq!(stops[0]["pages"], 2);
    // Nothing was committed this round, so the round's stop is a warning.
    let deferred: Vec<&serde_json::Value> = held
        .iter()
        .filter(|v| {
            v["event"] == "perm_round_deferred"
                && v["reason"] == "budget"
                && v["part"] == "repo_sweep"
        })
        .collect();
    assert_eq!(deferred.len(), 1, "{held:?}");
    assert_eq!(deferred[0]["level"], "warn");
    // The gauge is now the pass bound over `max_staleness` (`bbc_pass`
    // item 16), which a budget stop alone does not set.
    assert_eq!(s.status.lock().unwrap().sweep_over_budget, None);
    // Fail closed as before: nothing from the stopped sweep is committed.
    assert_eq!(f.last_sweep(), Some(swept));
    // R115 (design §6 item 32): the stop is no longer a dead end. From the
    // next round acme is read per repo across rounds (mode R), so its pass
    // finishes (`bbc_pass.rs` covers that path; this stand has per-repo
    // rows for one repo only). Beta, never reached, goes first next round.
    assert!(s.is_per_repo(0), "acme switched to mode R");
    assert!(!s.is_per_repo(1));
}

// ---- R91: per-repo syncs skipped when every workspace refused the sweep --

/// The first sweep page of workspace `ws` for the perms token.
fn sweep_page1(ws: &str) -> String {
    format!(
        "/2.0/workspaces/{}/permissions/repositories?pagelen=2&sort=repository.created_on&page=1",
        enc(&uuid_of("workspaces", ws))
    )
}

/// The `as_of` of dave's current user snapshot (dave has no delegated
/// token in the fixture: the user round refreshes his token-less one).
fn dave_user_as_of(f: &Fx) -> UnixMillis {
    let scope = lanternfish_scm::model::SnapshotScope::User {
        account: lanternfish_scm::model::HostAccount {
            host: HostId::new("bbc").unwrap(),
            account: uuid_of("accounts", "dave"),
        },
    };
    f.store.current_snapshot(&scope).unwrap().unwrap().as_of
}

/// After the first sweep, `app` is queued for a per-repo sync (as a moved
/// repo is), and the next round runs on `t`. Returns the requests that
/// named `app`, whether `app` is still queued afterwards, and whether the
/// user round ran (dave's token-less snapshot was refreshed).
fn round_with_app_retargeted(t: ReplayTransport) -> (Vec<String>, bool, bool) {
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    f.setup();
    let dave_before = dave_user_as_of(&f);
    let t = Arc::new(t);
    *f.swap.0.lock().unwrap() = t.clone();
    let lanternfish_daemon::sync::Adapter::Bbc(s) = &f.hs.adapter else {
        unreachable!()
    };
    s.retarget([key("app")]);
    round(&mut f.store, &f.hs, true, true).unwrap();
    let app = enc(&uuid_of("repos", "app"));
    let named: Vec<String> = t
        .log()
        .into_iter()
        .map(|r| r.path_and_query)
        .filter(|p| p.contains(&app))
        .collect();
    let queued = s.take_retargeted().contains(&key("app"));
    let user_round = dave_user_as_of(&f) > dave_before;
    (named, queued, user_round)
}

/// R91 (R87 review): when every configured workspace answered the sweep
/// with `PermsUnreadable` (the perms token refused), the round's per-repo
/// syncs would be refused the same way: they are skipped, not sent, and
/// the skipped repos stay queued (`deferred`), so a moved repo is synced
/// once the token works again. The user round still runs.
#[test]
fn bbc_every_workspace_refused_skips_per_repo_syncs() {
    let _log = log_sink::shared();
    let mut t = replay_with(tools_row);
    for ws in ["acme", "beta"] {
        add(&mut t, "perms", sweep_page1(ws), 403);
    }
    let (named, queued, user_round) = round_with_app_retargeted(t);
    assert!(named.is_empty(), "no per-repo sync sent: {named:?}");
    assert!(queued, "the skipped repo stays queued for the next round");
    // R91 review LOW-2: the skip is not an early return; the user round
    // still runs (dave's token-less snapshot is refreshed).
    assert!(user_round, "the user round still runs");
}

/// R91 condition 1: a workspace that failed in another way (here a 500)
/// does not count as refused, so the per-repo syncs still run.
#[test]
fn bbc_one_workspace_failing_otherwise_keeps_per_repo_syncs() {
    let _log = log_sink::shared();
    let mut t = replay_with(tools_row);
    add(&mut t, "perms", sweep_page1("acme"), 403);
    add(&mut t, "perms", sweep_page1("beta"), 500);
    let (named, _, _) = round_with_app_retargeted(t);
    assert!(!named.is_empty(), "the per-repo sync is still tried");
}

// ---- R87 review LOW-1: retract the token-less snapshot at once -----------

/// `f`'s host after a restart whose config gives dave a delegated token.
fn with_dave_token(f: &Fx) -> (Arc<Swap>, HostSync) {
    let dave_uuid = uuid_of("accounts", "dave");
    let dave_secret = secret(f._dir.path(), "dave", "dave-token\n");
    restart(f, replay_with(tools_row), |s| {
        let at = s.find("[[principal]]").unwrap();
        format!(
            "{}[[host.bbc.user_token]]\naccount = \"{dave_uuid}\"\nsecret = \"file:{dave_secret}\"\n\n{}",
            &s[..at],
            &s[at..]
        )
    })
}

/// R87 review LOW-1: once a delegated token is configured for dave, his
/// token-less (complete) snapshot is no longer evidence. It is retracted
/// at the round's start, before the sweep and whether or not a user round
/// is due, so his answers are disclosed as incomplete without waiting for
/// the token's first listing to fail.
#[test]
fn bbc_token_less_snapshot_is_retracted_when_a_token_is_configured() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    f.setup();
    assert_eq!(f.hint_at("dave", clock_now()), "", "token-less: complete");
    let (_s, hs) = with_dave_token(&f);
    // A sweep-only round: no user round, so no listing of dave's yet.
    round(&mut f.store, &hs, true, false).unwrap();
    let h = f.hint_at("dave", clock_now());
    assert!(h.contains("host bbc: permission sync incomplete"), "{h:?}");
    assert_eq!(
        f.readable("dave"),
        ["lib"],
        "the sweep's grants still serve"
    );
}

/// R91 review LOW-1: the retraction also runs at the sync role's start,
/// before the loop's first inventory or round (operator guide: "from the
/// sync role's start"). Here the role is stopped before its loop, so only
/// the start-up path runs: dave's token-less snapshot is already retracted.
#[test]
fn bbc_token_less_snapshot_is_retracted_at_sync_role_start() {
    let _log = log_sink::shared();
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    f.setup();
    assert_eq!(f.hint_at("dave", clock_now()), "", "token-less: complete");
    let (_s, hs) = with_dave_token(&f);
    let stop = std::sync::atomic::AtomicBool::new(true);
    lanternfish_daemon::sync::run_host_observed(
        &hs,
        &f.store_path,
        &Default::default(),
        &stop,
        Duration::from_millis(1),
        Duration::from_secs(1),
        lanternfish_daemon::sync::RoundHooks {
            first_attempt: &|| {},
            after_inventory: &|_| panic!("no round runs: stopped before the loop"),
        },
    )
    .unwrap();
    let h = f.hint_at("dave", clock_now());
    assert!(h.contains("host bbc: permission sync incomplete"), "{h:?}");
}

// ---- R119: the sweep's size at process start ------------------------------

/// The `pagelen=1` sizing calls among `t`'s requests.
fn size_calls(t: &ReplayTransport) -> usize {
    perm_calls(t)
        .iter()
        .filter(|p| p.ends_with("/permissions/repositories?pagelen=1&page=1"))
        .count()
}

/// R119: the first permission round after start reads each workspace's
/// row count in one charged call, and the band is on the sum. Here acme's
/// `size` says 40,100 rows (20,050 pages at the stand's `page_len` of 2: never);
/// beta's page has no `size`, but the known part is already never. The
/// sweep itself gets a 429 on acme's first page, so it reads no `size` of
/// its own and stops before beta: the verdict stands on the sizing call
/// alone. (A sweep that reads a first page refreshes it: see
/// `bbc_sweep_size_from_a_stopped_sweeps_first_page`.)
#[test]
fn bbc_sweep_size_is_read_once_at_start() {
    let _log = log_sink::shared();
    use lanternfish_daemon::estimate::SweepBand;
    use lanternfish_daemon::sync::Adapter;
    let mut f = fx();
    let acme = enc(&uuid_of("workspaces", "acme"));
    let t = Arc::new(replay_with(|v| {
        for e in v["exchanges"].as_array_mut().unwrap() {
            let p = e["path"].as_str().unwrap().to_string();
            if e["sudo"] != "perms" || !p.contains(&acme) {
                continue;
            }
            if p.ends_with("/permissions/repositories?pagelen=1&page=1") {
                e["body"]["size"] = 40_100.into();
                // More rows than the page holds: a next page (review L2).
                let next = format!("{API}{}", p.replace("page=1", "page=2"));
                e["body"]["next"] = next.into();
            } else if p.contains("/permissions/repositories?pagelen=2&sort=")
                && p.ends_with("page=1")
            {
                e["status"] = 429.into();
            }
        }
    }));
    *f.swap.0.lock().unwrap() = t.clone();
    f.setup();
    // The perms token's credential check at start reads the same page
    // (S1, ungated); the sizing adds one charged call per workspace.
    assert_eq!(size_calls(&t), 2 + 2, "one sizing call per workspace");
    assert_eq!(f.last_sweep(), None, "the sweep itself failed");
    let Adapter::Bbc(s) = &f.hs.adapter else {
        unreachable!()
    };
    let z = s
        .status
        .lock()
        .unwrap()
        .sweep_sizing
        .clone()
        .expect("sized");
    assert_eq!(z.band, SweepBand::Never, "{z:?}");
    // The stand pages at 2 rows: 40,100 rows are 20,050 pages, 40,099 calls.
    assert_eq!(z.calls, 2 * 20_050 - 1);
    assert_eq!(z.interval_s, s.sweep_every.as_secs());
    // Workspaces by position, as every bbc_* event names them.
    assert_eq!(
        z.workspaces
            .iter()
            .map(|w| (w.workspace.as_str(), w.rows, w.source))
            .collect::<Vec<_>>(),
        [("0", Some(40_100), "size"), ("1", None, "unknown")]
    );
    let ops = s.status.lock().unwrap().ops("bbc");
    assert_eq!(ops.sweep_size_band, Some(SweepBand::Never));
    // Never again in this process: the next round sends no sizing call.
    let t = Arc::new(replay_with(tools_row));
    *f.swap.0.lock().unwrap() = t.clone();
    round(&mut f.store, &f.hs, true, false).unwrap();
    assert_eq!(size_calls(&t), 0);
}

/// R119: without `size` the start verdict is unknown (fail closed), and
/// every sweep that runs to the end replaces it with the calls it counted,
/// so a long-running daemon's verdict does not go stale.
#[test]
fn bbc_sweep_size_falls_back_to_the_counted_calls() {
    let _log = log_sink::shared();
    use lanternfish_daemon::estimate::SweepBand;
    use lanternfish_daemon::sync::Adapter;
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    f.setup();
    assert!(f.last_sweep().is_some());
    let Adapter::Bbc(s) = &f.hs.adapter else {
        unreachable!()
    };
    let z = s
        .status
        .lock()
        .unwrap()
        .sweep_sizing
        .clone()
        .expect("sized");
    // tools_row: acme's 6 rows are 3 pages (5 calls), beta's 1 row 1 call.
    assert_eq!((z.band, z.calls), (SweepBand::Fine, 6), "{z:?}");
    assert!(z.workspaces.iter().all(|w| w.source == "counted"), "{z:?}");
}

/// R119: a sweep the budget stops is never completed by one round, so no count refreshes
/// the band; the sweep's own first page carries `size`, and that sets it
/// at no extra call. acme's page 1 says 40,100 rows: never, although the
/// round stops after one call.
#[test]
fn bbc_sweep_size_from_a_stopped_sweeps_first_page() {
    let _log = log_sink::shared();
    use lanternfish_daemon::estimate::SweepBand;
    use lanternfish_daemon::sync::Adapter;
    use lanternfish_scm::cost::{BucketKind, Budget, TierShares};
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    f.setup();
    let acme = enc(&uuid_of("workspaces", "acme"));
    let Adapter::Bbc(s) = &mut f.hs.adapter else {
        unreachable!()
    };
    assert_eq!(
        s.status
            .lock()
            .unwrap()
            .sweep_sizing
            .as_ref()
            .map(|z| z.band),
        Some(SweepBand::Fine)
    );
    s.round_wait_max = Duration::ZERO;
    let mut buckets = s.host.default_buckets();
    for b in &mut buckets {
        if b.id.0 == "rest:sync"
            && let BucketKind::Window { limit, .. } = &mut b.kind
        {
            *limit = 1.0;
        }
    }
    let mut budget = Budget::new(buckets, TierShares::default(), 0.0).unwrap();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(|v| {
        tools_row(v);
        for e in v["exchanges"].as_array_mut().unwrap() {
            let p = e["path"].as_str().unwrap();
            if e["sudo"] == "perms"
                && p.contains(&acme)
                && p.contains("/permissions/repositories?pagelen=2&sort=")
                && p.ends_with("page=1")
            {
                e["body"]["size"] = 40_100.into();
            }
        }
    }));
    let stop = std::sync::atomic::AtomicBool::new(false);
    lanternfish_daemon::engine::perm_round(&mut f.store, &f.hs, true, false, &mut budget, &stop)
        .unwrap();
    let Adapter::Bbc(s) = &f.hs.adapter else {
        unreachable!()
    };
    let st = s.status.lock().unwrap();
    let z = st.sweep_sizing.clone().unwrap();
    assert_eq!(z.band, SweepBand::Never, "{z:?}");
    assert_eq!(z.workspaces[0].source, "sweep");
    // beta was not asked this round: it keeps the last completed sweep's
    // count.
    assert_eq!(z.workspaces[1].source, "counted");
}

/// One token: the perms identity also lists, so it answers every
/// exchange the stand gives the inventory identity.
fn one_token(v: &mut serde_json::Value) {
    tools_row(v);
    let ex = v["exchanges"].as_array_mut().unwrap();
    let perms: std::collections::BTreeSet<String> = ex
        .iter()
        .filter(|e| e["sudo"] == "perms")
        .map(|e| format!("{} {}", e["method"], e["path"]))
        .collect();
    let extra: Vec<serde_json::Value> = ex
        .iter()
        .filter(|e| {
            e["sudo"] == "inv" && !perms.contains(&format!("{} {}", e["method"], e["path"]))
        })
        .map(|e| {
            let mut e = e.clone();
            e["sudo"] = "perms".into();
            e
        })
        .collect();
    ex.extend(extra);
}

/// One token's config: no inventory identity, so the perms token lists.
fn one_token_config(s: String) -> String {
    let at = s.find("[host.bbc.inventory_identity]").unwrap();
    let end = at + s[at..].find("\n\n").unwrap();
    format!("{}{}", &s[..at], &s[end..])
}

/// The repository-listing calls in `t`'s log: pages and R111 re-reads.
fn listing_calls(t: &ReplayTransport) -> usize {
    t.log()
        .into_iter()
        .filter(|r| {
            r.path_and_query.starts_with("/2.0/repositories/%7B")
                && r.path_and_query.contains("sort=created_on")
        })
        .count()
}

/// R119 (review H2): on a bucket the inventory shares, its whole demand
/// counts against the sweep: every other tier that spent in the hour, at
/// no less than its reserve (H1), its listings included (charged on Meta
/// since R112). At the edge where the sweep's calls and margin just fit
/// one interval, the band is fine; one poll in the hour makes it
/// intermittent. Before the budget has recorded a whole hour the demand
/// is not measured: unknown.
#[test]
fn bbc_sweep_size_on_a_shared_bucket_counts_the_inventory_demand() {
    let _log = log_sink::shared();
    use lanternfish_daemon::estimate::SweepBand;
    use lanternfish_daemon::sync::Adapter;
    use lanternfish_scm::cost::{BucketKind, Budget, Cost, Tier, TierShares};
    use lanternfish_scm::host::{CodeHost, Op};
    let f = fx();
    let (sw, hs) = restart(&f, replay(), one_token_config);
    let t = Arc::new(replay_with(one_token));
    *sw.0.lock().unwrap() = t.clone();
    let mut store = f.store;
    let mut unlisted = Default::default();
    inventory(&mut store, &hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    let listed = listing_calls(&t) as f64;
    assert!(listed > 0.0);
    let Adapter::Bbc(s) = &hs.adapter else {
        unreachable!()
    };
    let bucket = CodeHost::cost(&s.host, &Op::ListRepos).0[0].0.clone();
    assert_eq!(
        bucket,
        CodeHost::cost(&s.host, &Op::SyncPermsRepo).0[0].0,
        "one bucket"
    );
    let now = UnixMillis::now().0 as f64 / 1000.0;
    // A budget of `limit` an hour on the shared bucket, recording for
    // `age` seconds, with `spent` calls of each tier in its hour.
    let budget = |limit: f64, age: f64, spent: &[(Tier, f64)]| {
        let mut buckets = s.host.default_buckets();
        for b in &mut buckets {
            if b.id == bucket
                && let BucketKind::Window { limit: l, .. } = &mut b.kind
            {
                *l = limit;
            }
        }
        let mut b = Budget::new(buckets, TierShares::default(), now - age).unwrap();
        for (tier, n) in spent {
            b.try_charge(*tier, &Cost(vec![(bucket.clone(), *n)]), now - 100.0)
                .unwrap()
                .unwrap();
        }
        b
    };
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut sized = |mut b: Budget| {
        lanternfish_daemon::engine::perm_round(&mut store, &hs, true, false, &mut b, &stop)
            .unwrap();
        s.status
            .lock()
            .unwrap()
            .sweep_sizing
            .clone()
            .expect("sized")
    };
    // Measured, the listing's calls in the hour (on Meta, as the sync loop
    // charges them): they count at no less than Meta's reserve.
    let z = sized(budget(100_000.0, 3_700.0, &[(Tier::Meta, listed)]));
    assert!(z.shared_with_inventory, "{z:?}");
    let meta = (100_000.0f64 * 0.10 + 1e-9).floor().max(listed);
    assert!((z.other_per_hour.unwrap() - meta).abs() < 1e-6, "{z:?}");
    assert_eq!(z.band, SweepBand::Fine, "{z:?}");
    assert_eq!(
        z.margin,
        64 + if s.host.hooks_share_perms_bucket() {
            6
        } else {
            0
        }
    );
    // The edge: the round's calls and margin fill one interval.
    let edge = (z.calls + z.margin) as f64 * 3600.0 / z.interval_s as f64;
    let z = sized(budget(edge + 0.5, 3_700.0, &[]));
    assert_eq!(
        (z.band, z.other_per_hour),
        (SweepBand::Fine, Some(0.0)),
        "{z:?}"
    );
    let z = sized(budget(edge - 0.5, 3_700.0, &[]));
    assert_eq!(z.band, SweepBand::Intermittent, "{z:?}");
    // One poll in the hour: Hot counts at its reserve, so fine flips.
    let z = sized(budget(edge + 0.5, 3_700.0, &[(Tier::Hot, 1.0)]));
    let hot = ((edge + 0.5) * 0.30 + 1e-9).floor();
    assert!((z.other_per_hour.unwrap() - hot).abs() < 1e-6, "{z:?}");
    assert_eq!(z.band, SweepBand::Intermittent, "{z:?}");
    // Not yet an hour of record: not measured, unknown.
    let z = sized(budget(100_000.0, 60.0, &[]));
    assert_eq!(
        (z.band, z.other_per_hour),
        (SweepBand::Unknown, None),
        "{z:?}"
    );
}

/// R119 (review M3): a sweep the budget stopped did not complete, so the
/// band it leaves is never fine, even when its sizes would be.
#[test]
fn bbc_sweep_stopped_by_the_budget_is_never_fine() {
    let _log = log_sink::shared();
    use lanternfish_daemon::estimate::SweepBand;
    use lanternfish_daemon::sync::Adapter;
    use lanternfish_scm::cost::{BucketId, Budget, Cost, Tier, TierShares};
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    f.setup();
    let Adapter::Bbc(s) = &mut f.hs.adapter else {
        unreachable!()
    };
    assert_eq!(
        s.status
            .lock()
            .unwrap()
            .sweep_sizing
            .as_ref()
            .map(|z| z.band),
        Some(SweepBand::Fine)
    );
    s.round_wait_max = Duration::ZERO;
    // The default bucket (800 an hour), with all but one call of its hour
    // spent by earlier sweeps: the sizes still fit it, the round does not.
    let now = UnixMillis::now().0 as f64 / 1000.0;
    let mut budget = Budget::new(s.host.default_buckets(), TierShares::default(), 0.0).unwrap();
    budget
        .try_charge(
            Tier::PermSweep,
            &Cost(vec![(BucketId("rest:sync".into()), 799.0)]),
            now - 100.0,
        )
        .unwrap()
        .unwrap();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    let stop = std::sync::atomic::AtomicBool::new(false);
    lanternfish_daemon::engine::perm_round(&mut f.store, &f.hs, true, false, &mut budget, &stop)
        .unwrap();
    let Adapter::Bbc(s) = &f.hs.adapter else {
        unreachable!()
    };
    let st = s.status.lock().unwrap();
    let z = st.sweep_sizing.clone().unwrap();
    assert_eq!(
        (z.band, z.budget_stopped),
        (SweepBand::Intermittent, true),
        "{z:?}"
    );
}

/// R119 (review M9, M10, M20): the start-up sizing waits out a budget
/// refusal (it records nothing and is asked again next round), and a 429
/// stops it there: the workspaces not asked stay in the verdict, unknown.
/// The first round's bucket holds the credential check's 6 calls and one
/// sizing call, so acme is asked and beta's charge is refused.
#[test]
fn bbc_sweep_sizing_holds_on_the_budget_and_halts_on_a_429() {
    let _log = log_sink::shared();
    use lanternfish_daemon::estimate::SweepBand;
    use lanternfish_daemon::sync::Adapter;
    use lanternfish_scm::cost::{BucketKind, Budget, TierShares};
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    let Adapter::Bbc(s) = &mut f.hs.adapter else {
        unreachable!()
    };
    s.round_wait_max = Duration::ZERO;
    let mut buckets = s.host.default_buckets();
    for b in &mut buckets {
        if b.id.0 == "rest:sync"
            && let BucketKind::Window { limit, .. } = &mut b.kind
        {
            *limit = 7.0;
        }
    }
    let mut tight = Budget::new(buckets, TierShares::default(), 0.0).unwrap();
    let t = Arc::new(replay_with(tools_row));
    *f.swap.0.lock().unwrap() = t.clone();
    let stop = std::sync::atomic::AtomicBool::new(false);
    lanternfish_daemon::engine::perm_round(&mut f.store, &f.hs, true, false, &mut tight, &stop)
        .unwrap();
    let acme = size_path_of("acme");
    let beta = size_path_of("beta");
    let reads = |t: &ReplayTransport, p: &str| {
        t.log()
            .into_iter()
            .filter(|r| r.path_and_query == p)
            .count()
    };
    // The credential check read both; the sizing asked acme alone.
    assert_eq!((reads(&t, &acme), reads(&t, &beta)), (2, 1));
    let Adapter::Bbc(s) = &f.hs.adapter else {
        unreachable!()
    };
    assert_eq!(
        s.status.lock().unwrap().sweep_sizing,
        None,
        "held, not recorded"
    );
    // Next round: acme's page is a 429, so beta is not asked.
    let t = Arc::new(replay_with(|v| {
        tools_row(v);
        for e in v["exchanges"].as_array_mut().unwrap() {
            if e["sudo"] == "perms" && e["path"] == acme.as_str() {
                e["status"] = 429.into();
            }
        }
    }));
    *f.swap.0.lock().unwrap() = t.clone();
    let mut roomy = f.hs.budget().unwrap();
    lanternfish_daemon::engine::perm_round(&mut f.store, &f.hs, true, false, &mut roomy, &stop)
        .unwrap();
    assert_eq!((reads(&t, &acme), reads(&t, &beta)), (1, 0));
    let z = s
        .status
        .lock()
        .unwrap()
        .sweep_sizing
        .clone()
        .expect("sized");
    assert_eq!(
        z.workspaces
            .iter()
            .map(|w| (w.workspace.as_str(), w.rows, w.source))
            .collect::<Vec<_>>(),
        [("0", None, "unknown"), ("1", None, "unknown")]
    );
    assert_eq!(z.band, SweepBand::Unknown);
}

/// R149 (R74 Track A F6): a perms bucket too small for any call
/// (`perms_rest_per_hour = 1` meters 0.8 calls an hour) refuses the
/// start-up sizing call and the sweep's first page alike, every round, so
/// no size is ever read. Every workspace's listing reads at least its first
/// page, so the sweep needs at least one call a workspace, more than the
/// bucket can ever give: the band is never, and the series shows it, though
/// no size was read (on main it stayed absent while the pass went over its
/// bound). A refusal the bucket can clear still records nothing
/// (`bbc_sweep_sizing_holds_on_the_budget_and_halts_on_a_429`).
#[test]
fn bbc_a_bucket_below_one_call_reads_never() {
    let _log = log_sink::shared();
    use lanternfish_daemon::estimate::SweepBand;
    use lanternfish_daemon::sync::Adapter;
    use lanternfish_scm::cost::{BucketKind, Budget, TierShares};
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    let Adapter::Bbc(s) = &mut f.hs.adapter else {
        unreachable!()
    };
    s.round_wait_max = Duration::ZERO;
    let mut buckets = s.host.default_buckets();
    for b in &mut buckets {
        if b.id.0 == "rest:sync"
            && let BucketKind::Window { limit, .. } = &mut b.kind
        {
            *limit = 0.8;
        }
    }
    let mut tiny = Budget::new(buckets, TierShares::default(), 0.0).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    for _ in 0..2 {
        *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
        lanternfish_daemon::engine::perm_round(&mut f.store, &f.hs, true, false, &mut tiny, &stop)
            .unwrap();
    }
    let Adapter::Bbc(s) = &f.hs.adapter else {
        unreachable!()
    };
    let z = s
        .status
        .lock()
        .unwrap()
        .sweep_sizing
        .clone()
        .expect("a band, though no size was read");
    assert_eq!(z.band, SweepBand::Never, "{z:?}");
    assert!(
        z.text().starts_with("never: at least 2 calls"),
        "{}",
        z.text()
    );
    let ops = s.status.lock().unwrap().ops("bbc");
    assert_eq!(ops.sweep_size_band, Some(SweepBand::Never));
}

/// The `pagelen=1` page of `ws`'s effective-permission listing.
fn size_path_of(ws: &str) -> String {
    format!(
        "/2.0/workspaces/{}/permissions/repositories?pagelen=1&page=1",
        enc(&uuid_of("workspaces", ws))
    )
}

/// R119: on a shared bucket before any listing has completed, the
/// inventory's share is unknown, so the band is unknown (fail closed).
/// Here beta's listing fails, so the listing never completes.
#[test]
fn bbc_sweep_size_on_a_shared_bucket_without_a_listing_is_unknown() {
    let _log = log_sink::shared();
    use lanternfish_daemon::estimate::SweepBand;
    use lanternfish_daemon::sync::Adapter;
    let f = fx();
    let (sw, hs) = restart(&f, replay(), one_token_config);
    let beta = enc(&uuid_of("workspaces", "beta"));
    let acme = enc(&uuid_of("workspaces", "acme"));
    *sw.0.lock().unwrap() = Arc::new(replay_with(|v| {
        one_token(v);
        for e in v["exchanges"].as_array_mut().unwrap() {
            let p = e["path"].as_str().unwrap();
            // R110: one workspace failing no longer fails the listing, so
            // both fail.
            if p.starts_with(&format!("/2.0/repositories/{beta}?"))
                || p.starts_with(&format!("/2.0/repositories/{acme}?"))
            {
                e["status"] = 500.into();
            }
        }
    }));
    let mut store = f.store;
    let mut unlisted = Default::default();
    assert!(
        inventory(&mut store, &hs, UnixMillis::now(), &mut unlisted)
            .unwrap()
            .is_none(),
        "the listing failed"
    );
    round(&mut store, &hs, true, false).unwrap();
    let Adapter::Bbc(s) = &hs.adapter else {
        unreachable!()
    };
    let z = s
        .status
        .lock()
        .unwrap()
        .sweep_sizing
        .clone()
        .expect("sized");
    assert!(z.shared_with_inventory, "{z:?}");
    assert_eq!(z.other_per_hour, None);
    assert_eq!(z.band, SweepBand::Unknown, "{z:?}");
}

/// R119 (review L3, round 2 L2): a workspace whose pin was refused is not
/// sized: it is unknown, and no `bbc_sweep_sizing` or
/// `bbc_sweep_sizing_failed` line names it (asking it would fail with an
/// error that carries its slug). The log is this process's stderr, moved
/// to a file while the test has the log alone (`log_sink`: under
/// `cargo test` the binary's other tests are threads of this process).
#[test]
fn bbc_sweep_sizing_skips_a_refused_pin() {
    let _log = log_sink::alone();
    use lanternfish_daemon::estimate::SweepBand;
    use lanternfish_daemon::sync::Adapter;
    use std::os::fd::AsRawFd;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stderr.log");
    let file = std::fs::File::create(&log).unwrap();
    // The process's stderr is put back when the test ends, pass or fail
    // (before the log lock is released), so that later tests' lines are
    // not written into a removed file.
    struct Restore(libc::c_int);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: puts back the descriptor saved below, then closes it.
            #[allow(unsafe_code)]
            unsafe {
                libc::dup2(self.0, 2);
                libc::close(self.0);
            }
        }
    }
    // SAFETY: dup of 2, kept by the guard.
    #[allow(unsafe_code)]
    let saved = unsafe { libc::dup(2) };
    assert!(saved >= 0);
    let _restore = Restore(saved);
    // SAFETY: dup2 of a descriptor this test owns onto 2.
    #[allow(unsafe_code)]
    let r = unsafe { libc::dup2(file.as_raw_fd(), 2) };
    assert!(r >= 0);
    let mut f = fx();
    *f.swap.0.lock().unwrap() = Arc::new(replay_with(tools_row));
    let mut unlisted = Default::default();
    inventory(&mut f.store, &f.hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .unwrap();
    let Adapter::Bbc(s) = &f.hs.adapter else {
        unreachable!()
    };
    s.host.refuse_workspace("beta");
    round(&mut f.store, &f.hs, true, false).unwrap();
    let z = s
        .status
        .lock()
        .unwrap()
        .sweep_sizing
        .clone()
        .expect("sized");
    assert_eq!(
        (z.workspaces[1].rows, z.workspaces[1].source),
        (None, "unknown")
    );
    assert_ne!(z.band, SweepBand::Fine);
    let text = std::fs::read_to_string(&log).unwrap();
    let sizing: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("\"event\":\"bbc_sweep_sizing"))
        .collect();
    assert!(!sizing.is_empty(), "{text}");
    for l in &sizing {
        assert!(!l.contains("beta"), "the refused workspace is named: {l}");
    }
    // R149 LOW-3: the event carries `calls_at_least` beside `calls`, so a
    // "never: at least N" line is not read as zero calls.
    let at_least: Vec<(u64, u64)> = sizing
        .iter()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            (
                v["calls"].as_u64().expect("calls"),
                v["calls_at_least"]
                    .as_u64()
                    .expect("calls_at_least in the event"),
            )
        })
        .collect();
    assert!(at_least.iter().all(|(c, a)| a >= c), "{at_least:?}");
    assert!(at_least.iter().any(|(c, a)| a > c), "{at_least:?}");
}

// ---- R151: a store that cannot report freshness at start ----------------

/// R151 item 2: a store whose freshness read fails at start (a `host` row
/// this build cannot decode) ends the sync role before any round, fail
/// closed and loudly: the error names the read, so the process's exit
/// line says why. No round runs, so no host call is made.
#[test]
fn r151_an_unreadable_freshness_at_start_ends_the_sync_role() {
    let _log = log_sink::shared();
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let f = fx();
    let c = rusqlite::Connection::open(&f.store_path).unwrap();
    c.execute(
        "INSERT INTO host (host_id, kind, base_url, caps_json) \
         VALUES ('NOT A HOST', 'bbc', 'https://x.example.test', '{}')",
        [],
    )
    .unwrap();
    let rounds = AtomicUsize::new(0);
    let after = |_: &mut Store| {
        rounds.fetch_add(1, Ordering::SeqCst);
        Ok(())
    };
    let r = lanternfish_daemon::sync::run_host(
        &f.hs,
        &f.store_path,
        &Default::default(),
        &AtomicBool::new(false),
        Duration::from_millis(20),
        Duration::from_secs(3600),
        &after,
    );
    let e = format!("{:#}", r.expect_err("the role ends"));
    assert!(
        e.contains("reading permission freshness at start") && e.contains("NOT A HOST"),
        "{e}"
    );
    assert_eq!(rounds.load(Ordering::SeqCst), 0, "no round ran");
}

/// R154 (R142 audit LOW-1, threat model P32): two `kind = "bbc"` hosts
/// sharing a workspace are refused, by slug (any case, a trailing slash on
/// `base_url` changes nothing) or by a pinned uuid. The origin is not part
/// of the key (review LOW-3): the default port written out, or another
/// origin, is refused too. Two hosts on different workspaces are fine.
#[test]
fn r154_two_bbc_hosts_on_one_workspace_are_refused() {
    let _log = log_sink::shared();
    let dir = tempfile::tempdir().unwrap();
    let good = config_text(dir.path());
    let start = good.find("[[host]]").unwrap();
    let end = good.find("[[host.bbc.user_token]]").unwrap();
    let block = good[start..end].replacen("id = \"bbc\"", "id = \"bbc2\"", 1);
    let with = |b: String| {
        let at = good.find("[[principal]]").unwrap();
        let mut s = good.clone();
        s.insert_str(at, &b);
        s
    };
    let needle = "are both kind = \"bbc\"";
    refused(
        &with(block.replacen("[\"acme\", \"beta\"]", "[\"gamma\", \"BETA\"]", 1)),
        needle,
    );
    refused(
        &with(
            block
                .replacen("[\"acme\", \"beta\"]", "[\"gamma\"]", 1)
                .replacen(&format!("base_url = \"{API}\""), &format!("base_url = \"{API}/\""), 1)
                .replacen(
                    "page_len = 2\n",
                    "page_len = 2\nworkspace_uuids = { gamma = \"{c0000000-0000-4000-8000-00000000000c}\" }\n",
                    1,
                ),
        )
        .replacen(
            "page_len = 2\n",
            "page_len = 2\nworkspace_uuids = { acme = \"{C0000000-0000-4000-8000-00000000000C}\" }\n",
            1,
        ),
        needle,
    );
    let https = API.strip_prefix("https://").unwrap();
    for base in [
        format!("https://{https}:443"),
        "https://api.other.example.test".to_string(),
    ] {
        refused(
            &with(
                block
                    .replacen("[\"acme\", \"beta\"]", "[\"beta\"]", 1)
                    .replacen(
                        &format!("base_url = \"{API}\""),
                        &format!("base_url = \"{base}\""),
                        1,
                    ),
            ),
            needle,
        );
    }
    check(&with(block.replacen(
        "[\"acme\", \"beta\"]",
        "[\"gamma\"]",
        1,
    )))
    .unwrap();
}
