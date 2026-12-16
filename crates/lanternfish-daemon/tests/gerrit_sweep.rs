//! A Gerrit host's permission rounds through the engine (`perm_round`)
//! over a scripted REST transport built from the fixture stand
//! (`lanternfish-scm/tests/fixtures/gerrit/stand.json`; no network, no
//! git: only branches are indexed, so no reachability is asked).
//!
//! R52 (docs/status/hidden-activity-freeze.md): one project pushed past
//! `max_probe_refs` behind an opaque ACL chain is held, not failed. The
//! host's sweep still finishes (no host-wide `perm_stale`), the project
//! keeps its last good structure and its readers, and its new branches
//! wait unclassed.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lanternfish_daemon::config::Config;
use lanternfish_daemon::engine::inventory;
use lanternfish_daemon::identity::{self, NoResolver};
use lanternfish_daemon::sync::{Adapter, HostSync};
use lanternfish_daemon::visibility::{SyncedConfig, evaluate};
use lanternfish_scm::gitx::GitOptions;
use lanternfish_scm::host::BoxFut;
use lanternfish_scm::hosts::gerrit::{GerritConfig, GerritHost, GerritIdentity, StaticRefs};
use lanternfish_scm::http::{Request, Response, Transport, TransportError};
use lanternfish_scm::model::{
    AclUnit, ChangeCause, HostId, HostRepoId, Oid, PrincipalId, RefTip, RepoKey, UnixMillis,
};
use lanternfish_scm::store::{RefBatch, Store, TipUpdate};

mod enrolled_link;

const ORIGIN: &str = "https://gerrit.example.test";
const HOST: &str = "gerrit";

fn stand() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../lanternfish-scm/tests/fixtures/gerrit/stand.json"
    ))
    .unwrap()
}

fn body(v: &serde_json::Value) -> Vec<u8> {
    format!(")]}}'\n{v}").into_bytes()
}

fn strip(raw: &str) -> &str {
    raw.strip_prefix(")]}'").unwrap_or(raw).trim_start()
}

/// The stand's answers by path; project listings are served from the
/// stand's projects per state for any page size.
#[derive(Debug, Default)]
struct Fake {
    map: Mutex<BTreeMap<String, Response>>,
    /// Status every `/access` read answers with, when set.
    access_status: Mutex<Option<u16>>,
    /// Status one path answers with.
    fail_path: Mutex<Option<(String, u16)>>,
    listing: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
}

impl Fake {
    fn from_stand(v: &serde_json::Value) -> Self {
        let mut f = Fake::default();
        let mut map = BTreeMap::new();
        for e in v["exchanges"].as_array().unwrap() {
            if e["runas"].as_i64().is_some() {
                continue;
            }
            let path = e["path"].as_str().unwrap();
            let raw = e["raw"].as_str().unwrap();
            if let Some(q) = path.strip_prefix("/a/projects/?") {
                let state = q
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("state="))
                    .unwrap()
                    .to_string();
                let page: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_str(strip(raw)).unwrap();
                for (name, mut info) in page {
                    info.as_object_mut().unwrap().remove("_more_projects");
                    f.listing
                        .entry(state.clone())
                        .or_default()
                        .insert(name, info);
                }
                continue;
            }
            map.insert(
                path.to_string(),
                Response {
                    status: e["status"].as_u64().unwrap() as u16,
                    headers: vec![],
                    body: raw.as_bytes().to_vec(),
                },
            );
        }
        f.map = Mutex::new(map);
        f
    }

    fn set(&self, path: &str, v: serde_json::Value) {
        self.map.lock().unwrap().insert(
            path.to_string(),
            Response {
                status: 200,
                headers: vec![],
                body: body(&v),
            },
        );
    }

    fn edit_access(&self, project: &str, update: impl FnOnce(&mut serde_json::Value)) {
        let path = format!("/a/projects/{project}/access");
        let old = self.map.lock().unwrap()[&path].body.clone();
        let mut acl = serde_json::from_str(strip(std::str::from_utf8(&old).unwrap())).unwrap();
        update(&mut acl);
        self.set(&path, acl);
    }

    fn list(&self, q: &str) -> Response {
        let p: BTreeMap<&str, &str> = q.split('&').filter_map(|kv| kv.split_once('=')).collect();
        let n: usize = p["n"].parse().unwrap();
        let s: usize = p.get("S").map_or(0, |x| x.parse().unwrap());
        let all: Vec<(&String, &serde_json::Value)> = self
            .listing
            .get(p["state"])
            .map(|m| m.iter().collect())
            .unwrap_or_default();
        let mut out = serde_json::Map::new();
        let page: Vec<_> = all.iter().skip(s).take(n).collect();
        for (i, (name, info)) in page.iter().enumerate() {
            let mut info = (*info).clone();
            if i + 1 == page.len() && s + n < all.len() {
                info["_more_projects"] = serde_json::Value::Bool(true);
            }
            out.insert((*name).clone(), info);
        }
        Response {
            status: 200,
            headers: vec![],
            body: body(&serde_json::Value::Object(out)),
        }
    }
}

