//! GitHub wiring of the daemon (design `docs/design/scm-github.md` §12.3,
//! §14.2 slice 3): the sync role's inventory and permission round against
//! the scm crate's recorded fixture through a strict replay transport (no
//! network, never the real GitHub API). What a principal may read is
//! checked with the rules `SyncedVisibility` applies ([`evaluate`] over
//! the store's facts), and compared with the fixture's ground-truth read
//! matrix (`expected.tsv`): a differential leak test.
//!
//! The adapter's clock is the wall clock plus a test-controlled offset.
//! The transport rewrites the App JWT (minted at that clock) to one label
//! and answers token mints with an expiry one hour after the adapter's
//! clock, so token lifetimes can be driven.
//!
//! Fixture-verified only: every exchange is the scm fixture's
//! (documented, documented example or inferred shapes, see its README).

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lanternfish_daemon::config::Config;
use lanternfish_daemon::engine::inventory;
use lanternfish_daemon::identity::{self, NoResolver};
use lanternfish_daemon::indexer::Wake;
use lanternfish_daemon::sync::{HostSync, run_host};
use lanternfish_daemon::visibility::{SyncedConfig, evaluate};
use lanternfish_scm::cost::BucketId;
use lanternfish_scm::gitx::GitOptions;
use lanternfish_scm::host::BoxFut;
use lanternfish_scm::hosts::github::Clock;
use lanternfish_scm::http::{
    HeaderValue, Method, ReplayKey, ReplayTransport, Request, Response, Transport, TransportError,
};
use lanternfish_scm::model::{
    HostAccount, HostId, HostRepoId, LossReason, PrincipalId, RepoKey, SnapshotScope, UnixMillis,
};
use lanternfish_scm::store::{PermState, RepoState, Store};

mod enrolled_link;

const API: &str = "https://api.github.example.test";
const GIT: &str = "https://github.example.test";
const APP_ID: &str = "Iv23liEXAMPLE";
const PKCS1: &str =
    include_str!("../../lanternfish-scm/tests/fixtures/github/test-app-key.pkcs1.pem");
const EXPECTED: &str = include_str!("../../lanternfish-scm/tests/fixtures/github/expected.tsv");
/// The App JWT, whatever its `iat`, is sent to the replay as this.
const JWT: &str = "Bearer app-jwt";
/// Linked principals and their GitHub account ids (the fixture's).
const PEOPLE: [(&str, u64); 6] = [
    ("alice", 11),
    ("bob", 12),
    ("carol", 13),
    ("dave", 14),
    ("erin", 15),
    ("frank", 16),
];
/// Readable states are checked well inside `max_staleness`; this is past
/// it.
const DAY_MS: i64 = 86_400_000;

fn stand() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../lanternfish-scm/tests/fixtures/github/stand.json"
    ))
    .unwrap()
}

/// Repo name by numeric id (the store key).
fn names() -> BTreeMap<String, String> {
    stand()["repos"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(n, id)| (id.to_string(), n.clone()))
        .collect()
}

fn repo_id(name: &str) -> String {
    stand()["repos"][name].to_string()
}

fn key(name: &str) -> RepoKey {
    RepoKey::new(
        HostId::new("gh").unwrap(),
        HostRepoId::new(repo_id(name)).unwrap(),
    )
}

/// The ground truth of `expected.tsv` for a cloud host: repo → readers.
fn expected() -> BTreeMap<String, BTreeSet<String>> {
    let mut out = BTreeMap::new();
    for l in EXPECTED
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
    {
        let c: Vec<&str> = l.split('\t').collect();
        if !c[0].split(',').any(|h| h == "github") {
            continue;
        }
        let readers = if c[3] == "-" {
            BTreeSet::new()
        } else {
            c[3].split(',').map(String::from).collect()
        };
        out.insert(c[1].to_string(), readers);
    }
    out
}

fn json(code: u16, v: serde_json::Value) -> Response {
    Response {
        status: code,
        headers: vec![],
        body: serde_json::to_vec(&v).unwrap(),
    }
}

/// The scm fixture as a strict replay transport over a copy edited by
/// `edit`, matched per identity on the `Authorization` value.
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
    for (auth, l) in [
        (JWT, "app"),
        ("Bearer ghs_acme-token", "inst-acme"),
        ("Bearer ghs_tools-token", "inst-tools"),
        ("Bearer ghu_alice-token", "user-alice"),
        ("Bearer ghu_erin-token", "user-erin"),
    ] {
        t.label_auth(auth, l);
    }
    t
}

fn replay() -> ReplayTransport {
    replay_with(|_| {})
}

/// `path` answered `code` for `label`.
fn add(t: &mut ReplayTransport, label: &str, path: &str, resp: Response) {
    t.add(
        ReplayKey {
            method: Method::Get,
            path_and_query: path.into(),
            sudo: Some(label.into()),
        },
        resp,
    );
}

/// RFC 3339 (UTC, seconds) of a Unix time in ms.
fn rfc3339(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil from days (H. Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// The adapter's clock: wall clock plus `offset` plus `per_mark` for each
/// file in `marks` (the drain test's git helper leaves one per run).
#[derive(Debug, Clone)]
struct TestClock {
    offset: Arc<AtomicI64>,
    marks: Option<(PathBuf, i64)>,
}

impl TestClock {
    fn now(&self) -> i64 {
        let mut t = UnixMillis::now().0 + self.offset.load(Ordering::SeqCst);
        if let Some((dir, per)) = &self.marks {
            let n = std::fs::read_dir(dir).map_or(0, |d| d.count()) as i64;
            t += n * per;
        }
        t
    }
    fn clock(&self) -> Clock {
        let c = self.clone();
        Clock::fixed(move || c.now())
    }
}

/// A transport whose replay can be swapped between rounds; rewrites the
/// JWT and answers mints with an expiry relative to the adapter's clock.
#[derive(Debug)]
struct Gh {
    inner: Mutex<Arc<ReplayTransport>>,
    clock: TestClock,
    /// (installation id, adapter clock) of every mint.
    mints: Mutex<Vec<(String, i64)>>,
}

impl Gh {
    fn new(t: ReplayTransport, clock: TestClock) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Arc::new(t)),
            clock,
            mints: Mutex::new(vec![]),
        })
    }
    fn set(&self, t: ReplayTransport) {
        *self.inner.lock().unwrap() = Arc::new(t);
    }
    fn replay(&self) -> Arc<ReplayTransport> {
        self.inner.lock().unwrap().clone()
    }
    fn mints(&self, inst: &str) -> usize {
        self.mints
            .lock()
            .unwrap()
            .iter()
            .filter(|(i, _)| i == inst)
            .count()
    }
    /// Paths requested since the replay was last set.
    fn paths(&self) -> Vec<String> {
        self.replay()
            .log()
            .into_iter()
            .map(|r| r.path_and_query)
            .collect()
    }
}