impl Transport for Fake {
    fn origin(&self) -> &str {
        ORIGIN
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        let path = req.path_and_query.clone();
        let one = self
            .fail_path
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(p, _)| *p == path)
            .map(|(_, st)| *st);
        let all = (*self.access_status.lock().unwrap()).filter(|_| path.ends_with("/access"));
        if let Some(st) = one.or(all) {
            return Box::pin(std::future::ready(Ok(Response {
                status: st,
                headers: vec![],
                body: b"scripted failure".to_vec(),
            })));
        }
        let r = match path.strip_prefix("/a/projects/?") {
            Some(q) => self.list(q),
            None => self
                .map
                .lock()
                .unwrap()
                .get(&path)
                .cloned()
                .unwrap_or(Response {
                    status: 599,
                    headers: vec![],
                    body: b"no recorded exchange".to_vec(),
                }),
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

fn config_text(dir: &Path, alice: i64, bob: i64) -> String {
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
id = "{HOST}"
kind = "gerrit"
base_url = "{ORIGIN}"
sync_identity = {{ cred_kind = "basic", secret = "file:{tok}", username = "admin" }}

[[principal]]
id = "alice"
links = {{ {HOST} = {{ id = "{alice}" }} }}

[[principal]]
id = "bob"
links = {{ {HOST} = {{ id = "{bob}" }} }}
"#,
        data = dir.join("data").display(),
        tokens = secret(dir, "tokens.json", "{\"tokens\":[]}"),
        tok = secret(dir, "gerrit.token", "sync-secret\n"),
    )
}

struct Fx {
    _dir: tempfile::TempDir,
    t: Arc<Fake>,
    hs: HostSync,
    store: Store,
    v: serde_json::Value,
}

fn key(p: &str) -> RepoKey {
    RepoKey::new(HostId::new(HOST).unwrap(), HostRepoId::new(p).unwrap())
}

fn tip(name: &str, oid: &str) -> RefTip {
    RefTip::new(name, Oid::new(oid.to_string()).unwrap(), None).unwrap()
}

fn seed(store: &mut Store, k: &RepoKey, tips: Vec<RefTip>) {
    store
        .commit_ref_changes(
            k,
            &RefBatch {
                cause: ChangeCause::Bootstrap,
                observed_at: UnixMillis::now(),
                mirror: PathBuf::from("/nonexistent/mirror.git"),
                updates: tips
                    .into_iter()
                    .map(|t| TipUpdate {
                        name: t.name.clone(),
                        expected_old: None,
                        new: Some(t),
                        reason: None,
                    })
                    .collect(),
            },
        )
        .unwrap();
}

/// monorepo behind an opaque chain (a `${username}` section): every
/// branch is its own class.
fn opaque_monorepo(t: &Fake) {
    t.set(
        "/a/projects/monorepo/access",
        serde_json::json!({
            "revision": "e1".repeat(20),
            "inherits_from": {"id": "All-Projects", "name": "All-Projects"},
            "local": {
                "refs/heads/release/*": {"permissions": {"read": {"rules": {
                    "con0000000000000000000000000000000000004": {"action": "BLOCK"}}}}},
                "refs/heads/secret": {"permissions": {"read": {"rules": {
                    "con0000000000000000000000000000000000004": {"action": "DENY"}}}}},
                "refs/heads/sandbox/${username}/*": {"permissions": {"read": {"rules": {
                    "global:Registered-Users": {"action": "ALLOW"}}}}}
            }
        }),
    );
}

fn fx() -> Fx {
    fixture_with_refs(None)
}

fn fixture_with_refs(fixture_refs: Option<(Arc<StaticRefs>, usize)>) -> Fx {
    let v = stand();
    let dir = tempfile::tempdir().unwrap();
    let alice = v["accounts"]["alice"].as_i64().unwrap();
    let bob = v["accounts"]["bob"].as_i64().unwrap();
    let cfg = Config::parse(&config_text(dir.path(), alice, bob)).unwrap();
    cfg.validate().unwrap();
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let t = Arc::new(Fake::from_stand(&v));
    opaque_monorepo(&t);
    let mut hs = HostSync::rest(
        &cfg,
        &cfg.hosts[0],
        t.clone(),
        GitOptions::new(dir.path().join("tmp")),
    )
    .unwrap();
    if let Some((refs, max_probe_refs)) = &fixture_refs {
        use lanternfish_scm::cred::{IdentityRole, SecretRef};
        let Adapter::Gerrit { host, .. } = &mut hs.adapter else {
            unreachable!()
        };
        *host = Arc::new(
            GerritHost::new(
                HostId::new(HOST).unwrap(),
                t.clone(),
                BTreeMap::from([(
                    hs.identity.id.clone(),
                    GerritIdentity {
                        username: "admin".into(),
                        role: IdentityRole::Sync,
                        secret: SecretRef::File(dir.path().join("gerrit.token")),
                    },
                )]),
                GerritConfig {
                    max_probe_refs: *max_probe_refs,
                    ..Default::default()
                },
                refs.clone(),
            )
            .unwrap(),
        );
    }
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    let mut unlisted = BTreeSet::new();
    inventory(&mut store, &hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .expect("listing");
    // Branches only (tags would ask a mirror for reachability).
    for (p, list) in v["refs"].as_object().unwrap() {
        let tips: Vec<RefTip> = list
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["name"].as_str().unwrap().starts_with("refs/heads/"))
            .map(|r| tip(r["name"].as_str().unwrap(), r["oid"].as_str().unwrap()))
            .collect();
        if store.repo(&key(p)).unwrap().is_some() && !tips.is_empty() {
            if let Some((refs, _)) = &fixture_refs {
                refs.set(key(p), tips.clone());
            }
            seed(&mut store, &key(p), tips);
        }
    }
    Fx {
        _dir: dir,
        t,
        hs,
        store,
        v,
    }
}

impl Fx {
    fn round(&mut self, repo_due: bool, user_due: bool) {
        let mut budget = self.hs.budget().unwrap();
        lanternfish_daemon::engine::perm_round(
            &mut self.store,
            &self.hs,
            repo_due,
            user_due,
            &mut budget,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
    }

    fn host(&self) -> &GerritHost {
        match &self.hs.adapter {
            Adapter::Gerrit { host, .. } => host.as_ref(),
            _ => unreachable!(),
        }
    }

    fn last_sweep(&self) -> Option<UnixMillis> {
        self.store
            .perm_facts(&PrincipalId("alice".into()))
            .unwrap()
            .hosts[&HostId::new(HOST).unwrap()]
            .last_repo_sweep
    }

    /// alice's classes of `p`, from the store.
    fn classes(&self, p: &str) -> BTreeSet<String> {
        self.store
            .perm_facts(&PrincipalId("alice".into()))
            .unwrap()
            .grants
            .iter()
            .filter_map(|g| match &g.unit {
                AclUnit::RepoRefClass { repo, class } if repo == &key(p) => Some(class.clone()),
                _ => None,
            })
            .collect()
    }

    /// Push `n` hidden branches (more than `max_probe_refs`) to monorepo.
    fn attack(&mut self, n: usize) {
        let tips = (0..n)
            .map(|i| {
                tip(
                    &format!("refs/heads/sandbox/mallory/b{i:04}"),
                    &format!("{:040x}", 0xbad000 + i),
                )
            })
            .collect();
        seed(&mut self.store, &key("monorepo"), tips);
    }
}

/// R52 part 2: a project held at `max_probe_refs` does not keep its
/// host's sweep from finishing (no host-wide `perm_stale`); it is recorded
/// in `repo_structure_hold`; its last good structure and its reader's
/// class stay; the hidden branches get no class.
#[test]
fn a_held_project_does_not_block_its_hosts_sweep() {
    let mut f = fx();
    let alice = f.v["accounts"]["alice"].as_i64().unwrap();
    assert!(alice > 0);
    f.round(true, true);
    let first = f.last_sweep().expect("the first sweep finished");
    let mono = HostRepoId::new("monorepo").unwrap();
    let main = f.host().structure(&mono).unwrap().assign["refs/heads/main"].clone();
    assert!(
        f.classes("monorepo").contains(&main),
        "{:?}",
        f.classes("monorepo")
    );

    f.attack(250);
    std::thread::sleep(std::time::Duration::from_millis(5));
    f.round(true, false);
    let second = f.last_sweep().unwrap();
    assert!(second > first, "a held project blocked the sweep");
    assert!(f.host().is_held(&mono));
    assert!(
        f.store
            .structure_held_since(&key("monorepo"))
            .unwrap()
            .is_some(),
        "no repo_structure_hold row"
    );
    // The last good structure stays; the hidden branches are unclassed.
    let s = f.host().structure(&mono).unwrap();
    assert_eq!(s.assign["refs/heads/main"], main);
    assert!(
        f.store
            .ref_class(&key("monorepo"), "refs/heads/sandbox/mallory/b0000")
            .unwrap()
            .is_none()
    );
    // The reader keeps main on the next user round (fresh probes).
    f.round(false, true);
    assert!(
        f.classes("monorepo").contains(&main),
        "{:?}",
        f.classes("monorepo")
    );
    let _ = &f.t;
}

/// R124 B1: an enrolled link (`principal add`, a store row, not in the
/// config) is probed by the real user round (Gerrit's per-account probes)
/// and gets a user snapshot. A revoked enrolled link is not probed.
#[test]
fn r124_enrolled_links_get_user_rounds() {
    let mut f = fx();
    let a = |n: &str| f.v["accounts"][n].as_i64().unwrap();
    let (alice, bob, carol, dave) = (a("alice"), a("bob"), a("carol"), a("dave"));
    let cfg = Config::parse(&config_text(f._dir.path(), alice, bob)).unwrap();
    cfg.validate().unwrap();
    f.round(true, false);
    let (carol, dave) = (carol.to_string(), dave.to_string());
    enrolled_link::enroll(&mut f.store, &cfg, "carol", HOST, &carol);
    enrolled_link::enroll(&mut f.store, &cfg, "dave", HOST, &dave);
    enrolled_link::revoke(&mut f.store, &cfg, "dave");
    f.round(false, true);
    let s = enrolled_link::user_snap(&f.store, HOST, &carol).expect("carol was not probed");
    assert!(s.complete, "{:?}", s.lossy);
    assert!(
        enrolled_link::user_snap(&f.store, HOST, &dave).is_none(),
        "a revoked enrolled link was probed"
    );
    assert!(enrolled_link::probed(&f.store, "carol", HOST));
}

fn readable_main(store: &Store, who: &str) -> BTreeSet<RepoKey> {
    let facts = store.perm_facts(&PrincipalId(who.into())).unwrap();
    let view = evaluate(
        &facts,
        UnixMillis::now(),
        &SyncedConfig {
            max_staleness: std::time::Duration::from_secs(86_400),
            host_max_staleness: Default::default(),
            public_visible_to_all: false,
            cache_ttl: std::time::Duration::from_secs(30),
            mirrors_root: PathBuf::from("/nonexistent/mirrors"),
        },
    );
    facts
        .repos
        .keys()
        .filter(|repo| {
            lanternfish_daemon::visibility::visible(&facts, &view, repo, "refs/heads/main")
        })
        .cloned()
        .collect()
}

#[test]
fn serve_startup_retires_each_invalid_saved_layout_before_sync() {
    for change in [
        "UPDATE acl_structure SET version=1 WHERE repo_key=?1",
        "UPDATE acl_structure SET structure_json='{' WHERE repo_key=?1",
        "UPDATE ref_class SET class_id='wrong' WHERE repo_key=?1",
        "UPDATE acl_mode SET mode='repo' WHERE repo_key=?1",
        "DELETE FROM acl_structure WHERE repo_key=?1",
    ] {
        let mut f = fx();
        f.round(true, true);
        let project = key("monorepo");
        let reader = Store::open_read_only(f.store.path()).unwrap();
        let mut expected = readable_main(&reader, "alice");
        assert!(expected.remove(&project));
        assert!(!expected.is_empty());
        let conn = rusqlite::Connection::open(f.store.path()).unwrap();
        assert!(conn.execute(change, [project.encode()]).unwrap() > 0);
        f.store.validate_gerrit_layouts_for_serve().unwrap();
        assert_eq!(readable_main(&reader, "alice"), expected, "{change}");
        let epoch = reader.acl_epoch().unwrap();
        f.store.validate_gerrit_layouts_for_serve().unwrap();
        assert_eq!(reader.acl_epoch().unwrap(), epoch);
    }
}

/// Keep member revisions, assignments, and mode valid while changing
/// other permission-bearing data; only the affected project should close.
#[test]
fn serve_startup_retires_parseable_probe_changes() {
    check_saved_grant_field("probes");
}

#[test]
fn serve_startup_retires_parseable_tag_changes() {
    check_saved_grant_field("tags");
}

fn check_saved_grant_field(field: &str) {
    let project = key("monorepo");
    let refs = Arc::new(StaticRefs::default());
    let mut f = fixture_with_refs(Some((refs.clone(), 16)));
    let mut tips = f.store.ref_tips(&project).unwrap();
    let main = tips["refs/heads/main"].clone();
    let tag = tip("refs/tags/v0.9", main.oid.as_str());
    seed(&mut f.store, &project, vec![tag.clone()]);
    tips.insert(tag.name.clone(), tag);
    refs.set(project.clone(), tips.into_values().collect());
    f.round(true, true);
    let reader = Store::open_read_only(f.store.path()).unwrap();
    let mut expected = readable_main(&reader, "alice");
    assert!(expected.remove(&project));
    assert!(!expected.is_empty());
    let epoch = reader.acl_epoch().unwrap();
    f.store.validate_gerrit_layouts_for_serve().unwrap();
    assert_eq!(reader.acl_epoch().unwrap(), epoch, "intact layout");
    let conn = rusqlite::Connection::open(f.store.path()).unwrap();
    let raw: String = conn
        .query_row(
            "SELECT structure_json FROM acl_structure WHERE repo_key=?1",
            [project.encode()],
            |row| row.get(0),
        )
        .unwrap();
    let record: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let layout = record.get("layout").unwrap_or(&record);
    let (class, entry) = layout[field].as_object().unwrap().iter().next().unwrap();
    let (before, after) = if field == "probes" {
        (
            format!("{}:{entry}", serde_json::json!(class)),
            format!("{}:\"refs/heads/unassigned\"", serde_json::json!(class)),
        )
    } else {
        assert!(!entry["any_of"].as_array().unwrap().is_empty());
        (
            format!("\"any_of\":{}", entry["any_of"]),
            "\"any_of\":[]".to_owned(),
        )
    };
    assert_eq!(raw.matches(&before).count(), 1);
    // Keep every byte outside this single mutation intact.
    let changed = raw.replacen(&before, &after, 1);
    serde_json::from_str::<serde_json::Value>(&changed).unwrap();
    conn.execute(
        "UPDATE acl_structure SET structure_json=?2 WHERE repo_key=?1",
        rusqlite::params![project.encode(), changed],
    )
    .unwrap();
    f.store.validate_gerrit_layouts_for_serve().unwrap();
    assert_eq!(readable_main(&reader, "alice"), expected, "{field}");
    assert!(reader.acl_epoch().unwrap() > epoch);
    assert!(reader.ref_classes(&project).unwrap().is_empty());
}

#[test]
fn changed_gerrit_endpoint_refuses_both_role_startups() {
    let mut f = fx();
    let alice = f.v["accounts"]["alice"].as_i64().unwrap();
    let bob = f.v["accounts"]["bob"].as_i64().unwrap();
    let text = config_text(f._dir.path(), alice, bob);
    for role in ["sync", "serve"] {
        let config = |base: &str| {
            Config::parse(
                &text
                    .replace(ORIGIN, base)
                    .replace("roles = [\"sync\"]", &format!("roles = [\"{role}\"]")),
            )
            .unwrap()
        };
        let ok = config(&format!("{ORIGIN}:00443/"));
        identity::register(&mut f.store, &ok, UnixMillis::now()).unwrap();
        let invalid = config("https://example-user:fixture-only-marker@gerrit.example.test");
        let diagnostic = identity::register(&mut f.store, &invalid, UnixMillis::now()).unwrap_err();
        assert!(diagnostic.to_string().contains("invalid Gerrit origin"));
        assert!(!format!("{diagnostic:#}").contains("fixture-only-marker"));
        let different = config("https://other.example.test");
        let err = if role == "sync" {
            identity::apply(&mut f.store, &different, &NoResolver, UnixMillis::now()).unwrap_err()
        } else {
            identity::register(&mut f.store, &different, UnixMillis::now()).unwrap_err()
        };
        assert!(
            err.to_string()
                .contains("configured Gerrit origin disagrees"),
            "{err}"
        );
        assert_eq!(
            f.store
                .host(&HostId::new(HOST).unwrap())
                .unwrap()
                .unwrap()
                .base_url,
            ORIGIN
        );
    }
}

#[test]
fn interrupted_targeted_acl_read_retires_both_dependents_on_the_serve_connection() {
    let mut f = fx();
    // Use a second child of monorepo so the targeted tick only reads
    // one sibling. Both children and their parent start out readable.
    f.t.edit_access("core-api", |acl| {
        acl["inherits_from"] = serde_json::json!({"id": "monorepo", "name": "monorepo"});
    });
    f.round(true, true);
    let reader = Store::open_read_only(f.store.path()).unwrap();
    let mut expected = readable_main(&reader, "alice");
    for p in ["monorepo-child", "monorepo", "core-api"] {
        assert!(expected.remove(&key(p)), "precondition: {p}");
    }
    assert!(!expected.is_empty());
    f.t.edit_access("monorepo", |acl| {
        acl["revision"] = serde_json::json!("e3".repeat(20))
    });
    *f.t.fail_path.lock().unwrap() = Some(("/a/projects/All-Projects/access".into(), 503));
    lanternfish_daemon::engine::gerrit_new_refs(
        &mut f.store,
        &f.hs,
        &BTreeSet::from([key("monorepo-child")]),
    )
    .unwrap();
    assert_eq!(readable_main(&reader, "alice"), expected);
}

#[test]
fn a_user_only_round_with_two_acl_changes_retains_independent_readers() {
    let mut f = fx();
    f.round(true, true);
    let reader = Store::open_read_only(f.store.path()).unwrap();
    let mut expected = readable_main(&reader, "alice");
    for p in ["core-api", "monorepo", "monorepo-child"] {
        assert!(expected.remove(&key(p)), "precondition: {p}");
    }
    assert!(!expected.is_empty());
    for p in ["core-api", "monorepo"] {
        f.t.edit_access(p, |acl| {
            acl["revision"] = serde_json::json!("e4".repeat(20))
        });
    }
    f.host().expire_acl(None);
    f.round(false, true);
    assert_eq!(readable_main(&reader, "alice"), expected);
}

/// A clock rollback can leave every structure snapshot at or before the
/// durable reset fence. Such a sweep has covered no projects.
#[test]
fn a_sweep_with_only_stale_structure_applies_keeps_its_old_freshness() {
    let mut f = fx();
    f.round(true, true);
    let before = f.last_sweep().unwrap();
    let keys: Vec<_> = f
        .store
        .repos_for_host(&HostId::new(HOST).unwrap())
        .unwrap()
        .into_iter()
        .map(|r| r.key)
        .collect();
    f.store
        .invalidate_gerrit_layouts(&keys, UnixMillis(UnixMillis::now().0 + 60_000))
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    f.round(true, false);
    assert_eq!(f.last_sweep(), Some(before));
}

/// A ref tick observes a changed project ACL without running a user
/// sweep. A separate serve connection must cease honoring the old probe,
/// including when re-derivation yields the very same class identifiers.
#[test]
fn a_repo_only_tick_retires_obsolete_grants_for_existing_serve_roles() {
    let mut f = fx();
    f.round(true, true);
    let project = key("monorepo");
    let reader = Store::open_read_only(f.store.path()).unwrap();
    let mut expected = readable_main(&reader, "alice");
    assert!(expected.remove(&project));
    assert!(expected.remove(&key("monorepo-child")));
    let epoch = reader.acl_epoch().unwrap();
    f.t.edit_access("monorepo", |acl| {
        acl["revision"] = serde_json::json!("e2".repeat(20))
    });
    lanternfish_daemon::engine::gerrit_new_refs(
        &mut f.store,
        &f.hs,
        &BTreeSet::from([project.clone()]),
    )
    .unwrap();
    assert_eq!(readable_main(&reader, "alice"), expected);
    assert!(reader.acl_epoch().unwrap() > epoch);
    assert!(f.classes("monorepo").is_empty());
}

/// Drive both hold causes from a real daemon tick, then read its committed
/// state from the separate serve connection. The only new input is one tag.
#[test]
fn engine_budget_and_classes_holds_keep_identical_reader_visibility() {
    let run = |budget: bool| {
        let project = key("monorepo");
        let project_branches = stand()["refs"]["monorepo"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["name"].as_str().unwrap().starts_with("refs/heads/"))
            .count();
        let refs = Arc::new(StaticRefs::default());
        let mut f = fixture_with_refs(Some((refs.clone(), project_branches + usize::from(budget))));
        f.round(true, true);
        let reader = Store::open_read_only(f.store.path()).unwrap();
        let view = |principal: &str| {
            let facts = reader.perm_facts(&PrincipalId(principal.into())).unwrap();
            let evaluated = evaluate(
                &facts,
                UnixMillis::now(),
                &SyncedConfig {
                    max_staleness: std::time::Duration::from_secs(86_400),
                    host_max_staleness: Default::default(),
                    public_visible_to_all: false,
                    cache_ttl: std::time::Duration::from_secs(1),
                    mirrors_root: PathBuf::from("/nonexistent/mirrors"),
                },
            );
            ["refs/heads/main", "refs/tags/new"].map(|name| {
                lanternfish_daemon::visibility::visible(&facts, &evaluated, &project, name)
            })
        };
        assert_eq!(view("alice"), [true, false]);
        assert_eq!(view("unlinked"), [false, false]);
        let added = tip("refs/tags/new", &"a5".repeat(20));
        seed(&mut f.store, &project, vec![added]);
        refs.set(
            project.clone(),
            f.store.ref_tips(&project).unwrap().into_values().collect(),
        );
        if budget {
            refs.set_reach_budget(project.clone(), 5, 1);
        }
        let cause = if budget { "reach_budget" } else { "classes" };
        let count = || {
            reader
                .structure_hold_counts()
                .unwrap()
                .get(HOST)
                .and_then(|m| m.get(cause))
                .copied()
                .unwrap_or(0)
        };
        let before = count();
        let walks = f.host().reach_walks_total();
        lanternfish_daemon::engine::gerrit_new_refs(
            &mut f.store,
            &f.hs,
            &BTreeSet::from([project.clone()]),
        )
        .unwrap();
        assert!(reader.structure_held_since(&project).unwrap().is_some());
        assert_eq!(count(), before + 1);
        assert_eq!(f.host().reach_walks_total(), walks);
        [view("alice"), view("unlinked")]
    };
    let budget = run(true);
    assert_eq!(budget, [[true, false], [false, false]]);
    assert_eq!(budget, run(false));
}

/// Review M1: `held` describes the latest derivation only. A held project
/// whose next read is throttled is coverage unknown, not a hold: the
/// sweep does not finish and the project no longer reads as held.
#[test]
fn a_held_project_later_throttled_blocks_the_sweep() {
    let mut f = fx();
    f.round(true, true);
    let mono = HostRepoId::new("monorepo").unwrap();
    f.attack(250);
    std::thread::sleep(std::time::Duration::from_millis(5));
    f.round(true, false);
    assert!(f.host().is_held(&mono));
    let held_sweep = f.last_sweep().unwrap();

    std::thread::sleep(std::time::Duration::from_millis(5));
    // Only the held project's chain read is throttled.
    *f.t.fail_path.lock().unwrap() = Some(("/a/projects/monorepo/access".into(), 429));
    f.round(true, false);
    assert_eq!(
        f.last_sweep(),
        Some(held_sweep),
        "a throttled read was booked as a hold"
    );
    assert!(!f.host().is_held(&mono));
}

/// Review M2: every project's read failing is a host that is down: the
/// sweep does not finish.
#[test]
fn a_sweep_where_every_project_failed_does_not_finish() {
    let mut f = fx();
    f.round(true, true);
    let first = f.last_sweep().expect("the first sweep finished");
    std::thread::sleep(std::time::Duration::from_millis(5));
    *f.t.access_status.lock().unwrap() = Some(500);
    f.round(true, false);
    assert_eq!(f.last_sweep(), Some(first), "an all-failed sweep finished");
}

/// Review test gap: a project's own throttled or credential-failed read
/// is coverage unknown, so the host's sweep does not finish.
#[test]
fn a_projects_throttled_or_credential_failure_blocks_the_sweep() {
    for status in [429u16, 401] {
        let mut f = fx();
        f.round(true, true);
        let first = f.last_sweep().expect("the first sweep finished");
        std::thread::sleep(std::time::Duration::from_millis(5));
        *f.t.fail_path.lock().unwrap() = Some(("/a/projects/handbook/access".into(), status));
        f.round(true, false);
        assert_eq!(f.last_sweep(), Some(first), "{status}: the sweep finished");
    }
}

/// Review test gap (the leak claim itself): a held project tells a
/// principal who holds nothing of it (bob, denied every branch) nothing
/// host-wide. What feeds `perm_stale` (stale and pending hosts, a lossy
/// host) is the same as in a control run without the attack, and bob has
/// no stale or pending host. A reader of the project (alice) is unchanged
/// too while the held project's evidence is within `max_staleness`.
/// (That the sweep still finishes is
/// [`a_held_project_does_not_block_its_hosts_sweep`].)
#[test]
fn a_held_project_shows_no_perm_stale_to_anyone() {
    let cfg = |bound: std::time::Duration| SyncedConfig {
        max_staleness: bound,
        host_max_staleness: Default::default(),
        public_visible_to_all: false,
        cache_ttl: std::time::Duration::from_secs(1),
        mirrors_root: PathBuf::from("/nonexistent/mirrors"),
    };
    let long = cfg(std::time::Duration::from_secs(86_400));
    type Seen = (bool, BTreeSet<HostId>, BTreeSet<HostId>, usize);
    let seen = |f: &Fx, p: &str, c: &SyncedConfig| -> Seen {
        let facts = f.store.perm_facts(&PrincipalId(p.into())).unwrap();
        let lossy = facts.hosts.values().any(|h| h.lossy);
        let ev = evaluate(&facts, UnixMillis::now(), c);
        let mono = ev
            .units
            .keys()
            .filter(|u| u.repo() == &key("monorepo"))
            .count();
        (lossy, ev.stale_hosts, ev.pending_hosts, mono)
    };
    let run = |attack: bool| -> [Seen; 2] {
        let mut f = fx();
        let bob = f.v["accounts"]["bob"].as_i64().unwrap();
        for r in [
            "refs/heads/main",
            "refs/heads/dev",
            "refs/heads/secret",
            "refs/heads/release/1.0",
        ] {
            f.t.set(
                &format!(
                    "/a/projects/monorepo/check.access?account={bob}&perm=read&ref={}",
                    r.replace('/', "%2F")
                ),
                serde_json::json!({"message": "no", "status": 403}),
            );
        }
        f.round(true, true);
        assert!(seen(&f, "alice", &long).3 > 0, "alice reads the project");
        assert_eq!(seen(&f, "bob", &long).3, 0, "bob holds nothing of it");
        if attack {
            f.attack(250);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        f.round(true, true);
        assert_eq!(
            f.host().is_held(&HostRepoId::new("monorepo").unwrap()),
            attack
        );
        [seen(&f, "alice", &long), seen(&f, "bob", &long)]
    };
    let held = run(true);
    assert!(
        held[1].1.is_empty() && held[1].2.is_empty(),
        "bob: {:?}",
        held[1]
    );
    assert_eq!(
        held,
        run(false),
        "the hold changed what a principal is told"
    );
}