impl Transport for Gh {
    fn origin(&self) -> &str {
        API
    }
    fn send<'a>(&'a self, mut req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        for (k, v) in req.headers.iter_mut() {
            if k.eq_ignore_ascii_case("authorization") && v.expose().starts_with("Bearer eyJ") {
                *v = HeaderValue::sensitive(JWT);
            }
        }
        let mint = (req.method == Method::Post)
            .then(|| {
                req.path_and_query
                    .strip_prefix("/app/installations/")
                    .and_then(|p| p.strip_suffix("/access_tokens"))
                    .map(String::from)
            })
            .flatten();
        let t = self.replay();
        Box::pin(async move {
            let mut r = t.send(req).await?;
            if let Some(inst) = mint
                && r.status == 201
            {
                let now = self.clock.now();
                self.mints.lock().unwrap().push((inst, now));
                let mut b: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                b["expires_at"] = rfc3339(now + 3_600_000).into();
                r.body = serde_json::to_vec(&b).unwrap();
            }
            Ok(r)
        })
    }
}

fn secret(dir: &Path, name: &str, body: &str) -> String {
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    p.display().to_string()
}

fn config_text(dir: &Path) -> String {
    let mut people = String::new();
    for (p, id) in PEOPLE {
        people.push_str(&format!(
            "\n[[principal]]\nid = \"{p}\"\nlinks = {{ gh = {{ id = \"{id}\" }} }}\n"
        ));
    }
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
id = "gh"
kind = "github"
base_url = "{API}"

[host.sync_identity]
cred_kind = "github_app"
secret = "file:{key}"

[host.github]
app_id = "{APP_ID}"
deployment = "cloud"
git_base = "{GIT}"
page_len = 2

[[host.github.org]]
login = "acme"
id = 100

[[host.github.org]]
login = "tools"
id = 200

[[host.github.user_token]]
account = "11"
secret = "file:{alice}"

[[host.github.user_token]]
account = "15"
secret = "file:{erin}"
{people}"#,
        data = dir.join("data").display(),
        tokens = secret(dir, "tokens.json", "{\"tokens\":[]}"),
        key = secret(dir, "app.pem", PKCS1),
        alice = secret(dir, "alice", "ghu_alice-token\n"),
        erin = secret(dir, "erin", "ghu_erin-token\n"),
    )
}

fn check(text: &str) -> anyhow::Result<Config> {
    let c = Config::parse(text)?;
    c.validate()?;
    Ok(c)
}

struct Fx {
    dir: tempfile::TempDir,
    t: Arc<Gh>,
    hs: HostSync,
    store: Store,
    cfg: Config,
}

fn build(dir: &Path, cfg: &Config, t: &Arc<Gh>, git: GitOptions) -> HostSync {
    HostSync::github(cfg, &cfg.hosts[0], t.clone(), git, Some(t.clock.clock()))
        .unwrap_or_else(|e| panic!("{e:#} ({})", dir.display()))
}

fn fx_with(clock: TestClock, git: impl Fn(&Path) -> GitOptions) -> Fx {
    fx_full(clock, git, |s| s, replay())
}

/// A fixture over the config text edited by `edit`, starting on `t`.
fn fx_full(
    clock: TestClock,
    git: impl Fn(&Path) -> GitOptions,
    edit: impl Fn(String) -> String,
    t: ReplayTransport,
) -> Fx {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let cfg = check(&edit(config_text(dir.path()))).unwrap();
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let t = Gh::new(t, clock);
    let hs = build(dir.path(), &cfg, &t, git(dir.path()));
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    Fx {
        dir,
        t,
        hs,
        store,
        cfg,
    }
}

fn fx() -> Fx {
    fx_with(wall(), |d| GitOptions::new(d.join("tmp")))
}

fn wall() -> TestClock {
    TestClock {
        offset: Arc::new(AtomicI64::new(0)),
        marks: None,
    }
}

/// One permission round with a fresh budget.
fn round(store: &mut Store, hs: &HostSync, repo_due: bool, user_due: bool) {
    let mut budget = hs.budget().unwrap();
    round_with(store, hs, repo_due, user_due, &mut budget);
}

fn round_with(
    store: &mut Store,
    hs: &HostSync,
    repo_due: bool,
    user_due: bool,
    budget: &mut lanternfish_scm::cost::Budget,
) {
    lanternfish_daemon::github::refresh_tokens(hs);
    lanternfish_daemon::engine::perm_round(
        store,
        hs,
        repo_due,
        user_due,
        budget,
        &AtomicBool::new(false),
    )
    .unwrap();
}

fn inv(store: &mut Store, hs: &HostSync) -> bool {
    lanternfish_daemon::github::refresh_tokens(hs);
    let mut unlisted = Default::default();
    let ok = inventory(store, hs, UnixMillis::now(), &mut unlisted)
        .unwrap()
        .is_some();
    lanternfish_daemon::github::moves(store, hs).unwrap();
    ok
}

impl Fx {
    fn readable_at(&self, p: &str, now: UnixMillis) -> BTreeSet<String> {
        let facts = self.store.perm_facts(&PrincipalId(p.into())).unwrap();
        let cfg = SyncedConfig {
            max_staleness: Duration::from_millis(DAY_MS as u64),
            host_max_staleness: Default::default(),
            public_visible_to_all: false,
            cache_ttl: Duration::from_secs(1),
            mirrors_root: self.dir.path().join("mirrors"),
        };
        let names = names();
        evaluate(&facts, now, &cfg)
            .units
            .keys()
            .map(|u| {
                names
                    .get(u.repo().repo.as_str())
                    .cloned()
                    .unwrap_or_else(|| format!("#{}", u.repo().repo.as_str()))
            })
            .collect()
    }

    fn readable(&self, p: &str) -> BTreeSet<String> {
        self.readable_at(p, UnixMillis::now())
    }

    /// Every principal's readable repos.
    fn matrix(&self) -> BTreeMap<String, BTreeSet<String>> {
        PEOPLE
            .iter()
            .map(|(p, _)| (p.to_string(), self.readable(p)))
            .collect()
    }

    fn state(&self, name: &str) -> (RepoState, PermState) {
        let r = self.store.repo(&key(name)).unwrap().unwrap();
        (r.state, r.perm_state)
    }

    fn last_sweep(&self) -> Option<UnixMillis> {
        self.store
            .perm_facts(&PrincipalId("alice".into()))
            .unwrap()
            .hosts
            .get(&HostId::new("gh").unwrap())
            .and_then(|h| h.last_repo_sweep)
    }

    fn snapshot_id(&self, name: &str) -> Option<i64> {
        self.store
            .current_snapshot(&SnapshotScope::Repo { repo: key(name) })
            .unwrap()
            .map(|s| s.snapshot_id)
    }

    /// Inventory and one full permission round (repos and users).
    fn setup(&mut self) {
        assert!(inv(&mut self.store, &self.hs));
        round(&mut self.store, &self.hs, true, true);
    }

    /// A new `HostSync` over the same store and config, as after a
    /// restart (the adapter's repo locations and tokens are empty).
    fn restart(&self, t: ReplayTransport, edit: impl Fn(String) -> String) -> (Arc<Gh>, HostSync) {
        let cfg = check(&edit(config_text(self.dir.path()))).unwrap();
        let g = Gh::new(t, self.t.clock.clone());
        let hs = build(
            self.dir.path(),
            &cfg,
            &g,
            GitOptions::new(self.dir.path().join("tmp")),
        );
        (g, hs)
    }
}

/// The repos `p` reads per the ground truth (cloud).
fn truth(p: &str) -> BTreeSet<String> {
    expected()
        .into_iter()
        .filter(|(_, r)| r.contains(p))
        .map(|(n, _)| n)
        .collect()
}

/// Pending → granted, and a differential leak test: after one round over
/// the fixture, what each principal may read is exactly the fixture's
/// ground-truth matrix (no repo beyond it: no leak; none missing: no
/// false negative). The user round (deny evidence off by default) changes
/// nothing.
#[test]
fn github_round_matches_ground_truth() {
    let mut f = fx();
    assert_eq!(f.hs.identity.id.0, "sync");
    assert!(inv(&mut f.store, &f.hs));
    // Inventory alone: every repo arrives pending (S1), nobody reads.
    for n in [
        "app", "site", "handbook", "old", "frozen", "app-fork", "lib",
    ] {
        assert_eq!(f.state(n), (RepoState::Active, PermState::Pending), "{n}");
    }
    for (p, _) in PEOPLE {
        assert!(f.readable(p).is_empty(), "{p} reads before any sweep");
    }
    assert_eq!(f.last_sweep(), None);

    round(&mut f.store, &f.hs, true, false);
    for (p, _) in PEOPLE {
        let got = f.readable(p);
        let want = truth(p);
        let leaked: Vec<_> = got.difference(&want).collect();
        assert!(leaked.is_empty(), "LEAK: {p} reads {leaked:?}");
        let missing: Vec<_> = want.difference(&got).collect();
        assert!(missing.is_empty(), "false negative: {p} misses {missing:?}");
    }
    assert!(
        f.last_sweep().is_some(),
        "the completing round finished a sweep"
    );
    // The App was validated and its tokens minted before any listing.
    assert!(f.t.mints("501") >= 1 && f.t.mints("502") >= 1);

    // The user round: delegated listings agree, deny evidence is off.
    let before = f.matrix();
    round(&mut f.store, &f.hs, false, true);
    assert_eq!(f.matrix(), before);
    let alice = SnapshotScope::User {
        account: HostAccount {
            host: HostId::new("gh").unwrap(),
            account: "11".into(),
        },
    };
    assert!(f.store.current_snapshot(&alice).unwrap().is_some());
}

/// A repo turned private in the listing is `pending` at once (the
/// anonymous and base-permission readers are gone) before the next
/// permission sweep, with no permission call made.
#[test]
fn github_public_to_private_narrows_before_the_next_sweep() {
    let mut f = fx();
    f.setup();
    assert!(f.readable("dave").contains("site") && f.readable("frank").contains("site"));
    f.t.set(replay_with(|v| {
        for e in v["exchanges"].as_array_mut().unwrap() {
            if let Some(rows) = e["body"]
                .as_object_mut()
                .and_then(|o| o.get_mut("repositories"))
                .and_then(|r| r.as_array_mut())
            {
                for r in rows {
                    if r["name"] == "site" {
                        r["private"] = true.into();
                        r["visibility"] = "private".into();
                    }
                }
            }
        }
    }));
    assert!(inv(&mut f.store, &f.hs));
    assert_eq!(f.state("site"), (RepoState::Active, PermState::Pending));
    for p in ["alice", "dave", "erin", "frank"] {
        assert!(!f.readable(p).contains("site"), "{p}");
    }
    assert!(
        !f.t.paths().iter().any(|p| p.contains("/collaborators")),
        "narrowed by the listing, not by a permission call"
    );
}

/// A transfer between configured organisations made while the daemon was
/// down: seen on the first listing after the restart (the seed is the old
/// location) and `pending` before anything is fetched.
#[test]
fn github_transfer_is_pending_before_any_fetch() {
    let mut f = fx();
    f.setup();
    assert!(f.readable("frank").contains("lib"));
    let t = replay_with(|v| {
        let ex = v["exchanges"].as_array_mut().unwrap();
        let mut lib = serde_json::Value::Null;
        for e in ex.iter_mut() {
            if e["sudo"] == "inst-tools"
                && e["path"] == "/installation/repositories?per_page=2&page=1"
            {
                lib = e["body"]["repositories"][0].clone();
                e["body"]["repositories"] = serde_json::json!([]);
                e["body"]["total_count"] = 0.into();
            }
        }
        assert_eq!(lib["name"], "lib");
        lib["full_name"] = "acme/lib".into();
        lib["owner"] = serde_json::json!({"id": 100, "login": "acme", "type": "Organization"});
        // A fourth page of the acme installation's listing holds it.
        let page = |n: u32| format!("{API}/installation/repositories?per_page=2&page={n}");
        let mut extra = serde_json::Value::Null;
        for e in ex.iter_mut() {
            let p = e["path"].as_str().unwrap().to_string();
            if e["sudo"] == "inst-acme" && p.starts_with("/installation/repositories?per_page=2") {
                if e["body"].get("total_count").is_some() {
                    e["body"]["total_count"] = 7.into();
                }
                if p.ends_with("page=3") {
                    extra = e.clone();
                    e["headers"]["link"] = format!(
                        "<{}>; rel=\"next\", <{}>; rel=\"last\", <{}>; rel=\"prev\", <{}>; rel=\"first\"",
                        page(4), page(4), page(2), page(1)
                    )
                    .into();
                }
            }
        }
        extra["path"] = "/installation/repositories?per_page=2&page=4".into();
        extra["body"]["repositories"] = serde_json::json!([lib]);
        extra["headers"]["link"] =
            format!("<{}>; rel=\"prev\", <{}>; rel=\"first\"", page(3), page(1)).into();
        ex.push(extra);
    });
    let (_g, hs) = f.restart(t, |s| s);
    assert!(lanternfish_daemon::github::seed(&f.store, &hs).unwrap() >= 7);
    assert!(inv(&mut f.store, &hs));
    assert_eq!(f.state("lib"), (RepoState::Active, PermState::Pending));
    assert!(!f.readable("frank").contains("lib"));
    assert!(!f.readable("alice").contains("lib"));
}

/// `acme/app` (1001) deleted and re-created under the same name: the
/// listing rows and the repository read answer with id 1099.
fn reuse_app_name(v: &mut serde_json::Value) {
    for e in v["exchanges"].as_array_mut().unwrap() {
        let single = e["path"] == "/repos/acme/app";
        let b = &mut e["body"];
        let rows: Vec<&mut serde_json::Value> = match b {
            serde_json::Value::Object(o) if o.contains_key("repositories") => o
                .get_mut("repositories")
                .and_then(|a| a.as_array_mut())
                .map(|a| a.iter_mut().collect())
                .unwrap_or_default(),
            _ if single => vec![b],
            _ => vec![],
        };
        for r in rows {
            if r["id"] == 1001 {
                r["id"] = 1099.into();
                r["node_id"] = "R_1099".into();
            }
        }
    }
}

/// A repo deleted and re-created under the same name is a new repo (new
/// numeric id): the old repo's grants never reach it; it is pending until
/// its own permissions are read.
#[test]
fn github_name_reuse_never_crosses_grants() {
    let mut f = fx();
    f.setup();
    assert!(f.readable("erin").contains("app"));
    let mut t = replay_with(reuse_app_name);
    // The old id is gone.
    add(
        &mut t,
        "inst-acme",
        "/repositories/1001",
        json(404, serde_json::json!({"message": "Not Found"})),
    );
    f.t.set(t);
    assert!(inv(&mut f.store, &f.hs));
    let new = RepoKey::new(HostId::new("gh").unwrap(), HostRepoId::new("1099").unwrap());
    let r = f.store.repo(&new).unwrap().expect("the new repo is listed");
    assert_eq!(
        (r.state, r.perm_state),
        (RepoState::Active, PermState::Pending)
    );
    for (p, _) in PEOPLE {
        assert!(!f.readable(p).contains("#1099"), "{p} reads the new repo");
    }
}

/// Review fix (§5.5, L2): after `acme/app` (1001) is deleted and
/// re-created as 1099, the old repo stays `active` until a second listing
/// misses it, with its stored clone URL `.../acme/app.git`. Its reconcile
/// must not fetch: the location check reads the name, sees id 1099 and
/// refuses before any git exchange, so key 1001 never gets the new
/// repository's refs under its old grants. The new repo (same URL, its
/// own id) is fetched (the positive control), as is every other repo.
#[test]
fn github_name_reuse_never_fetches_into_the_old_repo() {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let r = root.path();
    let hook = git_stand(r, &r.join("marks"));
    let mut f = fx_with(wall(), move |d| via_hook(d, &hook));
    f.setup();
    assert!(f.readable("erin").contains("app"));
    f.t.set(replay_with(reuse_app_name));
    let wake = Wake::default();
    let stop = AtomicBool::new(false);
    let after = |_: &mut Store| -> anyhow::Result<()> {
        stop.store(true, Ordering::SeqCst);
        Ok(())
    };
    run_host(
        &f.hs,
        &f.cfg.store_path(),
        &wake,
        &stop,
        Duration::from_millis(10),
        Duration::from_secs(3600),
        &after,
    )
    .unwrap();
    let old = f.store.repo(&key("app")).unwrap().unwrap();
    assert_eq!(old.state, RepoState::Active, "missed once: still active");
    assert!(
        f.store.ref_tips(&key("app")).unwrap().is_empty(),
        "LEAK: the old repo fetched the re-created repository's refs"
    );
    let new = RepoKey::new(HostId::new("gh").unwrap(), HostRepoId::new("1099").unwrap());
    assert!(
        !f.store.ref_tips(&new).unwrap().is_empty(),
        "the new repo is fetched under its own id"
    );
    assert!(!f.store.ref_tips(&key("site")).unwrap().is_empty());
    assert!(
        f.t.paths().iter().any(|p| p == "/repos/acme/app"),
        "the name was read before git"
    );
}

/// Review fix (§7.3, L8): a repository read wider than the listing is
/// never committed. `app` is listed private; between listings it turns
/// public and back. A rotation that reads it public in that window must
/// not grant the anonymous audience (the next listing equals the store,
/// so nothing would reset it). Once the listing says public too, the
/// rotation's public read commits.
#[test]
fn github_public_window_unseen_by_the_listing_grants_nothing() {
    let mut f = fx();
    f.setup();
    let before = f.matrix();
    assert!(!f.readable("dave").contains("app"));
    let public_read = |v: &mut serde_json::Value| {
        for e in v["exchanges"].as_array_mut().unwrap() {
            if e["path"] == "/repos/acme/app" {
                e["body"]["private"] = false.into();
                e["body"]["visibility"] = "public".into();
            }
        }
    };
    f.t.set(replay_with(public_read));
    round(&mut f.store, &f.hs, true, false);
    for (p, _) in PEOPLE {
        assert!(
            !(f.readable(p).contains("app") && !before[p].contains("app")),
            "LEAK: {p} reads app from a public window the listing never saw"
        );
    }
    assert!(f.readable("erin").contains("app"), "the old snapshot stays");
    // The listing agrees: the visibility change resets the repo, and the
    // public read now commits.
    f.t.set(replay_with(|v| {
        public_read(v);
        for e in v["exchanges"].as_array_mut().unwrap() {
            if let Some(rows) = e["body"]
                .as_object_mut()
                .and_then(|o| o.get_mut("repositories"))
                .and_then(|r| r.as_array_mut())
            {
                for r in rows {
                    if r["name"] == "app" {
                        r["private"] = false.into();
                        r["visibility"] = "public".into();
                    }
                }
            }
        }
    }));
    assert!(inv(&mut f.store, &f.hs));
    round(&mut f.store, &f.hs, true, false);
    assert!(f.readable("dave").contains("app"), "listed public: granted");
}

/// A rate-limited round changes nothing: no state, no snapshot, no
/// freshness; the next round waits for the throttle.
#[test]
fn github_rate_limited_round_changes_nothing() {
    let mut f = fx();
    f.setup();
    let before = f.matrix();
    let sweep = f.last_sweep();
    let all = [
        "app", "site", "handbook", "old", "frozen", "app-fork", "lib",
    ];
    let states: Vec<_> = all.iter().map(|n| (f.state(n), f.snapshot_id(n))).collect();
    let mut t = replay();
    for n in all {
        let org = if n == "lib" { "tools" } else { "acme" };
        let mut r = json(
            403,
            serde_json::json!({"message": "You have exceeded a secondary rate limit."}),
        );
        r.headers.push(("retry-after".into(), "60".into()));
        add(
            &mut t,
            &format!("inst-{org}"),
            &format!("/repos/{org}/{n}"),
            r,
        );
    }
    f.t.set(t);
    let mut budget = f.hs.budget().unwrap();
    round_with(&mut f.store, &f.hs, true, false, &mut budget);
    let reads =
        f.t.paths()
            .iter()
            .filter(|p| p.starts_with("/repos/"))
            .count();
    assert_eq!(reads, 1, "the round stops at the first Throttled answer");
    let after: Vec<_> = all.iter().map(|n| (f.state(n), f.snapshot_id(n))).collect();
    assert_eq!(after, states);
    assert_eq!(f.last_sweep(), sweep);
    assert_eq!(f.matrix(), before);
    // The throttle is in the loop's budget: the next round makes no call.
    round_with(&mut f.store, &f.hs, true, false, &mut budget);
    let reads =
        f.t.paths()
            .iter()
            .filter(|p| p.starts_with("/repos/"))
            .count();
    assert_eq!(reads, 1);
}

/// Unreadable permissions (403 on the collaborator listing): the repo is
/// `unsynced` (nobody reads it), the others are untouched; once readable
/// again, it is `active` with its readers back.
#[test]
fn github_unreadable_permissions_unsynced_then_back() {
    let mut f = fx();
    f.setup();
    let before = f.matrix();
    let mut t = replay();
    add(
        &mut t,
        "inst-acme",
        "/repos/acme/app/collaborators?affiliation=all&per_page=2&page=1",
        json(
            403,
            serde_json::json!({"message": "Must have push access to view repository collaborators."}),
        ),
    );
    f.t.set(t);
    round(&mut f.store, &f.hs, true, false);
    assert_eq!(f.state("app").0, RepoState::Unsynced);
    for (p, _) in PEOPLE {
        let mut want = before[p].clone();
        want.remove("app");
        assert_eq!(f.readable(p), want, "{p}");
    }
    // The rotation completed (the unreadable repo counts as read).
    let sweep = f.last_sweep();
    f.t.set(replay());
    round(&mut f.store, &f.hs, true, false);
    assert_eq!(f.state("app"), (RepoState::Active, PermState::Ok));
    assert_eq!(f.matrix(), before);
    assert!(f.last_sweep() > sweep);
}

/// After a restart, a failed listing: seeded repos are still read one by
/// one (a refused one goes `unsynced`); without the seed nothing can be
/// addressed, and the host's permission freshness does not advance, so
/// non-public grants age out (D4). Never a fresh grant without a read.
#[test]
fn github_restart_after_failed_listing_fails_closed() {
    let mut f = fx();
    f.setup();
    let before = f.last_sweep().unwrap();
    let fail = |code: u16| {
        let mut t = replay();
        add(
            &mut t,
            "inst-acme",
            "/installation/repositories?per_page=2&page=1",
            json(code, serde_json::json!({"message": "Server Error"})),
        );
        t
    };

    // Seeded, listing fails, app's collaborators refused: app unsynced.
    let mut t = fail(500);
    add(
        &mut t,
        "inst-acme",
        "/repos/acme/app/collaborators?affiliation=all&per_page=2&page=1",
        json(403, serde_json::json!({"message": "Forbidden"})),
    );
    let (_g, hs) = f.restart(t, |s| s);
    lanternfish_daemon::github::seed(&f.store, &hs).unwrap();
    assert!(!inv(&mut f.store, &hs));
    round(&mut f.store, &hs, true, false);
    assert_eq!(f.state("app").0, RepoState::Unsynced);
    assert!(!f.readable("alice").contains("app"));

    // Unseeded: no repo can be addressed; nothing is re-read, nothing is
    // fresher.
    let mid = f.last_sweep();
    let (_g, hs) = f.restart(fail(500), |s| s);
    assert!(!inv(&mut f.store, &hs));
    round(&mut f.store, &hs, true, false);
    assert_eq!(f.last_sweep(), mid);
    assert!(mid >= Some(before));
    let later = UnixMillis(UnixMillis::now().0 + DAY_MS + 1_000);
    for (p, _) in PEOPLE {
        let r = f.readable_at(p, later);
        for n in ["app", "handbook", "frozen", "app-fork", "lib"] {
            assert!(
                !r.contains(n),
                "{p} still reads private {n} past max_staleness"
            );
        }
    }
}

/// R7: the round that completes a rotation passes the rotation's start
/// as the sweep's start, so `last_repo_sweep` is the rotation start, not
/// the completing round's.
#[test]
fn github_last_repo_sweep_is_the_rotation_start() {
    let mut f = fx();
    f.setup();
    let first = f.last_sweep().unwrap();
    // The first rotation completed in the round whose targeted pass read
    // every (pending) repo: it started before any of those reads.
    let oldest = [
        "app", "site", "handbook", "old", "frozen", "app-fork", "lib",
    ]
    .iter()
    .map(|n| {
        f.store
            .current_snapshot(&SnapshotScope::Repo { repo: key(n) })
            .unwrap()
            .unwrap()
            .as_of
    })
    .min()
    .unwrap();
    assert!(
        first <= oldest,
        "sweep start {first:?} after a read at {oldest:?}"
    );
    std::thread::sleep(Duration::from_millis(20));
    let t0 = UnixMillis::now();
    // A budget for three repos (three REST calls each).
    let mut budget = f.hs.budget().unwrap();
    budget.learn_limit(&BucketId("rest".into()), 9.0);
    round_with(&mut f.store, &f.hs, true, false, &mut budget);
    assert_eq!(
        f.last_sweep(),
        Some(first),
        "an incomplete rotation finishes no sweep"
    );
    let reread = [
        "app", "site", "handbook", "old", "frozen", "app-fork", "lib",
    ]
    .iter()
    .filter(|n| {
        f.store
            .current_snapshot(&SnapshotScope::Repo { repo: key(n) })
            .unwrap()
            .unwrap()
            .as_of
            .0
            >= t0.0 - 60_000
    })
    .count();
    assert!(reread >= 3, "{reread}");
    std::thread::sleep(Duration::from_millis(20));
    let t1 = UnixMillis::now();
    round(&mut f.store, &f.hs, true, false);
    let last = f.last_sweep().unwrap();
    assert!(
        last >= t0 && last < t1,
        "last_repo_sweep {last:?} not in [{t0:?}, {t1:?})"
    );
}

/// Erin's listing grants lib and contradicts the repo grant for app.
/// Losing the credential withdraws only the former evidence.
#[test]
fn github_failed_delegated_token_retracts_only_its_user_grants() {
    let listing = || {
        replay_with(|v| {
            let rows = v["exchanges"].as_array_mut().unwrap();
            let lib = rows
                .iter()
                .find(|e| {
                    e["sudo"] == "user-alice"
                        && e["path"] == "/user/installations/502/repositories?per_page=2&page=1"
                })
                .unwrap()["body"]
                .clone();
            for e in rows {
                if e["sudo"] == "user-erin" {
                    match e["path"].as_str() {
                        Some("/user/installations/501/repositories?per_page=2&page=1") => {
                            e["body"] = serde_json::json!({"repositories": [], "total_count": 0});
                        }
                        Some("/user/installations/502/repositories?per_page=2&page=1") => {
                            e["body"] = lib.clone();
                        }
                        _ => {}
                    }
                }
            }
        })
    };
    let mut f = fx_full(
        wall(),
        |d| GitOptions::new(d.join("tmp")),
        |s| s.replace("page_len = 2", "page_len = 2\nuser_listing_denies = true"),
        listing(),
    );
    f.setup();
    let scope = SnapshotScope::User {
        account: HostAccount {
            host: HostId::new("gh").unwrap(),
            account: "15".into(),
        },
    };
    let snapshot = |f: &Fx| f.store.current_snapshot(&scope).unwrap().unwrap();
    assert!(f.readable("erin").contains("lib"));
    assert!(!f.readable("erin").contains("app"));
    let alice = f.readable("alice");
    let repo = f.snapshot_id("app");
    let mut t = listing();
    add(
        &mut t,
        "user-erin",
        "/user",
        json(401, serde_json::json!({"message": "Bad credentials"})),
    );
    f.t.set(t);
    round(&mut f.store, &f.hs, false, true);
    assert!(
        !f.readable("erin").contains("lib"),
        "revoked delegated token still grants lib"
    );
    let retracted = snapshot(&f);
    assert!(!retracted.complete && retracted.grants.is_empty());
    assert_eq!(
        retracted.lossy,
        vec![LossReason::Other(
            lanternfish_daemon::github::USER_TOKEN_REJECTED.into()
        )]
    );
    assert!(!f.readable("erin").contains("app"));
    assert_eq!(f.readable("alice"), alice);
    assert_eq!(f.snapshot_id("app"), repo);
    round(&mut f.store, &f.hs, false, true);
    assert_eq!(snapshot(&f).snapshot_id, retracted.snapshot_id);
    f.t.set(listing());
    round(&mut f.store, &f.hs, false, true);
    assert!(f.readable("erin").contains("lib"));
    assert!(!f.readable("erin").contains("app"));
    let granted = snapshot(&f);
    for (code, message) in [(503, "unavailable"), (403, "secondary rate limit")] {
        let mut t = listing();
        add(
            &mut t,
            "user-erin",
            "/user",
            json(code, serde_json::json!({"message": message})),
        );
        f.t.set(t);
        round(&mut f.store, &f.hs, false, true);
        assert_eq!(snapshot(&f).snapshot_id, granted.snapshot_id);
    }
}

#[test]
fn github_retries_a_withdrawal_when_the_store_recovers() {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let hook = git_stand(root.path(), &root.path().join("marks"));
    let mut f = fx_with(wall(), move |d| via_hook(d, &hook));
    f.setup();
    let scope = SnapshotScope::User {
        account: HostAccount {
            host: HostId::new("gh").unwrap(),
            account: "11".into(),
        },
    };
    let mut rejected = replay();
    add(
        &mut rejected,
        "user-alice",
        "/user",
        json(401, serde_json::json!({"message": "Bad credentials"})),
    );
    f.t.set(rejected);
    let db = rusqlite::Connection::open(f.store.path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER block_withdrawal BEFORE INSERT ON perm_snapshot
          WHEN NEW.lossy_json LIKE '%github_user_token_rejected%'
          BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;",
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let wake = Wake::default();
    let store_path = f.cfg.store_path();
    // Restore the store only after the real host loop has seen a failed write.
    let lanternfish_daemon::sync::Adapter::GitHub(g) = &f.hs.adapter else {
        unreachable!()
    };
    std::thread::scope(|scope| {
        let recovery = scope.spawn(|| {
            let deadline = std::time::Instant::now() + Duration::from_secs(45);
            while !g.withdrawal_pending() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "missing failed withdrawal"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let mut unavailable = replay();
            add(
                &mut unavailable,
                "user-alice",
                "/user",
                json(403, serde_json::json!({"message": "secondary rate limit"})),
            );
            f.t.set(unavailable);
            let recovery_db = rusqlite::Connection::open(&store_path).unwrap();
            recovery_db
                .execute_batch("DROP TRIGGER block_withdrawal")
                .unwrap();
        });
        let after = |_: &mut Store| {
            stop.store(true, Ordering::SeqCst);
            Ok(())
        };
        run_host(
            &f.hs,
            &store_path,
            &wake,
            &stop,
            Duration::from_millis(10),
            Duration::from_millis(100),
            &after,
        )
        .unwrap();
        recovery.join().unwrap();
    });
    let current = f.store.current_snapshot(&scope).unwrap().unwrap();
    assert!(!current.complete && current.grants.is_empty());
    assert_eq!(
        current.lossy,
        vec![LossReason::Other(
            lanternfish_daemon::github::USER_TOKEN_REJECTED.into()
        )]
    );
    let identity: String = db
        .query_row(
            "SELECT identity_id FROM perm_snapshot WHERE snapshot_id = ?",
            [current.snapshot_id],
            |row| row.get(0),
        )
        .unwrap();
    let lanternfish_daemon::sync::Adapter::GitHub(g) = &f.hs.adapter else {
        unreachable!()
    };
    assert_eq!(identity, g.host.user_identity("11").unwrap().0);
}

/// A delegated token removed from the config: the account's user-scope
/// grants are retracted once (an empty, incomplete snapshot), not kept.
#[test]
fn github_removed_user_token_is_retracted_once() {
    let mut f = fx();
    f.setup();
    let alice = SnapshotScope::User {
        account: HostAccount {
            host: HostId::new("gh").unwrap(),
            account: "11".into(),
        },
    };
    assert!(f.store.current_snapshot(&alice).unwrap().is_some());
    let (_g, hs) = f.restart(replay(), |s| {
        s.replacen(
            &format!(
                "[[host.github.user_token]]\naccount = \"11\"\nsecret = \"file:{}\"\n",
                f.dir.path().join("alice").display()
            ),
            "",
            1,
        )
    });
    round(&mut f.store, &hs, false, true);
    let s = f.store.current_snapshot(&alice).unwrap().unwrap();
    assert!(!s.complete && s.grants.is_empty());
    assert_eq!(
        s.lossy,
        vec![LossReason::Other(
            lanternfish_daemon::github::USER_TOKEN_REMOVED.into()
        )]
    );
    round(&mut f.store, &hs, false, true);
    assert_eq!(
        f.store
            .current_snapshot(&alice)
            .unwrap()
            .unwrap()
            .snapshot_id,
        s.snapshot_id
    );
}

/// R124 B1: enrolled links (`principal add`, store rows, not in the
/// config) are probed by the real user round. Erin and frank are taken
/// out of the config and enrolled instead. Erin's delegated token stays in
/// the config, so her listing writes her user snapshot; frank has none
/// (no enrolled member can have one), so his access is the repo sweep's
/// and he gets the complete, empty user snapshot (as on Bitbucket Cloud,
/// R78). A revoked enrolled link (dave) is not probed.
#[test]
fn r124_enrolled_links_get_user_rounds() {
    let unlink = |mut s: String| {
        for (p, id) in [("dave", 14), ("erin", 15), ("frank", 16)] {
            let block =
                format!("\n[[principal]]\nid = \"{p}\"\nlinks = {{ gh = {{ id = \"{id}\" }} }}\n");
            assert!(s.contains(&block));
            s = s.replace(&block, "");
        }
        s
    };
    let mut f = fx_full(wall(), |d| GitOptions::new(d.join("tmp")), unlink, replay());
    f.setup();
    for a in ["14", "15", "16"] {
        assert!(enrolled_link::user_snap(&f.store, "gh", a).is_none());
    }
    let cfg = f.cfg.clone();
    enrolled_link::enroll(&mut f.store, &cfg, "erin", "gh", "15");
    enrolled_link::enroll(&mut f.store, &cfg, "frank", "gh", "16");
    enrolled_link::enroll(&mut f.store, &cfg, "dave", "gh", "14");
    enrolled_link::revoke(&mut f.store, &cfg, "dave");
    round(&mut f.store, &f.hs, false, true);
    let s = enrolled_link::user_snap(&f.store, "gh", "15").expect("erin was not probed");
    assert!(s.complete, "{:?}", s.lossy);
    assert!(!s.grants.is_empty());
    let s = enrolled_link::user_snap(&f.store, "gh", "16").expect("frank was not probed");
    assert!(s.complete && s.grants.is_empty(), "{:?}", s.lossy);
    assert!(
        enrolled_link::user_snap(&f.store, "gh", "14").is_none(),
        "a revoked enrolled link was probed"
    );
    assert!(enrolled_link::probed(&f.store, "frank", "gh"));
    // frank reads what the sweep grants him, and is not "not yet probed".
    assert_eq!(f.readable("eval:frank"), truth("frank"));
}

// ---- token refresh inside the first round's drain --------------------------

fn git(dir: &Path, args: &[&str]) {
    let s = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "maintenance.auto")
        .env("GIT_CONFIG_VALUE_0", "false")
        .env("GIT_CONFIG_KEY_1", "gc.auto")
        .env("GIT_CONFIG_VALUE_1", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .unwrap();
    assert!(
        s.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&s.stderr)
    );
}

/// The repos the fixture lists that git can fetch.
const FETCHED: [(&str, &str); 7] = [
    ("acme", "app"),
    ("acme", "site"),
    ("acme", "handbook"),
    ("acme", "old"),
    ("acme", "app-fork"),
    ("acme", "frozen"),
    ("tools", "lib"),
];

/// A bare repository per fetched repo under `r/remotes/<org>/<name>.git`
/// (one commit on `main`), and a git remote helper that serves
/// `{GIT}/<org>/<name>.git` from there and leaves a file in `marks` per
/// run. Returns the helper's path.
fn git_stand(r: &Path, marks: &Path) -> String {
    std::fs::create_dir_all(marks).unwrap();
    let work = r.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    std::fs::write(work.join("f.txt"), "lft_gh_1\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(
        &work,
        &[
            "-c",
            "user.email=t@example.test",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "i",
        ],
    );
    for (o, n) in FETCHED {
        let bare = r.join(format!("remotes/{o}/{n}.git"));
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);
        git(
            &work,
            &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
        );
    }
    let hook = r.join("hook.sh");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\nmktemp {m}/m.XXXXXX >/dev/null\nexec git \"$1\" \"{rem}/$2\"\n",
            m = marks.display(),
            rem = r.join("remotes").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    hook.display().to_string()
}

/// Git options that send `{GIT}/...` to `hook`.
fn via_hook(d: &Path, hook: &str) -> GitOptions {
    let mut g = GitOptions::new(d.join("tmp"));
    g.extra_config = vec![
        "protocol.ext.allow=always".into(),
        format!("url.ext::{hook} %s .insteadOf={GIT}/"),
    ];
    g
}

/// R11: installation tokens are refreshed before **every** tick, the
/// ticks of the first round's drain included. Each git run advances the
/// adapter's clock by 25 min (the remote helper leaves a mark), so after
/// one repo's fetch the token minted before it has under 15 min left and
/// the adapter's git credential refuses it; only a refresh before the
/// next tick lets the next repo fetch.
#[test]
fn github_tokens_are_refreshed_before_every_tick_of_the_drain() {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let r = root.path();
    let marks = r.join("marks");
    let hook_s = git_stand(r, &marks);
    let clock = TestClock {
        offset: Arc::new(AtomicI64::new(0)),
        marks: Some((marks.clone(), 25 * 60_000)),
    };
    let mut f = fx_with(clock, move |d| via_hook(d, &hook_s));
    f.hs.tick_max = 1;
    let wake = Wake::default();
    let stop = AtomicBool::new(false);
    let after = |_: &mut Store| -> anyhow::Result<()> {
        stop.store(true, Ordering::SeqCst);
        Ok(())
    };
    run_host(
        &f.hs,
        &f.cfg.store_path(),
        &wake,
        &stop,
        Duration::from_millis(10),
        Duration::from_secs(3600),
        &after,
    )
    .unwrap();
    let runs = std::fs::read_dir(&marks).unwrap().count();
    assert!(runs >= 2, "git ran {runs} times");
    let mut missing = Vec::new();
    for (_, n) in FETCHED {
        let rec = f.store.repo(&key(n)).unwrap().unwrap();
        if rec.disabled {
            continue;
        }
        if f.store.ref_tips(&key(n)).unwrap().is_empty() {
            missing.push(n);
        }
    }
    assert!(
        missing.is_empty(),
        "not fetched (token not refreshed?): {missing:?}"
    );
    assert!(
        f.t.mints("501") >= 3,
        "mints for acme: {}",
        f.t.mints("501")
    );
}

// ---- differential and deny evidence ----------------------------------------

/// The fixture plus a private `vault` (id 1007) in acme that only alice
/// (and the sync account) can read: a fourth page of the acme listing, its
/// repository read and its collaborators.
fn with_vault(v: &mut serde_json::Value) {
    let ex = v["exchanges"].as_array_mut().unwrap();
    let page = |n: u32| format!("{API}/installation/repositories?per_page=2&page={n}");
    let find = |ex: &Vec<serde_json::Value>, label: &str, path: &str| {
        ex.iter()
            .find(|e| e["sudo"] == label && e["path"] == path)
            .unwrap_or_else(|| panic!("{label} {path}"))
            .clone()
    };
    let mut repo = find(ex, "inst-acme", "/repos/acme/app");
    for (k, val) in [
        ("id", serde_json::json!(1007)),
        ("name", "vault".into()),
        ("full_name", "acme/vault".into()),
        ("node_id", "R_1007".into()),
    ] {
        repo["body"][k] = val;
    }
    repo["path"] = "/repos/acme/vault".into();
    let mut collab = find(
        ex,
        "inst-acme",
        "/repos/acme/app/collaborators?affiliation=all&per_page=2&page=1",
    );
    collab["path"] = "/repos/acme/vault/collaborators?affiliation=all&per_page=2&page=1".into();
    collab["headers"] = serde_json::json!({});
    let mut listing = find(
        ex,
        "inst-acme",
        "/installation/repositories?per_page=2&page=3",
    );
    for e in ex.iter_mut() {
        let p = e["path"].as_str().unwrap().to_string();
        if e["sudo"] == "inst-acme" && p.starts_with("/installation/repositories?per_page=2") {
            if e["body"].get("total_count").is_some() {
                e["body"]["total_count"] = 7.into();
            }
            if p.ends_with("page=3") {
                e["headers"]["link"] = format!(
                    "<{}>; rel=\"next\", <{}>; rel=\"last\", <{}>; rel=\"prev\", <{}>; rel=\"first\"",
                    page(4),
                    page(4),
                    page(2),
                    page(1)
                )
                .into();
            }
        }
    }
    let mut row = repo["body"].clone();
    row.as_object_mut().unwrap().remove("parent");
    if listing["body"].get("total_count").is_some() {
        listing["body"]["total_count"] = 7.into();
    }
    listing["path"] = "/installation/repositories?per_page=2&page=4".into();
    listing["body"]["repositories"] = serde_json::json!([row]);
    listing["headers"]["link"] =
        format!("<{}>; rel=\"prev\", <{}>; rel=\"first\"", page(3), page(1)).into();
    ex.push(listing);
    ex.push(repo);
    ex.push(collab);
}

/// What `p` sees, without the dates: (unit, public) pairs and the
/// disclosed stale and pending hosts.
type Seen = (Vec<(String, bool)>, Vec<String>, Vec<String>);

impl Fx {
    fn seen(&self, p: &str) -> Seen {
        let facts = self.store.perm_facts(&PrincipalId(p.into())).unwrap();
        let cfg = SyncedConfig {
            max_staleness: Duration::from_millis(DAY_MS as u64),
            host_max_staleness: Default::default(),
            public_visible_to_all: false,
            cache_ttl: Duration::from_secs(1),
            mirrors_root: self.dir.path().join("mirrors"),
        };
        let e = evaluate(&facts, UnixMillis::now(), &cfg);
        (
            e.units
                .iter()
                .map(|(u, g)| (format!("{u:?}"), g.public))
                .collect(),
            e.stale_hosts.iter().map(|h| h.to_string()).collect(),
            e.pending_hosts.iter().map(|h| h.to_string()).collect(),
        )
    }
}

/// Differential (in the style of `leak_synced.rs`): a private repository
/// the principal has no path to changes nothing it sees (units and
/// disclosures), whether that repository is synced and granted to someone
/// else, or still pending. Its reader sees it (the positive control).
#[test]
fn github_differential_unrelated_private_repo_changes_nothing() {
    let mut a = fx();
    a.setup();
    let mut b = fx_full(
        wall(),
        |d| GitOptions::new(d.join("tmp")),
        |s| s,
        replay_with(with_vault),
    );
    b.setup();
    assert!(
        b.readable("alice").contains("#1007"),
        "alice reads the vault"
    );
    let mut c = fx_full(
        wall(),
        |d| GitOptions::new(d.join("tmp")),
        |s| s,
        replay_with(with_vault),
    );
    assert!(inv(&mut c.store, &c.hs));
    // c: everything synced but the vault, which is still pending.
    c.t.set(replay());
    round(&mut c.store, &c.hs, true, true);
    let vault = RepoKey::new(HostId::new("gh").unwrap(), HostRepoId::new("1007").unwrap());
    assert_eq!(
        c.store.repo(&vault).unwrap().unwrap().perm_state,
        PermState::Pending
    );
    for p in ["bob", "carol", "dave", "erin", "frank"] {
        let base = a.seen(p);
        assert_eq!(b.seen(p), base, "{p}: a synced vault granted to alice");
        assert_eq!(c.seen(p), base, "{p}: a pending vault");
    }
}

/// Deny evidence on (`user_listing_denies = true`): erin's complete
/// listing omits `app`, which the sweep grants her: suspended (never
/// deleted), and the next sweep does not lift it. An incomplete listing
/// (it names a repo the inventory does not know) keeps it. Her complete
/// listing naming `app` again lifts it.
#[test]
fn github_deny_evidence_suspends_keeps_and_lifts() {
    let on = |s: String| {
        s.replace(
            "page_len = 2\n",
            "page_len = 2\nuser_listing_denies = true\n",
        )
    };
    let mut f = fx_full(wall(), |d| GitOptions::new(d.join("tmp")), on, replay());
    f.setup();
    assert!(f.readable("erin").contains("app"));
    let app = lanternfish_scm::model::AclUnit::Repo { repo: key("app") };
    assert!(f.store.suspensions(&app).unwrap().is_empty());
    let erin_rows = |rows: serde_json::Value| {
        move |v: &mut serde_json::Value| {
            for e in v["exchanges"].as_array_mut().unwrap() {
                if e["sudo"] == "user-erin"
                    && e["path"] == "/user/installations/501/repositories?per_page=2&page=1"
                {
                    let n = rows.as_array().unwrap().len();
                    e["body"]["repositories"] = rows.clone();
                    e["body"]["total_count"] = n.into();
                }
            }
        }
    };
    // Complete, without app: suspended.
    f.t.set(replay_with(erin_rows(serde_json::json!([]))));
    round(&mut f.store, &f.hs, false, true);
    assert!(!f.readable("erin").contains("app"));
    assert_eq!(
        f.store.suspensions(&app).unwrap(),
        vec![("account".to_string(), "15".to_string())]
    );
    // The next sweep still grants her (the evidence contradicts it).
    f.t.set(replay());
    round(&mut f.store, &f.hs, true, false);
    assert!(!f.readable("erin").contains("app"));
    // Incomplete (an unknown repo listed), without app: kept.
    let mut unknown = stand()["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "/repos/acme/app" && e["sudo"] == "inst-acme")
        .unwrap()["body"]
        .clone();
    unknown["id"] = 1999.into();
    unknown["name"] = "newthing".into();
    unknown["full_name"] = "acme/newthing".into();
    unknown.as_object_mut().unwrap().remove("parent");
    f.t.set(replay_with(erin_rows(serde_json::json!([unknown]))));
    round(&mut f.store, &f.hs, false, true);
    let erin = SnapshotScope::User {
        account: HostAccount {
            host: HostId::new("gh").unwrap(),
            account: "15".into(),
        },
    };
    assert!(!f.store.current_snapshot(&erin).unwrap().unwrap().complete);
    assert_eq!(f.store.suspensions(&app).unwrap().len(), 1);
    assert!(!f.readable("erin").contains("app"));
    // Complete and naming app: lifted.
    f.t.set(replay());
    round(&mut f.store, &f.hs, false, true);
    assert!(f.store.suspensions(&app).unwrap().is_empty());
    assert!(f.readable("erin").contains("app"));
}
