//! R115 step 2: Bitbucket Cloud permission passes that span rounds, mode R
//! (design `docs/design/bbc-multi-round-sweep.md` §6, items cited by
//! number). A generated stand (`Stand`): workspaces `acme` and `beta` with
//! as many repositories and readers as a test needs, served by a strict
//! replay transport for every endpoint the rounds call (the inventory
//! listing, the bulk sweep, the per-repo effective listing, `GetRepo`, the
//! perms account's discovery listing). A round's REST budget is a fresh
//! sync bucket of `k` calls (`tight`), which is what refills between two
//! rounds; `round_wait_max = 0` stops a round at once when it is spent.

mod log_sink;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lanternfish_daemon::config::Config;
use lanternfish_daemon::engine::inventory;
use lanternfish_daemon::identity::{self, NoResolver};
use lanternfish_daemon::sync::{Adapter, HostSync};
use lanternfish_daemon::visibility::{SyncedConfig, evaluate};
use lanternfish_scm::cost::{BucketId, BucketKind, Budget, Cost, Tier, TierShares};
use lanternfish_scm::gitx::GitOptions;
use lanternfish_scm::host::BoxFut;
use lanternfish_scm::http::{
    Method, ReplayKey, ReplayTransport, Request, Response, Transport, TransportError,
};
use lanternfish_scm::model::{HostId, HostRepoId, PrincipalId, RepoKey, SnapshotScope, UnixMillis};
use lanternfish_scm::store::{RepoState, Store};
use serde_json::{Value, json};

const API: &str = "https://api.bbc.example.test";

fn stand_json() -> Value {
    serde_json::from_str(include_str!(
        "../../lanternfish-scm/tests/fixtures/bbcloud/stand.json"
    ))
    .unwrap()
}

fn fixed(kind: &str, name: &str) -> String {
    stand_json()[kind][name].as_str().unwrap().to_string()
}

fn enc(u: &str) -> String {
    u.replace('{', "%7B").replace('}', "%7D")
}

/// The fixture's sync (perms) account: an admin row on every repo.
fn sync_acct() -> String {
    fixed("accounts", "sync")
}

fn alice() -> String {
    fixed("accounts", "alice")
}

/// A generated repository.
#[derive(Debug, Clone)]
struct Repo {
    name: String,
    uuid: String,
    private: bool,
    /// Account uuids with read (the sync account is always an admin).
    readers: Vec<String>,
}

/// Generated workspaces: `acme` (index 0) and `beta` (index 1).
#[derive(Debug, Clone)]
struct Stand {
    ws: [Vec<Repo>; 2],
    /// Per-repo endpoints that answer this status instead of rows (a JSON
    /// error body; for 200, an HTML page: not the JSON expected).
    status: std::collections::BTreeMap<String, u16>,
    /// Per-repo endpoints that answer 200 with no rows at all.
    empty: std::collections::BTreeSet<String>,
    /// Repositories (by uuid) the inventory's listing leaves out: the
    /// perms account still sees them (a discovery hint, S3).
    inv_hidden: std::collections::BTreeSet<String>,
    /// Workspaces (by index) whose perms discovery listing answers this
    /// status instead of rows (R154 review MEDIUM-1).
    listing_status: std::collections::BTreeMap<usize, u16>,
}

const WS: [&str; 2] = ["acme", "beta"];

fn repo(ws: usize, i: usize, readers: &[String]) -> Repo {
    Repo {
        name: format!("{}{i}", WS[ws]),
        uuid: format!("{{d0000000-0000-4000-8000-{:06}{:06}}}", ws + 1, i),
        private: true,
        readers: readers.to_vec(),
    }
}

impl Stand {
    /// `n0` repos in acme and `n1` in beta, each read by alice.
    fn new(n0: usize, n1: usize) -> Self {
        Self {
            ws: [
                (0..n0).map(|i| repo(0, i, &[alice()])).collect(),
                (0..n1).map(|i| repo(1, i, &[alice()])).collect(),
            ],
            status: Default::default(),
            empty: Default::default(),
            inv_hidden: Default::default(),
            listing_status: Default::default(),
        }
    }

    fn ws_uuid(ws: usize) -> String {
        fixed("workspaces", WS[ws])
    }

    fn row(ws: usize, r: &Repo) -> Value {
        json!({
            "created_on": "2026-01-01T00:00:00.000000+00:00",
            "full_name": format!("{}/{}", WS[ws], r.name),
            "is_private": r.private,
            "links": {"clone": [{"href": "https://evil.example.test/x.git", "name": "https"}]},
            "mainbranch": {"name": "main", "type": "branch"},
            "name": r.name,
            "parent": null,
            "project": {"key": "P1", "type": "project", "uuid": fixed("projects", "P1")},
            "scm": "git",
            "slug": r.name,
            "type": "repository",
            "updated_on": "2026-11-30T12:00:00.000000+00:00",
            "uuid": r.uuid,
            "workspace": {"slug": WS[ws], "type": "workspace", "uuid": Self::ws_uuid(ws)},
        })
    }

    fn perm_rows(ws: usize, r: &Repo) -> Vec<Value> {
        std::iter::once((sync_acct(), "admin"))
            .chain(r.readers.iter().map(|a| (a.clone(), "read")))
            .map(|(a, p)| {
                json!({
                    "permission": p,
                    "repository": {"full_name": format!("{}/{}", WS[ws], r.name),
                                   "name": r.name, "type": "repository", "uuid": r.uuid},
                    "type": "repository_permission",
                    "user": {"type": "user", "uuid": a},
                })
            })
            .collect()
    }

    /// Pages of `rows` at `pagelen` 2 under `path?query&page=k`.
    fn pages(t: &mut ReplayTransport, sudo: &str, path: &str, query: &str, rows: &[Value]) {
        let n = rows.len().div_ceil(2).max(1);
        for k in 1..=n {
            let vals: Vec<Value> = rows.iter().skip((k - 1) * 2).take(2).cloned().collect();
            let mut body = json!({"page": k, "pagelen": 2, "size": rows.len(), "values": vals});
            if k < n {
                body["next"] = Value::from(format!("{API}{path}?{query}&page={}", k + 1));
            }
            t.add(
                ReplayKey {
                    method: Method::Get,
                    path_and_query: format!("{path}?{query}&page={k}"),
                    sudo: Some(sudo.into()),
                },
                resp(200, body),
            );
        }
    }

    fn transport(&self) -> ReplayTransport {
        let v = stand_json();
        let mut t = ReplayTransport::new(API);
        let ws_paths: Vec<String> = (0..2)
            .flat_map(|ws| {
                let u = enc(&Self::ws_uuid(ws));
                [
                    format!("/2.0/repositories/{u}?pagelen=2"),
                    format!("/2.0/repositories/{u}/"),
                    format!("/2.0/workspaces/{u}/permissions/repositories?pagelen=2"),
                    format!("/2.0/workspaces/{u}/permissions/repositories/"),
                ]
            })
            .collect();
        for e in v["exchanges"].as_array().unwrap() {
            let p = e["path"].as_str().unwrap();
            if ws_paths.iter().any(|w| p.starts_with(w.as_str())) {
                continue;
            }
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
                    path_and_query: p.into(),
                    sudo: e["sudo"].as_str().map(String::from),
                },
                Response {
                    status: e["status"].as_u64().unwrap() as u16,
                    headers,
                    body: serde_json::to_vec(&e["body"]).unwrap(),
                },
            );
        }
        for (ws, repos) in self.ws.iter().enumerate() {
            let u = enc(&Self::ws_uuid(ws));
            let listing: Vec<Value> = repos.iter().map(|r| Self::row(ws, r)).collect();
            let inv: Vec<Value> = repos
                .iter()
                .filter(|r| !self.inv_hidden.contains(&r.uuid))
                .map(|r| Self::row(ws, r))
                .collect();
            let path = format!("/2.0/repositories/{u}");
            // The inventory's listing, and the perms account's discovery
            // listing of the same workspace (mode R, S3).
            Self::pages(&mut t, "inv", &path, "pagelen=2&sort=created_on", &inv);
            Self::pages(
                &mut t,
                "perms",
                &path,
                "pagelen=2&sort=created_on",
                &listing,
            );
            if let Some(code) = self.listing_status.get(&ws) {
                for k in 1..=3 {
                    t.add(
                        ReplayKey {
                            method: Method::Get,
                            path_and_query: format!("{path}?pagelen=2&sort=created_on&page={k}"),
                            sudo: Some("perms".into()),
                        },
                        resp(*code, json!({"type": "error", "error": {"message": "x"}})),
                    );
                }
            }
            let bulk: Vec<Value> = repos.iter().flat_map(|r| Self::perm_rows(ws, r)).collect();
            Self::pages(
                &mut t,
                "perms",
                &format!("/2.0/workspaces/{u}/permissions/repositories"),
                "pagelen=2&sort=repository.created_on",
                &bulk,
            );
            for r in repos {
                let ru = enc(&r.uuid);
                t.add(
                    ReplayKey {
                        method: Method::Get,
                        path_and_query: format!("/2.0/repositories/{u}/{ru}"),
                        sudo: Some("inv".into()),
                    },
                    resp(200, Self::row(ws, r)),
                );
                let rp = format!("/2.0/workspaces/{u}/permissions/repositories/{ru}");
                match self.status.get(&r.uuid) {
                    Some(code) => {
                        for k in 1..=3 {
                            t.add(
                                ReplayKey {
                                    method: Method::Get,
                                    path_and_query: format!("{rp}?pagelen=2&page={k}"),
                                    sudo: Some("perms".into()),
                                },
                                if *code == 200 {
                                    Response {
                                        status: 200,
                                        headers: vec![],
                                        body: b"<html>maintenance</html>".to_vec(),
                                    }
                                } else {
                                    resp(*code, json!({"type": "error", "error": {"message": "x"}}))
                                },
                            );
                        }
                    }
                    None if self.empty.contains(&r.uuid) => {
                        Self::pages(&mut t, "perms", &rp, "pagelen=2", &[])
                    }
                    None => Self::pages(&mut t, "perms", &rp, "pagelen=2", &Self::perm_rows(ws, r)),
                }
            }
        }
        for l in ["inv", "perms", "hooks", "alice", "bob"] {
            t.label_auth(&format!("Bearer {l}-token"), l);
        }
        t
    }
}

fn resp(code: u16, v: Value) -> Response {
    Response {
        status: code,
        headers: vec![],
        body: serde_json::to_vec(&v).unwrap(),
    }
}

/// A transport whose replay can be swapped between rounds. `.1`: a page
/// whose every second answer drops its last row (R111's boundary re-read
/// then never matches), with the count of its requests.
#[derive(Debug)]
struct Swap(Mutex<Arc<ReplayTransport>>, Mutex<Option<(String, usize)>>);

impl Transport for Swap {
    fn origin(&self) -> &str {
        API
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        let t = self.0.lock().unwrap().clone();
        let flip = match self.1.lock().unwrap().as_mut() {
            Some((p, n)) if *p == req.path_and_query => {
                *n += 1;
                *n % 2 == 0
            }
            _ => false,
        };
        Box::pin(async move {
            let mut r = t.send(req).await?;
            if flip {
                let mut v: Value = serde_json::from_slice(&r.body).unwrap();
                v["values"].as_array_mut().unwrap().pop();
                r.body = serde_json::to_vec(&v).unwrap();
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

fn config_text(dir: &Path, extra_host: &str) -> String {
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
{extra_host}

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

[[principal]]
id = "alice"
links = {{ bbc = {{ id = "{alice}" }} }}
"#,
        data = dir.join("data").display(),
        tokens = secret(dir, "tokens.json", "{\"tokens\":[]}"),
        perms = secret(dir, "perms", "perms-token\n"),
        inv = secret(dir, "inv", "inv-token\n"),
        alice = alice(),
    )
}

struct Fx {
    dir: tempfile::TempDir,
    swap: Arc<Swap>,
    hs: HostSync,
    store: Store,
    stand: Stand,
    unlisted: std::collections::BTreeSet<RepoKey>,
    store_path: std::path::PathBuf,
}

fn host_sync(dir: &Path, swap: Arc<Swap>, extra_host: &str) -> (Config, HostSync) {
    let cfg = Config::parse(&config_text(dir, extra_host)).unwrap();
    cfg.validate().unwrap();
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let hs = HostSync::bbc(&cfg, &cfg.hosts[0], swap, GitOptions::new(dir.join("tmp"))).unwrap();
    (cfg, hs)
}

impl Fx {
    fn new(stand: Stand) -> Self {
        Self::with(stand, "")
    }

    fn with(stand: Stand, extra_host: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let swap = Arc::new(Swap(
            Mutex::new(Arc::new(stand.transport())),
            Mutex::new(None),
        ));
        let (cfg, hs) = host_sync(dir.path(), swap.clone(), extra_host);
        let mut store = Store::open(&cfg.store_path()).unwrap();
        identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
        let mut f = Fx {
            dir,
            swap,
            hs,
            store,
            stand,
            unlisted: Default::default(),
            store_path: cfg.store_path(),
        };
        f.bbc().round_wait_max = Duration::ZERO;
        f
    }

    fn bbc(&mut self) -> &mut lanternfish_daemon::bbc::BbcSync {
        let Adapter::Bbc(s) = &mut self.hs.adapter else {
            unreachable!()
        };
        s
    }

    /// Serve the current stand on a fresh transport; returns it (its log
    /// is this step's requests).
    fn serve(&mut self) -> Arc<ReplayTransport> {
        let t = Arc::new(self.stand.transport());
        *self.swap.0.lock().unwrap() = t.clone();
        t
    }

    /// A restart: a new sync role on the same store and stand.
    fn restart(&mut self, extra_host: &str) {
        let (_, hs) = host_sync(self.dir.path(), self.swap.clone(), extra_host);
        self.hs = hs;
        self.unlisted.clear();
        self.bbc().round_wait_max = Duration::ZERO;
    }

    fn list(&mut self) {
        self.serve();
        inventory(
            &mut self.store,
            &self.hs,
            UnixMillis::now(),
            &mut self.unlisted,
        )
        .unwrap()
        .unwrap();
    }

    /// A budget whose sync (perms) bucket allows `calls` an hour; `None`:
    /// the host's default.
    fn budget(&self, calls: Option<f64>) -> Budget {
        let Adapter::Bbc(s) = &self.hs.adapter else {
            unreachable!()
        };
        let mut buckets = s.host.default_buckets();
        if let Some(calls) = calls {
            for b in &mut buckets {
                if b.id.0 == "rest:sync"
                    && let BucketKind::Window { limit, .. } = &mut b.kind
                {
                    *limit = calls;
                }
            }
        }
        Budget::new(buckets, TierShares::default(), 0.0).unwrap()
    }

    /// One permission round (repos due, users not) on a budget of `calls`;
    /// returns the requests it sent.
    fn round(&mut self, calls: Option<f64>) -> Arc<ReplayTransport> {
        let mut b = self.budget(calls);
        self.round_on(&mut b)
    }

    /// One permission round on the host's own perms limit (800 an hour)
    /// with only `room` calls of it left, the rest spent by the sweep's
    /// own tier (so no other tier is active); `before` may charge the
    /// budget first, at `now` (seconds).
    fn round_room(
        &mut self,
        room: f64,
        before: impl FnOnce(&mut Budget, f64),
    ) -> Arc<ReplayTransport> {
        let mut b = self.budget(None);
        let now = UnixMillis::now().0 as f64 / 1000.0;
        let spend = b.limit(&BucketId("rest:sync".into())).unwrap() - room;
        if spend > 0.0 {
            let c = Cost::one("rest:sync", spend);
            assert!(b.try_charge(Tier::PermSweep, &c, now).unwrap().is_ok());
        }
        before(&mut b, now);
        self.round_on(&mut b)
    }

    fn round_on(&mut self, b: &mut Budget) -> Arc<ReplayTransport> {
        let t = self.serve();
        lanternfish_daemon::engine::perm_round(
            &mut self.store,
            &self.hs,
            true,
            false,
            b,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        assert!(
            t.misses().is_empty(),
            "unmatched requests: {:?}",
            t.misses()
        );
        t
    }

    /// A round where repos are not due (targeted syncs only).
    fn quiet_round(&mut self) {
        let t = self.serve();
        let mut b = self.budget(None);
        lanternfish_daemon::engine::perm_round(
            &mut self.store,
            &self.hs,
            false,
            false,
            &mut b,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        assert!(
            t.misses().is_empty(),
            "unmatched requests: {:?}",
            t.misses()
        );
    }

    /// The inventory, then a round with the default budget: the first pass
    /// (bulk, one round).
    fn setup(&mut self) {
        self.list();
        self.round(None);
        assert!(self.last_sweep().is_some(), "the first pass finished");
    }

    /// `sweep_over_budget` (the `lf_bbc_sweep_over_budget` gauge's source).
    fn over_budget(&self) -> Option<u64> {
        let Adapter::Bbc(s) = &self.hs.adapter else {
            unreachable!()
        };
        s.status.lock().unwrap().sweep_over_budget
    }

    fn progress(&self) -> Option<f64> {
        let Adapter::Bbc(s) = &self.hs.adapter else {
            unreachable!()
        };
        s.status.lock().unwrap().pass_progress
    }

    fn last_sweep(&self) -> Option<UnixMillis> {
        self.store
            .perm_facts(&PrincipalId("alice".into()))
            .unwrap()
            .hosts[&HostId::new("bbc").unwrap()]
            .last_repo_sweep
    }

    /// R115 (e) review HIGH-1: the host-wide "older than" trigger on a
    /// pass host.
    fn trigger(&self) -> Option<UnixMillis> {
        self.store
            .perm_facts(&PrincipalId("alice".into()))
            .unwrap()
            .hosts[&HostId::new("bbc").unwrap()]
            .pass_finished
    }

    fn as_of(&self, r: &Repo) -> UnixMillis {
        self.store
            .current_snapshot(&SnapshotScope::Repo { repo: key(r) })
            .unwrap()
            .unwrap()
            .as_of
    }

    /// Dates every current repo snapshot back by `by`, beside the store.
    fn date_back(&self, by: Duration) {
        let n = rusqlite::Connection::open(&self.store_path)
            .unwrap()
            .execute(
                "UPDATE perm_snapshot SET as_of = as_of - ?1 \
                 WHERE scope_kind = 'repo' AND current = 1",
                [by.as_millis() as i64],
            )
            .unwrap();
        assert!(n > 0, "no snapshot to date back");
    }

    /// Repo names alice may read at `now`.
    fn readable_at(&self, now: UnixMillis) -> Vec<String> {
        let facts = self.store.perm_facts(&PrincipalId("alice".into())).unwrap();
        let cfg = SyncedConfig {
            max_staleness: Duration::from_secs(4 * 3600),
            host_max_staleness: Default::default(),
            public_visible_to_all: false,
            cache_ttl: Duration::from_secs(1),
            mirrors_root: self.dir.path().join("mirrors"),
        };
        let names: std::collections::BTreeMap<String, String> = self
            .stand
            .ws
            .iter()
            .flatten()
            .map(|r| (r.uuid.clone(), r.name.clone()))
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

    fn readable(&self) -> Vec<String> {
        self.readable_at(UnixMillis::now())
    }

    fn repo(&self, ws: usize, i: usize) -> Repo {
        self.stand.ws[ws][i].clone()
    }
}

fn key(r: &Repo) -> RepoKey {
    RepoKey::new(
        HostId::new("bbc").unwrap(),
        HostRepoId::new(r.uuid.clone()).unwrap(),
    )
}

/// The repos (by name) whose own effective listing a transport saw read
/// (page 1 only: one per read).
fn per_repo_reads(t: &ReplayTransport, stand: &Stand) -> Vec<String> {
    let mut out = Vec::new();
    for r in t.log() {
        let p = r.path_and_query;
        if !p.contains("/permissions/repositories/") || !p.ends_with("&page=1") {
            continue;
        }
        if let Some(repo) = stand
            .ws
            .iter()
            .flatten()
            .find(|x| p.contains(&enc(&x.uuid)))
        {
            out.push(repo.name.clone());
        }
    }
    out
}

/// Bulk sweep pages a transport saw for workspace `ws`.
fn bulk_calls(t: &ReplayTransport, ws: usize) -> usize {
    let u = enc(&Stand::ws_uuid(ws));
    t.log()
        .iter()
        .filter(|r| {
            r.path_and_query.starts_with(&format!(
                "/2.0/workspaces/{u}/permissions/repositories?pagelen=2&"
            ))
        })
        .count()
}

fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// Item 6: a workspace whose bulk sweep needs more calls than a round's
/// budget is swept over several rounds, and the pass finishes: every live
/// repo read once in it, and `last_repo_sweep` is the pass start.
///
/// acme has 10 repos (20 rows: 10 pages, 19 calls in bulk); each round
/// gets 4 calls. Red on R111: the bulk sweep restarts at page 1 every
/// round and never finishes, so `last_repo_sweep` never moves.
#[test]
fn a_sweep_larger_than_a_round_completes_over_several_rounds() {
    let _log = log_sink::shared();
    let mut f = Fx::new(Stand::new(10, 1));
    f.setup();
    let first = f.last_sweep().unwrap();
    let before = UnixMillis::now();
    // The first round of the pass: acme's bulk sweep is stopped.
    let t = f.round(Some(4.0));
    let after = UnixMillis::now();
    assert_eq!(bulk_calls(&t, 0), 4, "the budget stopped acme's bulk sweep");
    assert_eq!(f.last_sweep(), Some(first));
    let mut reads: Vec<String> = Vec::new();
    let mut rounds = 1;
    // Review MEDIUM-1 (M3 kept): the open pass is disclosed while it runs
    // by `lf_bbc_sweep_pass_progress`, below 1, and above 0 once the pass
    // has settled something. Mutation: "never set it while a pass is
    // open" (the finished setup pass left it at 0).
    let mut advanced = false;
    while f.last_sweep() == Some(first) && rounds < 12 {
        // Step (f), §7: the gauge is item 16's condition (the bound over
        // `max_staleness`), so a budget stop alone does not set it.
        assert_eq!(f.over_budget(), None, "round {rounds}: the bound fits");
        let p = f.progress().expect("an open pass has progress");
        assert!(p < 1.0, "round {rounds}: open, {p}");
        advanced |= p > 0.0;
        let t = f.round(Some(4.0));
        reads.extend(per_repo_reads(&t, &f.stand));
        rounds += 1;
    }
    assert!(advanced, "the gauge moved while the pass was open");
    assert_eq!(f.progress(), Some(0.0), "reset at the finish");
    assert_eq!(f.over_budget(), None, "the bound fits");
    let swept = f.last_sweep().expect("a sweep");
    assert!(swept > first, "the pass finished within {rounds} rounds");
    assert!(
        swept >= before && swept <= after,
        "last_repo_sweep is the pass start ({swept:?} not in {before:?}..{after:?})"
    );
    // Every acme repo was read on its own exactly once in the pass.
    reads.sort();
    let mut want: Vec<String> = f.stand.ws[0].iter().map(|r| r.name.clone()).collect();
    want.sort();
    assert_eq!(reads, want);
    // And the snapshots grant what the host grants.
    let mut all: Vec<String> = f
        .stand
        .ws
        .iter()
        .flatten()
        .map(|r| r.name.clone())
        .collect();
    all.sort();
    assert_eq!(f.readable(), all);
}

/// Item 19 (R111 review L1): workspaces share one bucket, and a large
/// workspace 0 must not starve a small workspace 1. acme (index 0) alone
/// exceeds a round's budget; beta (3 repos, 5 bulk calls) alone fits.
/// beta is reached by the second round of the pass. Red on R111: every
/// round starts at workspace 0, is stopped there, and beta is never asked.
/// Mutations: "start every round at workspace 0"; "break ties by index".
#[test]
fn every_workspace_advances_in_a_pass() {
    let _log = log_sink::shared();
    let mut f = Fx::new(Stand::new(10, 3));
    f.setup();
    let beta: Vec<Repo> = f.stand.ws[1].clone();
    let old: Vec<UnixMillis> = beta.iter().map(|r| f.as_of(r)).collect();
    // A new listing, so a new read of beta can carry newer evidence.
    std::thread::sleep(Duration::from_millis(5));
    f.list();
    let t1 = f.round(Some(5.0));
    assert_eq!(bulk_calls(&t1, 1), 0, "round 1: acme first, stopped there");
    let t2 = f.round(Some(5.0));
    assert_eq!(bulk_calls(&t2, 1), 5, "round 2: beta first, whole");
    for (r, o) in beta.iter().zip(old) {
        assert!(f.as_of(r) > o, "{} committed in round 2", r.name);
    }
}

/// Item 11 and item 23's first case: mode R reads the oldest evidence
/// first, and a restart mid-pass resumes the pass (its sweep id) instead
/// of reading the workspace again from the start.
///
/// After the first pass, acme0..acme5 are re-read on their own (targeted:
/// newer evidence), so acme6..acme9 are the oldest. Mutations: "order by
/// name" (would read acme0..acme3 first); "new pass at restart" (would
/// read acme6..acme9 again, still the oldest).
#[test]
fn mode_r_goes_oldest_first_and_resumes_after_a_restart() {
    let _log = log_sink::shared();
    let mut f = Fx::new(Stand::new(10, 0));
    f.setup();
    let first = f.last_sweep().unwrap();
    let now = UnixMillis::now();
    for i in 0..6 {
        let k = key(&f.repo(0, i));
        f.store
            .set_repo_state(&k, RepoState::Unsynced, "t", now)
            .unwrap();
        f.store
            .set_repo_state(&k, RepoState::Active, "t", now)
            .unwrap();
    }
    f.quiet_round();
    assert!(f.as_of(&f.repo(0, 0)) > f.as_of(&f.repo(0, 9)));
    // A listing after those reads, so mode R may commit newer evidence.
    std::thread::sleep(Duration::from_millis(5));
    f.list();
    let before = UnixMillis::now();
    f.round(Some(4.0)); // the pass begins; acme's bulk sweep is stopped
    let after = UnixMillis::now();
    let t = f.round(Some(4.0));
    assert_eq!(
        per_repo_reads(&t, &f.stand),
        names(&["acme6", "acme7", "acme8", "acme9"]),
        "oldest evidence first"
    );
    // A restart (the listing runs first in the sync loop; a round on the
    // default budget runs the new process's credential checks).
    f.restart("");
    f.list();
    f.quiet_round();
    // 6: the new process's first sweep also sizes each workspace (R119,
    // one call each).
    let t = f.round(Some(6.0));
    assert_eq!(
        per_repo_reads(&t, &f.stand),
        names(&["acme0", "acme1", "acme2", "acme3"]),
        "the pass resumed: what it read before the restart is not read again"
    );
    let mut rounds = 0;
    while f.last_sweep() == Some(first) && rounds < 6 {
        f.round(Some(4.0));
        rounds += 1;
    }
    let swept = f.last_sweep().unwrap();
    assert!(
        swept >= before && swept <= after,
        "the resumed pass finishes with its own start"
    );
}

/// Item 14: a restart with nothing usable to resume (here, the unfinished
/// pass is older than `max_staleness`) begins a new pass. Nothing is
/// finished until that pass is whole, and what the abandoned pass
/// committed keeps its own `as_of`. Mutation: "resume any unfinished
/// sweep".
#[test]
fn a_restart_with_nothing_to_resume_finishes_nothing() {
    let _log = log_sink::shared();
    let short = "max_staleness_s = 1";
    let mut f = Fx::with(Stand::new(10, 0), short);
    f.setup();
    let first = f.last_sweep().unwrap();
    let trigger = f.trigger();
    f.round(Some(4.0)); // bulk stopped: the pass begins
    let t = f.round(Some(4.0));
    let read = per_repo_reads(&t, &f.stand);
    assert_eq!(read.len(), 4);
    let kept: Vec<(Repo, UnixMillis)> = f.stand.ws[0][..4]
        .iter()
        .map(|r| (r.clone(), f.as_of(r)))
        .collect();
    std::thread::sleep(Duration::from_millis(1100));
    f.restart(short);
    f.list();
    f.quiet_round();
    let before = UnixMillis::now();
    // A new pass: acme's bulk sweep is tried (and stopped) again (6: two
    // calls size the workspaces first, R119).
    let t = f.round(Some(6.0));
    assert_eq!(bulk_calls(&t, 0), 4, "a new pass, from its bulk sweep");
    assert_eq!(f.last_sweep(), Some(first));
    // Review HIGH-1: a pass row opened at a restart is no evidence that
    // the sync is healthy; the host trigger stays where the last finished
    // pass left it.
    assert_eq!(f.trigger(), trigger, "the host trigger does not reset");
    for (r, at) in &kept {
        assert_eq!(f.as_of(r), *at, "{} keeps its evidence", r.name);
    }
    let mut rounds = 0;
    while f.last_sweep() == Some(first) && rounds < 8 {
        f.round(Some(4.0));
        rounds += 1;
    }
    assert!(
        f.last_sweep().unwrap() >= before,
        "the new pass's own start"
    );
}

/// A restore while the machine's clock is behind the backup's sweeps: the
/// backup's unfinished pass is not resumed. Its repositories are pending
/// (the reset forgot their permissions), so counting them as settled would
/// leave all but the `BBC_TARGETED_MAX` a round reads on their own hidden
/// from everyone; they are read anew, and everything is readable when the
/// first pass after the restore finishes.
#[test]
fn a_restore_does_not_resume_the_backups_pass_with_the_clock_behind() {
    let _log = log_sink::shared();
    let mut f = Fx::new(Stand::new(40, 0));
    f.setup();
    f.round(Some(4.0)); // the pass begins; acme's bulk sweep is stopped
    let t = f.round(Some(36.0));
    let settled = per_repo_reads(&t, &f.stand).len();
    assert!(settled > lanternfish_daemon::bbc::BBC_TARGETED_MAX);
    let ahead = Duration::from_secs(3600).as_millis() as i64;
    let sweeps = rusqlite::Connection::open(&f.store_path)
        .unwrap()
        .execute(
            "UPDATE sweep SET started_at = started_at + ?1,
                              finished_at = finished_at + ?1",
            [ahead],
        )
        .unwrap();
    lanternfish_scm::store::mark_restore_pending(
        &f.store_path,
        UnixMillis(UnixMillis::now().0 + ahead),
    )
    .unwrap();
    f.store = Store::open(&f.store_path).unwrap();
    assert!(f.store.reset_on_open().is_some());
    assert_eq!(f.readable(), names(&[]));

    f.restart("");
    f.list();
    f.round(None); // room for a whole pass
    let mut all: Vec<String> = f.stand.ws[0].iter().map(|r| r.name.clone()).collect();
    all.sort();
    assert_eq!(f.readable(), all, "every repository was read anew");
    assert_eq!(sweep_rows(&f).len(), sweeps + 1, "a new pass");
    let kept = f.last_sweep().expect("the new pass finished");
    assert!(kept <= UnixMillis::now(), "its start, not the backup's");
}

/// Item 15: a grant revoked after its repo's commit in pass k is served,
/// dated, until pass k+1 reaches that repo, and gone once it does.
#[test]
fn a_revocation_is_served_until_the_next_pass_reaches_the_repository() {
    let _log = log_sink::shared();
    let mut f = Fx::new(Stand::new(10, 0));
    f.setup();
    f.round(Some(4.0)); // bulk stopped: acme is read in mode R from now
    let mut rounds = 0;
    let first = f.last_sweep();
    while f.last_sweep() == first && rounds < 8 {
        f.round(Some(4.0));
        rounds += 1;
    }
    assert!(f.last_sweep() > first, "pass k finished");
    // alice loses acme9 on the host; a new listing so reads may advance.
    f.stand.ws[0][9].readers.clear();
    std::thread::sleep(Duration::from_millis(5));
    f.list();
    f.round(Some(4.0)); // pass k+1: acme0..acme3
    assert!(f.readable().contains(&"acme9".to_string()), "still served");
    f.round(Some(4.0)); // acme4..acme7
    assert!(f.readable().contains(&"acme9".to_string()), "still served");
    let t = f.round(Some(4.0)); // acme8, acme9
    assert!(per_repo_reads(&t, &f.stand).contains(&"acme9".to_string()));
    assert!(!f.readable().contains(&"acme9".to_string()), "gone");
}

/// Item 27 (M7): one repo whose read fails (404) every time does not keep
/// the pass from finishing; it commits nothing, and its grants age out on
/// their own clock. A host whose every read fails finishes nothing.
/// Mutation: "every repository must commit".
#[test]
fn a_repository_whose_read_fails_does_not_block_the_pass() {
    let _log = log_sink::shared();
    let mut f = Fx::new(Stand::new(6, 1));
    f.setup();
    let first = f.last_sweep().unwrap();
    let bad = f.repo(0, 2);
    let bad_as_of = f.as_of(&bad);
    f.stand.status.insert(bad.uuid.clone(), 404);
    f.round(Some(4.0)); // bulk stopped
    // A new listing, so the others' reads carry newer evidence.
    std::thread::sleep(Duration::from_millis(5));
    f.list();
    let mut rounds = 0;
    while f.last_sweep() == Some(first) && rounds < 6 {
        f.round(Some(4.0));
        rounds += 1;
    }
    assert!(f.last_sweep() > Some(first), "the pass finished over it");
    assert_eq!(f.as_of(&bad), bad_as_of, "nothing committed for it");
    // Its grant ages out on its own clock (4 h here), the others do not.
    let late = UnixMillis(bad_as_of.0 + 4 * 3_600_000 + 1);
    let r = f.readable_at(late);
    assert!(!r.contains(&bad.name), "{r:?}");
    assert!(r.contains(&"acme0".to_string()), "{r:?}");

    // Every read fails: no pass finishes.
    let mut f = Fx::new(Stand::new(4, 0));
    f.setup();
    let first = f.last_sweep().unwrap();
    for r in f.stand.ws[0].clone() {
        f.stand.status.insert(r.uuid.clone(), 404);
    }
    f.round(Some(3.0)); // bulk stopped (4 repos: 7 calls)
    for _ in 0..4 {
        f.round(Some(3.0));
    }
    assert_eq!(f.last_sweep(), Some(first), "a host whose every read fails");
}

/// Item 29 (L3): a repo moved out of the workspace and read through its
/// old one. A 404 commits nothing; a 200 with no rows commits only the
/// fail-closed, incomplete `empty_effective` snapshot (no grant).
#[test]
fn a_moved_repository_read_through_its_old_workspace_commits_nothing_but_empty_effective() {
    let _log = log_sink::shared();
    let mut f = Fx::new(Stand::new(4, 0));
    f.setup();
    let moved = f.repo(0, 1);
    let empty = f.repo(0, 3);
    let before = f.as_of(&moved);
    f.stand.status.insert(moved.uuid.clone(), 404);
    f.round(Some(3.0)); // bulk stopped
    std::thread::sleep(Duration::from_millis(5));
    f.list();
    // No rows at all for `empty`, not even the admin's.
    f.stand.empty.insert(empty.uuid.clone());
    for _ in 0..3 {
        f.round(Some(3.0));
    }
    assert_eq!(f.as_of(&moved), before, "a 404 commits nothing");
    let snap = f
        .store
        .current_snapshot(&SnapshotScope::Repo { repo: key(&empty) })
        .unwrap()
        .unwrap();
    assert!(snap.grants.is_empty(), "{:?}", snap.grants);
    assert!(!snap.complete);
    assert!(
        snap.lossy
            .iter()
            .any(|l| format!("{l:?}").contains("empty_effective")),
        "{:?}",
        snap.lossy
    );
    assert!(!f.readable().contains(&empty.name));
}

/// Item 31 (L2): a live repo with no listing row (here: missed by the last
/// listing, so not `gone` yet) is never read in mode R, and the pass waits
/// for the inventory: it finishes once the repo is gone (missed twice).
/// Mutation: "read it" (an unmatched request: there is no row to read it
/// by).
#[test]
fn mode_r_skips_repositories_without_visibility() {
    let _log = log_sink::shared();
    let mut f = Fx::new(Stand::new(5, 1));
    f.setup();
    let first = f.last_sweep().unwrap();
    f.round(Some(4.0)); // bulk stopped: acme in mode R
    let dropped = f.stand.ws[0].pop().unwrap();
    f.restart("");
    f.list();
    f.quiet_round();
    let mut reads = Vec::new();
    for _ in 0..5 {
        let t = f.round(Some(4.0));
        reads.extend(per_repo_reads(&t, &f.stand));
    }
    assert!(!reads.contains(&dropped.name), "{reads:?}");
    assert_eq!(
        f.last_sweep(),
        Some(first),
        "the pass waits for the listing"
    );
    f.list(); // missed twice: gone
    let mut rounds = 0;
    while f.last_sweep() == Some(first) && rounds < 4 {
        f.round(Some(4.0));
        rounds += 1;
    }
    assert!(f.last_sweep() > Some(first));
}

/// R115 review M1: a host-level fault in mode R (every per-repo read
/// answers `code` for `fault_rounds` rounds) settles nothing and finishes
/// nothing: the pass stays open, and once the host answers again it
/// finishes with its own start. Six acme repos, two reads a round: two
/// rounds commit four, then the fault meets the last two.
fn a_host_fault_holds_the_pass_open(code: u16, fault_rounds: usize) {
    let mut f = Fx::new(Stand::new(6, 0));
    f.setup();
    let first = f.last_sweep().unwrap();
    // A new listing, so mode R's reads carry newer evidence.
    std::thread::sleep(Duration::from_millis(5));
    f.list();
    let before = UnixMillis::now();
    f.round(Some(2.0)); // the pass begins; acme's bulk sweep is stopped
    let after = UnixMillis::now();
    let mut read = Vec::new();
    for _ in 0..2 {
        read.extend(per_repo_reads(&f.round(Some(2.0)), &f.stand));
    }
    assert_eq!(read.len(), 4, "{code}: two rounds read four: {read:?}");
    assert_eq!(f.last_sweep(), Some(first));
    let good = f.stand.status.clone();
    for r in f.stand.ws[0].clone() {
        f.stand.status.insert(r.uuid.clone(), code);
    }
    for i in 0..fault_rounds {
        f.round(Some(2.0));
        assert_eq!(
            f.last_sweep(),
            Some(first),
            "{code}: fault round {}: the pass must not finish over a host fault",
            i + 1
        );
    }
    // The host answers again: the remaining repos are read, and the pass
    // finishes with its own start.
    f.stand.status = good;
    std::thread::sleep(Duration::from_millis(5));
    f.list();
    let mut rounds = 0;
    while f.last_sweep() == Some(first) && rounds < 4 {
        f.round(Some(2.0));
        rounds += 1;
    }
    let swept = f.last_sweep().unwrap();
    assert!(
        swept >= before && swept <= after,
        "{code}: the pass that was held open finishes with its own start \
         ({swept:?} not in {before:?}..{after:?})"
    );
    let mut all: Vec<String> = f.stand.ws[0].iter().map(|r| r.name.clone()).collect();
    all.sort();
    assert_eq!(f.readable(), all, "{code}");
}

/// M1: a 5xx outage over two rounds (two `Transient` attempts each, which
/// R115 (b) settled as per-repo failures).
#[test]
fn a_5xx_outage_does_not_finish_the_pass() {
    let _log = log_sink::shared();
    a_host_fault_holds_the_pass_open(503, 2);
}

/// M1: a BBC 410 window (`PlatformRetired`, settled at once as the
/// repo's own error in R115 (b)). Two fault rounds: on (b) the pass
/// finished in the second one, so a red run with one fault round passed.
#[test]
fn a_410_window_does_not_finish_the_pass() {
    let _log = log_sink::shared();
    a_host_fault_holds_the_pass_open(410, 2);
}

/// M1': the per-repo endpoint answers 404 everywhere (removed or broken
/// without a retirement flag: `ResourceGone`, not `PlatformRetired`).
#[test]
fn a_mass_404_does_not_finish_the_pass() {
    let _log = log_sink::shared();
    a_host_fault_holds_the_pass_open(404, 2);
}

/// M1': an edge answers every read with a 200 HTML page (a `Protocol`
/// error, as is a status `classify` does not name).
#[test]
fn a_mass_non_json_answer_does_not_finish_the_pass() {
    let _log = log_sink::shared();
    a_host_fault_holds_the_pass_open(200, 2);
}

/// M1': an unexpected status (400) on every read, also `Protocol`.
#[test]
fn a_mass_400_does_not_finish_the_pass() {
    let _log = log_sink::shared();
    a_host_fault_holds_the_pass_open(400, 2);
}

/// M1: the perms account lost admin on the workspace: every read in it
/// answers 403 (fail closed: the repos go `unsynced`), and the pass stays
/// open, as the bulk path's does.
#[test]
fn a_whole_workspace_403_does_not_finish_the_pass() {
    let _log = log_sink::shared();
    a_host_fault_holds_the_pass_open(403, 2);
}

/// L-d (review 3): a repo's own error or 403 settles as a per-repo
/// failure only when at least as many reads of its workspace answered in
/// that round. A round of three reads where two answer 404 and one
/// answers holds the two open (two fault rounds, as M1's tests use), so
/// the pass does not finish over them; it
/// finishes with its own start once they answer. Red on (d) without the
/// rule ("some read answered", M1'): the round settles both and the pass
/// finishes over a mostly failing workspace.
#[test]
fn a_mostly_failing_workspace_round_settles_nothing() {
    let _log = log_sink::shared();
    let mut f = Fx::new(Stand::new(6, 0));
    f.setup();
    let first = f.last_sweep().unwrap();
    std::thread::sleep(Duration::from_millis(5));
    f.list();
    let before = UnixMillis::now();
    f.round(Some(3.0)); // the pass begins; acme's bulk sweep is stopped
    let after = UnixMillis::now();
    let read = per_repo_reads(&f.round(Some(3.0)), &f.stand);
    assert_eq!(read.len(), 3, "{read:?}");
    let rest: Vec<String> = f.stand.ws[0]
        .iter()
        .filter(|r| !read.contains(&r.name))
        .map(|r| r.uuid.clone())
        .collect();
    assert_eq!(rest.len(), 3);
    let good = f.stand.status.clone();
    for u in &rest[..2] {
        f.stand.status.insert(u.clone(), 404);
    }
    let t = f.round(Some(3.0));
    assert_eq!(per_repo_reads(&t, &f.stand).len(), 3, "the other three");
    // The round's budget is spent before the pass's discovery listing, so
    // a pass that settled them would finish in the next round. In that
    // round every read of the workspace fails, the L-c probe's included
    // ((d) review M-2 (b): held repos settle beside a probe that answered).
    let all: Vec<String> = f.stand.ws[0].iter().map(|r| r.uuid.clone()).collect();
    for u in &all {
        f.stand.status.insert(u.clone(), 404);
    }
    f.round(Some(3.0));
    assert_eq!(
        f.last_sweep(),
        Some(first),
        "one answered, two failed: nothing settles, the pass stays open"
    );
    f.stand.status = good;
    std::thread::sleep(Duration::from_millis(5));
    f.list();
    let mut rounds = 0;
    while f.last_sweep() == Some(first) && rounds < 4 {
        f.round(Some(3.0));
        rounds += 1;
    }
    let swept = f.last_sweep().unwrap();
    assert!(swept >= before && swept <= after, "its own start");
    assert_eq!(f.readable().len(), 6);
}

// ---- R115 step 2 (c): the mass-deny guard, suspect batches and their
// confirmation (§3.5, H1, M3, M5, N2) ---------------------------------------

/// The repos read on their own, each once (a read of several pages asks
/// for page 1 again, R111's re-read).
fn reads_of(t: &ReplayTransport, stand: &Stand) -> Vec<String> {
    let mut v = per_repo_reads(t, stand);
    v.dedup();
    v
}

/// Account uuids other than alice's.
fn others(n: usize) -> Vec<String> {
    (0..n)
        .map(|i| format!("{{f1000000-0000-4000-8000-{i:012}}}"))
        .collect()
}

/// The mass-deny tests' round budget, in calls. It stops acme's bulk
/// sweep (13 calls) and fits three revoked repos a round. R115 (d) raised
/// it from 9: the cost rule prices a read from the repo's committed
/// snapshot (5 rows: 5 calls), not from what the host now holds (3 rows:
/// 3 calls), so at 9 only two reads fit and the round's batch fell under
/// the mass-deny line.
const MASS_BUDGET: f64 = 11.0;

/// `n` acme repos, each read by alice and three others (5 rows: 3 pages
/// of 2, so 5 calls a per-repo read).
fn wide_stand(n: usize) -> Stand {
    let mut readers = vec![alice()];
    readers.extend(others(3));
    let mut st = Stand::new(0, 0);
    st.ws[0] = (0..n).map(|i| repo(0, i, &readers)).collect();
    st
}

/// alice and the first other lose `acme0..acme{k-1}` (2 of 5 grants each:
/// 6 of 15 in a round of three, a mass deny).
fn revoke(f: &mut Fx, k: usize) {
    let o = others(3);
    for r in f.stand.ws[0].iter_mut().take(k) {
        r.readers = vec![o[1].clone(), o[2].clone()];
    }
    std::thread::sleep(Duration::from_millis(5));
    f.list();
}

fn has_alice(f: &Fx, r: &Repo) -> bool {
    f.store
        .current_snapshot(&SnapshotScope::Repo { repo: key(r) })
        .unwrap()
        .unwrap()
        .grants
        .iter()
        .any(|g| g.subject.id_str() == alice())
}

/// The sweep rows, as (suspect, finished).
fn sweep_rows(f: &Fx) -> Vec<(bool, bool)> {
    let cfg = Config::parse(&config_text(f.dir.path(), "")).unwrap();
    let c = rusqlite::Connection::open(cfg.store_path()).unwrap();
    let mut st = c
        .prepare("SELECT suspect, finished_at IS NOT NULL FROM sweep ORDER BY sweep_id")
        .unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Items 21 and 22 (H1, M3, ruling 2): a genuine revocation of 40 % of a
/// workspace's grants is suspect, and alice is suspended at once. The
/// first later re-read agrees: the pending grants stay in the snapshot,
/// still suspended (N2). The keys survive a restart; the second agreeing
/// re-read commits the revocation, advances `as_of`, and the pass
/// finishes with `last_repo_sweep` at its start. The suspect batch had a
/// sweep row of its own, finished and suspect. Red on (b): every re-read
/// trips the guard again and the pass never finishes. Mutations: "count
/// pending keys in the deny count"; "commit the re-read normally"; "keep
/// pending keys in memory".
#[test]
fn a_genuine_mass_revocation_is_confirmed_by_two_agreeing_rereads() {
    let _log = log_sink::shared();
    let mut f = Fx::new(wide_stand(4));
    f.setup();
    let first = f.last_sweep().unwrap();
    let a0 = f.repo(0, 0);
    let as_of0 = f.as_of(&a0);
    revoke(&mut f, 3);
    let before = UnixMillis::now();
    f.round(Some(MASS_BUDGET)); // the pass begins: acme's bulk sweep (13 calls) is stopped
    let after = UnixMillis::now();
    f.round(Some(MASS_BUDGET)); // mode R: acme0..2, a mass deny
    assert_eq!(
        f.readable(),
        ["acme3"],
        "alice suspended at the suspect read"
    );
    assert_eq!(f.last_sweep(), Some(first));
    f.round(Some(MASS_BUDGET)); // the first agreeing re-read
    assert!(
        has_alice(&f, &a0),
        "N2: the pending grant stays in the snapshot"
    );
    assert_eq!(f.readable(), ["acme3"], "N2: and stays suspended");
    assert!(f.as_of(&a0) > as_of0);
    assert_eq!(f.last_sweep(), Some(first), "unresolved: the pass is open");
    f.restart("");
    f.list(); // a new process lists the host before it reads
    let mut rounds = 0;
    while f.last_sweep() == Some(first) && rounds < 8 {
        f.round(Some(MASS_BUDGET));
        rounds += 1;
    }
    assert!(
        !has_alice(&f, &a0),
        "confirmed: the revocation is committed"
    );
    assert_eq!(f.readable(), ["acme3"]);
    let swept = f.last_sweep().expect("a sweep");
    assert!(swept > first, "the pass finished after the confirmation");
    assert!(
        swept >= before && swept <= after,
        "H1: last_repo_sweep is the pass start, untainted by the suspect batch"
    );
    let rows = sweep_rows(&f);
    assert_eq!(
        rows.iter().filter(|(s, _)| *s).count(),
        1,
        "one suspect batch row: {rows:?}"
    );
    assert!(
        rows.iter().all(|(s, fin)| !*s || *fin),
        "the suspect row is finished (N5): {rows:?}"
    );
}

/// Item 22, the re-grant case: the host grants alice again between the
/// suspect read and the re-read. Her key is dropped and her suspension
/// lifts; nothing is destroyed.
#[test]
fn a_regrant_before_confirmation_drops_the_key_and_lifts_the_suspension() {
    let _log = log_sink::shared();
    let mut f = Fx::new(wide_stand(4));
    f.setup();
    revoke(&mut f, 3);
    f.round(Some(MASS_BUDGET)); // bulk stopped
    f.round(Some(MASS_BUDGET)); // suspect
    assert_eq!(f.readable(), ["acme3"]);
    let o = others(3);
    f.stand.ws[0][0].readers = vec![alice(), o[1].clone(), o[2].clone()];
    std::thread::sleep(Duration::from_millis(5));
    f.list();
    f.round(Some(MASS_BUDGET));
    assert_eq!(f.readable(), ["acme0", "acme3"], "re-granted: lifted");
}

/// Item 20: a suspect round's repos do not count toward the pass, are
/// re-read first in the next round, and the pass does not finish until
/// each resolves. Red on (b): the re-reads trip the guard again, so the
/// pass never finishes. Mutation: "suspect repositories count toward the
/// pass" (round 3 would read acme3 first).
#[test]
fn a_suspect_batch_keeps_the_pass_open_until_resolved() {
    let _log = log_sink::shared();
    let mut f = Fx::new(wide_stand(6));
    f.setup();
    let first = f.last_sweep().unwrap();
    revoke(&mut f, 3);
    f.round(Some(MASS_BUDGET)); // bulk stopped
    let t = f.round(Some(MASS_BUDGET)); // acme0..2: suspect
    assert_eq!(reads_of(&t, &f.stand), names(&["acme0", "acme1", "acme2"]));
    let t = f.round(Some(MASS_BUDGET));
    assert_eq!(
        reads_of(&t, &f.stand),
        names(&["acme0", "acme1", "acme2"]),
        "the suspect repos are re-read first"
    );
    assert_eq!(f.last_sweep(), Some(first));
    let mut rounds = 0;
    while f.last_sweep() == Some(first) && rounds < 10 {
        f.round(Some(MASS_BUDGET));
        rounds += 1;
    }
    assert!(f.last_sweep() > Some(first), "resolved, then finished");
    let r = f.readable();
    assert!(!r.contains(&"acme0".to_string()), "{r:?}");
    assert!(r.contains(&"acme3".to_string()), "{r:?}");
}

/// Item 17 (M5): the guard judges a round's whole batch. One repo losing 7
/// of its 31 grants, read in a round with 20 unchanged repos, is not
/// suspect (7 of 71). Passes on (b), which already judged the batch: it
/// pins the rule. Mutation: "assess per repository" (7 is over 20 % of 31
/// and over 5, so it would trip). The workspace-wide case (suspect in each round) is in
/// item 22's test.
#[test]
fn the_mass_deny_guard_sees_each_round_s_batch() {
    let _log = log_sink::shared();
    let mut st = Stand::new(21, 0);
    let mut big = vec![alice()];
    big.extend(others(29));
    st.ws[0][0].readers = big;
    let mut f = Fx::new(st);
    f.setup();
    f.stand.ws[0][0].readers.truncate(23); // 7 others lose it
    std::thread::sleep(Duration::from_millis(5));
    f.list();
    f.round(Some(60.0)); // bulk (71 calls) stopped
    let t = f.round(Some(60.0)); // mode R: every repo in one round
    assert_eq!(reads_of(&t, &f.stand).len(), 21);
    let snap = f
        .store
        .current_snapshot(&SnapshotScope::Repo {
            repo: key(&f.repo(0, 0)),
        })
        .unwrap()
        .unwrap();
    assert_eq!(snap.grants.len(), 24, "committed: not suspect");
}

/// Item 20's second case and L7 ((c) review LOW-5): a suspect repo that
/// does not resolve within `max_staleness` of joining ages out at N6. Its
/// pending keys are dropped (nothing is confirmed: alice's grant is not
/// destroyed, and stays suspended), it settles as a per-repo failure, and
/// the pass finishes. Here the agreeing re-read lands after the bound, so
/// the repo joined more than `max_staleness` ago but its snapshot is
/// fresh. Mutation: "keep the keys at age-out" (red: the keys stay).
#[test]
fn a_suspect_repository_ages_out_at_max_staleness_from_joining() {
    let _log = log_sink::shared();
    let mut f = Fx::new(wide_stand(4));
    f.setup();
    let first = f.last_sweep().unwrap();
    let a0 = f.repo(0, 0);
    revoke(&mut f, 3);
    f.round(Some(MASS_BUDGET)); // bulk stopped
    f.round(Some(MASS_BUDGET)); // acme0..2: suspect, keys pending
    assert!(!f.store.deny_pending(&key(&a0)).unwrap().is_empty());
    f.bbc().max_staleness = Duration::from_secs(1);
    std::thread::sleep(Duration::from_millis(1100));
    f.round(Some(MASS_BUDGET)); // the first agreeing re-read, past the bound
    assert!(
        f.store.deny_pending_repos(f.hs.id()).unwrap().is_empty(),
        "aged out: the keys are dropped"
    );
    assert!(has_alice(&f, &a0), "kept, not confirmed");
    let mut rounds = 0;
    while f.last_sweep() == Some(first) && rounds < 8 {
        f.round(Some(MASS_BUDGET));
        rounds += 1;
    }
    assert!(f.last_sweep() > Some(first), "the pass finished");
    assert!(has_alice(&f, &a0), "never confirmed in this pass");
    assert!(
        !f.readable().contains(&"acme0".to_string()),
        "and never served"
    );
}

/// (d) review LOW-c, the negative step of L7: a suspect repo ages from
/// when it joined, not from its snapshot's `as_of`. Here the snapshot is
/// already past `max_staleness` when the revocation is seen, and the keys
/// are still pending one round after they joined. The snapshots are dated
/// back in the store and the host's bound stays at hours: with a bound of
/// a second, the pass's own bound (its start plus half of that) released
/// the keys whenever three rounds took over 500 ms. Mutation: "age from
/// the snapshot's `as_of`" (red: the keys are dropped at once).
#[test]
fn a_suspect_repository_does_not_age_from_its_snapshot() {
    let _log = log_sink::shared();
    let mut f = Fx::new(wide_stand(4));
    f.setup();
    let a0 = f.repo(0, 0);
    let max = f.bbc().max_staleness;
    f.date_back(2 * max);
    assert!(
        UnixMillis::now().since(f.as_of(&a0)) > max,
        "past the bound"
    );
    revoke(&mut f, 3);
    f.round(Some(MASS_BUDGET)); // bulk stopped
    f.round(Some(MASS_BUDGET)); // acme0..2: suspect, keys pending
    assert!(!f.store.deny_pending(&key(&a0)).unwrap().is_empty());
    f.round(Some(MASS_BUDGET)); // one agreeing re-read, within the bound
    assert!(
        !f.store.deny_pending(&key(&a0)).unwrap().is_empty(),
        "joined a round ago: still pending"
    );
}

/// Alice and `n` more reader accounts: a repo of `n + 2` rows (the sync
/// account's admin row too), ⌈(n + 2) ÷ 2⌉ pages at `pagelen` 2.
fn readers(n: usize) -> Vec<String> {
    std::iter::once(alice()).chain(others(n)).collect()
}

/// The `bbc_perm_repo_over_round` lines held since `log::hold`.
fn over_round_events() -> Vec<Value> {
    lanternfish_daemon::log::take_held()
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["event"] == "bbc_perm_repo_over_round")
        .collect()
}

/// Calls a transport saw on `r`'s own effective listing.
fn calls_on(t: &ReplayTransport, r: &Repo) -> usize {
    let p = format!("/permissions/repositories/{}?", enc(&r.uuid));
    t.log()
        .iter()
        .filter(|q| q.path_and_query.contains(&p))
        .count()
}

/// Mode R on acme after the first (bulk) pass, with a listing newer than
/// its snapshots.
fn mode_r(f: &mut Fx) {
    f.bbc().sweep_per_repo(0);
    std::thread::sleep(Duration::from_millis(5));
    f.list();
}

/// Item 26 (H2), case 1: a 5,000-reader repo (50 pages, 99 calls) among
/// 200 small ones, at ρ = 67 a round on the account's 800 an hour. It is
/// passed over, logged at warn, and reserved: f = 99 ÷ 800, so the others
/// keep ⌊(1 − f) × 67⌋ = 58 calls of every round. Once the free room has
/// settled at its cost (a round with 99 left), it is read through the
/// reservation. Mutations: "no cap" and "oldest first without the cost
/// rule" (the others then read 67 a round, or the big read holds the head
/// and stops every round).
#[test]
fn an_oversized_repository_never_stalls_the_host() {
    let _log = log_sink::alone();
    let mut s = Stand::new(201, 0);
    s.ws[0][0].readers = readers(97);
    let mut f = Fx::new(s);
    f.setup();
    mode_r(&mut f);
    let big = f.repo(0, 0);
    let before = f.as_of(&big);
    lanternfish_daemon::log::hold();
    for round in 0..2 {
        let t = f.round_room(67.0, |_, _| {});
        let reads = per_repo_reads(&t, &f.stand);
        assert_eq!(calls_on(&t, &big), 0, "round {round}: passed over");
        assert_eq!(
            reads.len(),
            58,
            "round {round}: the others keep (1 − f) × ρ: {reads:?}"
        );
    }
    let ev = over_round_events();
    assert_eq!(ev.len(), 1, "logged once, at the reservation: {ev:?}");
    assert_eq!(ev[0]["level"], "warn");
    assert_eq!(ev[0]["cost"], 99);
    assert_eq!(ev[0]["reserved"], true);
    let t = f.round_room(99.0, |_, _| {});
    assert_eq!(calls_on(&t, &big), 99, "read through its reservation");
    assert!(f.as_of(&big) > before, "and committed");
}

/// Item 26, case 2: a repo above the 600-call line (0.75 of 800) is never
/// attempted, is logged at error, and the pass finishes over it.
/// Mutation: "no line" (it is reserved instead, and the pass waits).
#[test]
fn a_repository_above_the_line_is_never_attempted() {
    let _log = log_sink::alone();
    let mut s = Stand::new(4, 0);
    s.ws[0][0].readers = readers(601); // 302 pages: 603 calls
    let mut f = Fx::new(s);
    f.setup();
    let first = f.last_sweep().unwrap();
    mode_r(&mut f);
    let big = f.repo(0, 0);
    lanternfish_daemon::log::hold();
    let t = f.round(None);
    assert_eq!(calls_on(&t, &big), 0, "never attempted");
    assert!(f.last_sweep().unwrap() > first, "the pass finished over it");
    let ev = over_round_events();
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(ev[0]["level"], "error");
    assert_eq!(ev[0]["cause"], "too_large");
    assert_eq!(ev[0]["cost"], 603);
}

/// Item 26, case 3 (N1): a 300-call repo whose known cost is 1 (it grew
/// since its last read). Each stop at least doubles its cost, 68, 136,
/// 272; the two stopped reservations end its turn at error and the pass
/// finishes; the next pass reserves 272, then 544, and reads it.
/// Mutation: "raise cᵢ by one".
#[test]
fn a_stopped_read_at_least_doubles_its_cost() {
    let _log = log_sink::alone();
    let mut s = Stand::new(4, 0);
    s.ws[0][0].readers = vec![alice()];
    let mut f = Fx::new(s);
    f.setup();
    let first = f.last_sweep().unwrap();
    f.stand.ws[0][0].readers = readers(297); // 150 pages: 299 calls
    mode_r(&mut f);
    let big = f.repo(0, 0);
    let before = f.as_of(&big);
    lanternfish_daemon::log::hold();
    let mut sent = Vec::new();
    for room in [67.0, 67.0, 70.0, 67.0, 140.0] {
        // Review M-1: in the last round the hot path is active, so the
        // reserved read takes its 136 and no more of Hot's share.
        let hot = room == 140.0;
        let t = f.round_room(room, |b, now| {
            if hot {
                let c = Cost::one("rest:sync", 1.0);
                assert!(b.try_charge(Tier::Hot, &c, now).unwrap().is_ok());
            }
        });
        sent.push(calls_on(&t, &big));
    }
    assert_eq!(
        sent,
        [67, 0, 70, 0, 136],
        "stopped at the room each time, the reservation at its cost"
    );
    assert!(f.last_sweep().unwrap() > first, "the pass finished over it");
    assert_eq!(f.as_of(&big), before);
    let ev = over_round_events();
    let costs: Vec<(&str, u64)> = ev
        .iter()
        .map(|v| (v["level"].as_str().unwrap(), v["cost"].as_u64().unwrap()))
        .collect();
    assert_eq!(costs, [("warn", 68), ("warn", 136), ("error", 272)]);
    assert_eq!(ev[2]["reserved"], true);
    // Review LOW-b: ρ is the sweep's own room beside the active hot path
    // (139 free, Hot's 239 unused share protected), not the reserved
    // read's view of it.
    assert_eq!(ev[2]["round_room"], 0);
    lanternfish_daemon::log::hold();
    let mut sent = Vec::new();
    for room in [67.0, 280.0, 67.0, 600.0] {
        let t = f.round_room(room, |_, _| {});
        sent.push(calls_on(&t, &big));
    }
    assert_eq!(
        sent,
        [0, 280, 0, 299],
        "the next pass reserves 272, then 544"
    );
    let costs: Vec<u64> = over_round_events()
        .iter()
        .map(|v| v["cost"].as_u64().unwrap())
        .collect();
    assert_eq!(costs, [272, 544]);
    assert!(f.as_of(&big) > before, "read at last");
}

/// Item 26, case 4 (N1): a repo whose boundary re-read fails every time
/// is a per-repo failure after two attempts, at error, and the pass
/// finishes. Mutation: "a refused re-read is not an attempt".
#[test]
fn a_repository_whose_reread_always_fails_ends_its_turn() {
    let _log = log_sink::alone();
    let mut s = Stand::new(4, 0);
    s.ws[0][0].readers = readers(2); // 2 pages
    let mut f = Fx::new(s);
    f.setup();
    let first = f.last_sweep().unwrap();
    mode_r(&mut f);
    let big = f.repo(0, 0);
    let rp = format!(
        "/2.0/workspaces/{}/permissions/repositories/{}?pagelen=2&page=1",
        enc(&Stand::ws_uuid(0)),
        enc(&big.uuid)
    );
    *f.swap.1.lock().unwrap() = Some((rp, 0));
    lanternfish_daemon::log::hold();
    f.round(None);
    assert!(over_round_events().is_empty(), "one failed attempt");
    lanternfish_daemon::log::hold();
    for _ in 0..2 {
        f.round(None);
    }
    let ev = over_round_events();
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(ev[0]["level"], "error");
    assert_eq!(ev[0]["cause"], "reread");
    assert!(f.last_sweep().unwrap() > first, "the pass finished over it");
}

/// Item 26, case 5 (N4): targeted syncs during an open reservation stay
/// under its cap, and the reservation fires beside a tier that asked for
/// budget within `idle_after` (its unused share is not held against the
/// reserved read). Mutations: "cap only the rotation"; "the reserved read
/// yields to the other tiers' shares" (red on the code as built).
#[test]
fn a_reservation_binds_every_spender_and_fires() {
    let _log = log_sink::shared();
    let mut s = Stand::new(141, 0);
    s.ws[0][0].readers = readers(97); // 99 calls
    let mut f = Fx::new(s);
    f.setup();
    mode_r(&mut f);
    let big = f.repo(0, 0);
    let before = f.as_of(&big);
    f.round_room(67.0, |_, _| {});
    // Six repos the next round reads by targeted sync first.
    let now = UnixMillis::now();
    for i in 135..141 {
        let k = key(&f.repo(0, i));
        f.store
            .set_repo_state(&k, RepoState::Unsynced, "t", now)
            .unwrap();
        f.store
            .set_repo_state(&k, RepoState::Active, "t", now)
            .unwrap();
    }
    let t = f.round_room(67.0, |_, _| {});
    let n = t
        .log()
        .iter()
        .filter(|q| q.path_and_query.contains("/permissions/repositories/"))
        .count();
    assert_eq!(n, 58, "every spender stays under (1 − f) × ρ");
    assert_eq!(calls_on(&t, &big), 0);
    // Room settled at its cost, and the hot path asked for budget just
    // before the round.
    let t = f.round_room(120.0, |b, now| {
        let c = Cost::one("rest:sync", 1.0);
        assert!(b.try_charge(Tier::Hot, &c, now).unwrap().is_ok());
    });
    assert_eq!(calls_on(&t, &big), 99, "the reservation fired");
    assert!(f.as_of(&big) > before);
}

/// Item 26, case 5: a reservation that has not fired by its deadline is a
/// failed attempt; the second ends the repo's turn at error, and the pass
/// finishes over it. Mutation: "no deadline".
#[test]
fn a_reservation_past_its_deadline_is_a_failed_attempt() {
    let _log = log_sink::alone();
    let mut s = Stand::new(4, 0);
    s.ws[0][0].readers = readers(97);
    let mut f = Fx::new(s);
    f.setup();
    let first = f.last_sweep().unwrap();
    mode_r(&mut f);
    f.bbc().reserve_deadline = Duration::ZERO;
    lanternfish_daemon::log::hold();
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(2));
        f.round_room(67.0, |_, _| {});
    }
    let ev = over_round_events();
    let got: Vec<(&str, &str)> = ev
        .iter()
        .map(|v| {
            (
                v["level"].as_str().unwrap(),
                v["cause"].as_str().unwrap_or("oversized"),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("warn", "oversized"),
            ("warn", "oversized"),
            ("error", "deadline")
        ]
    );
    assert!(f.last_sweep().unwrap() > first, "the pass finished over it");
}

/// L-a and L-c: a repo whose reads fault on their own (a 503 for it alone)
/// while the rest of its workspace answers. Its first fault heads the
/// round and settles nothing; it then goes after the others (L-a) and its
/// next fault, beside their answers, is a failed attempt; when it is all
/// that is left, a committed repo is read first as a probe (L-c), so the
/// second fault counts too. It ends its turn at error (`host_fault`) and
/// the pass finishes. Mutations: "a faulted repo keeps its place" and "no
/// probe" (each fault is then the round's first read, and the pass never
/// finishes).
#[test]
fn a_repository_that_faults_alone_ends_its_turn() {
    let _log = log_sink::alone();
    let mut f = Fx::new(Stand::new(4, 0));
    f.setup();
    let first = f.last_sweep().unwrap();
    mode_r(&mut f);
    let bad = f.repo(0, 1);
    f.stand.status.insert(bad.uuid.clone(), 503);
    lanternfish_daemon::log::hold();
    let mut finished = None;
    for round in 1..=6 {
        f.round(None);
        if f.last_sweep().unwrap() > first {
            finished = Some(round);
            break;
        }
    }
    let ev = over_round_events();
    assert!(finished.is_some(), "the pass finishes over it: {ev:?}");
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(ev[0]["level"], "error");
    assert_eq!(ev[0]["cause"], "host_fault");
    assert_eq!(ev[0]["repo"], bad.uuid.as_str());
}

/// Review M-2 (b): three repos of four whose 403 persists (the perms
/// account lost admin on just those). Their first round, beside one answer,
/// holds them (L-d); the next round's L-c probe answers, which shows the
/// workspace's endpoint works, so they settle (unreadable) however many
/// they are, and the pass finishes. Mutation: "settle only when answers
/// outnumber failures" (the probe's one answer never covers three, and the
/// pass never finishes).
#[test]
fn held_repositories_settle_when_the_probe_answers() {
    let _log = log_sink::shared();
    let mut f = Fx::new(Stand::new(4, 0));
    f.setup();
    let first = f.last_sweep().unwrap();
    mode_r(&mut f);
    for i in 1..4 {
        let u = f.repo(0, i).uuid.clone();
        f.stand.status.insert(u, 403);
    }
    let mut finished = None;
    for round in 1..=4 {
        f.round(None);
        if f.last_sweep().unwrap() > first {
            finished = Some(round);
            break;
        }
    }
    assert_eq!(
        finished,
        Some(2),
        "held once, then settled beside the probe"
    );
}

/// Review M-2 (a): the L-c probe is priced at its own cost. The oldest
/// committed repo costs 99 calls, more than a round's 67; a repo of its
/// workspace faults alone (503). The probe is the cheapest committed repo
/// that fits, so the fault counts and the pass finishes, and the big repo
/// is never sent a call it cannot finish. Mutation: "the probe is the
/// oldest, priced at 1" (it is stopped at 67 calls every round, learns
/// nothing, and the pass never finishes).
#[test]
fn the_probe_is_the_cheapest_committed_repository_that_fits() {
    let _log = log_sink::shared();
    let mut s = Stand::new(3, 0);
    s.ws[0][0].readers = readers(97); // 99 calls
    let mut f = Fx::new(s);
    f.setup();
    let first = f.last_sweep().unwrap();
    mode_r(&mut f);
    let big = f.repo(0, 0);
    let bad = f.repo(0, 2);
    f.stand.status.insert(bad.uuid.clone(), 503);
    // Round 1 reads the big repo (it fits 200) and the small one, and
    // stops at the fault; the two commit with the same `as_of`.
    let t = f.round_room(200.0, |_, _| {});
    assert_eq!(calls_on(&t, &big), 99, "committed first");
    let mut finished = None;
    for round in 2..=8 {
        let t = f.round_room(67.0, |_, _| {});
        assert_eq!(calls_on(&t, &big), 0, "round {round}: never probed");
        if f.last_sweep().unwrap() > first {
            finished = Some(round);
            break;
        }
    }
    assert!(finished.is_some(), "the pass finishes over the fault");
}

/// (d) re-read LOW-2: a probe the budget stops records its grown cost (no
/// failed attempt), so it is not picked again at a price it cannot meet.
/// The probe is the cheapest committed repo, priced from its snapshot (one
/// page); its ACL then grows to 99 calls, past a round's 67. Its stopped
/// read learns the cost, so the next round probes the other committed
/// repo, which answers, the fault counts, and the pass finishes. Mutation:
/// "a stopped probe records nothing" (the same probe is sent 67 calls every
/// round, and the pass never finishes).
#[test]
fn a_stopped_probe_learns_its_cost() {
    let _log = log_sink::alone();
    let mut s = Stand::new(3, 0);
    s.ws[0][1].readers = readers(1); // 2 calls: priced above acme0
    let mut f = Fx::new(s);
    f.setup();
    let first = f.last_sweep().unwrap();
    mode_r(&mut f);
    let grows = f.repo(0, 0);
    let bad = f.repo(0, 2);
    f.stand.status.insert(bad.uuid.clone(), 503);
    // Round 1 commits acme0 (1 call) and acme1 and stops at the fault.
    f.round_room(200.0, |_, _| {});
    f.stand.ws[0][0].readers = readers(97); // now 99 calls
    lanternfish_daemon::log::hold();
    let mut probed = 0;
    let mut finished = None;
    for round in 2..=8 {
        let t = f.round_room(67.0, |_, _| {});
        if calls_on(&t, &grows) > 0 {
            probed += 1;
        }
        if f.last_sweep().unwrap() > first {
            finished = Some(round);
            break;
        }
    }
    assert_eq!(probed, 1, "stopped once, then priced out");
    assert!(finished.is_some(), "the pass finishes over the fault");
    let ev = over_round_events();
    assert!(
        ev.iter().all(|e| e["repo"] != grows.uuid.as_str()),
        "a stopped probe is no failed attempt: {ev:?}"
    );
}

/// Item 26, the reserved read's place (§3.7: "the reserved read then runs
/// first in the round where it fits"). The oversized repo is in beta, and
/// acme, further behind in the pass, heads the workspace order. In the
/// round where the room has settled at its cost, the reserved read goes
/// first in the round, before acme's reads can spend the allowance
/// (1 − f) × ρ and leave less than its cost. Mutation: "the reserved read
/// keeps its workspace's place" (acme spends 86 of 99 first and the big
/// read is passed over again).
#[test]
fn the_reserved_read_goes_first_in_its_round() {
    let _log = log_sink::alone();
    let mut s = Stand::new(150, 30);
    s.ws[1][0].readers = readers(97); // 99 calls
    let mut f = Fx::new(s);
    f.setup();
    f.bbc().sweep_per_repo(1);
    mode_r(&mut f);
    let big = f.repo(1, 0);
    let before = f.as_of(&big);
    lanternfish_daemon::log::hold();
    for round in 0..2 {
        let t = f.round_room(67.0, |_, _| {});
        assert_eq!(calls_on(&t, &big), 0, "round {round}: passed over");
    }
    let ev = over_round_events();
    assert_eq!(ev.len(), 1, "reserved: {ev:?}");
    let t = f.round_room(99.0, |_, _| {});
    let first = t
        .log()
        .iter()
        .position(|q| q.path_and_query.contains("/permissions/repositories/"))
        .map(|i| t.log()[i].path_and_query.clone());
    assert_eq!(calls_on(&t, &big), 99, "the reservation fired: {first:?}");
    assert!(f.as_of(&big) > before, "and committed");
}

/// (d) re-read LOW-3 (a): within its workspace the reserved repo goes
/// ahead of the suspect re-reads. In the round whose room has settled at
/// cᵢ the others' allowance is 0, so a suspect re-read ahead of the
/// reserved read is refused at the gate and stops the round. Fifteen
/// one-page beta repos lose alice beside the reserved one; the round that
/// opens the reservation reads them as a suspect batch (15 of 45 grants:
/// past the guard's 5 and 20 %), so they are suspect when the reservation
/// fits. Mutation: "suspects ahead of the reserved repo" (the first
/// suspect re-read stops the round and the big read gets 0 calls).
#[test]
fn the_reserved_read_goes_ahead_of_suspect_rereads() {
    let _log = log_sink::alone();
    let mut s = Stand::new(0, 16);
    s.ws[1][0].readers = readers(97); // 99 calls
    let mut f = Fx::new(s);
    f.setup();
    f.bbc().sweep_per_repo(1);
    let big = f.repo(1, 0);
    let before = f.as_of(&big);
    // alice loses beta1..15 (each keeps the admin row and gains one
    // other): one removal in three grants a repo.
    let o = others(1);
    for r in f.stand.ws[1][1..].iter_mut() {
        r.readers = o.clone();
    }
    std::thread::sleep(Duration::from_millis(5));
    f.list();
    lanternfish_daemon::log::hold();
    let t = f.round_room(67.0, |_, _| {});
    assert_eq!(calls_on(&t, &big), 0, "passed over");
    let ev = over_round_events();
    assert_eq!(ev.len(), 1, "reserved: {ev:?}");
    for i in 1..16 {
        let r = f.repo(1, i);
        assert!(
            !f.store.deny_pending(&key(&r)).unwrap().is_empty(),
            "{} is suspect",
            r.name
        );
    }
    let t = f.round_room(99.0, |_, _| {});
    let first = t
        .log()
        .iter()
        .position(|q| q.path_and_query.contains("/permissions/repositories/"))
        .map(|i| t.log()[i].path_and_query.clone());
    assert_eq!(calls_on(&t, &big), 99, "the reservation fired: {first:?}");
    assert!(f.as_of(&big) > before, "and committed");
}

/// Each pending key's agreement count for `r`, by key.
fn agreements(f: &Fx, r: &Repo) -> Vec<i64> {
    let cfg = Config::parse(&config_text(f.dir.path(), "")).unwrap();
    let c = rusqlite::Connection::open(cfg.store_path()).unwrap();
    let mut st = c
        .prepare(
            "SELECT agreements FROM perm_deny_pending WHERE repo_key = ?1 \
             ORDER BY subject_id",
        )
        .unwrap();
    st.query_map([key(r).encode()], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// LOW-2's daemon half: one agreement per round. A suspect repo that is
/// also due a targeted sync (retargeted) in the round that re-reads it is
/// read once, by the sweep: the targeted loop skips a repo the round read
/// (`swept`), so the round adds one agreement and the revocation is not
/// confirmed. A tie of `as_of` counts as an agreement (`last_agreed_as_of`),
/// so this pairing is what keeps one round from confirming. Mutation: "the
/// targeted loop does not skip swept repos" (the targeted read is the
/// second agreement and alice's grant is destroyed in one round).
#[test]
fn a_round_adds_one_agreement_even_with_a_targeted_sync() {
    let _log = log_sink::shared();
    let mut f = Fx::new(wide_stand(4));
    f.setup();
    let a0 = f.repo(0, 0);
    revoke(&mut f, 3);
    f.round(Some(MASS_BUDGET)); // bulk stopped
    f.round(Some(MASS_BUDGET)); // acme0..2: suspect, keys pending
    assert!(!f.store.deny_pending(&key(&a0)).unwrap().is_empty());
    // A targeted sync is due for it in the round that re-reads it (a
    // move's retarget).
    f.bbc().host.retarget([key(&a0)]);
    let t = f.round(None); // the first agreeing re-read
    assert_eq!(agreements(&f, &a0), [1, 1], "one agreement per key");
    assert!(
        has_alice(&f, &a0),
        "one agreement in a round: not confirmed"
    );
    assert!(!f.store.deny_pending(&key(&a0)).unwrap().is_empty());
    assert_eq!(calls_on(&t, &a0), 3, "read once in the round");
}

/// LOW-4 (review 2c): N6 is bounded by the pass as well. A repo that turns
/// suspect late in a pass is released at the pass's start plus
/// `max_staleness` less a margin of one round interval, not only at its
/// own joining plus `max_staleness`, so it does not hold the pass open
/// past the age of the evidence the pass committed first. Mutation: "N6
/// from joining only" (the repo stays suspect and its keys pending).
#[test]
fn a_late_suspect_repository_is_released_by_the_pass_bound() {
    let _log = log_sink::shared();
    let mut f = Fx::new(wide_stand(4));
    f.setup();
    let a0 = f.repo(0, 0);
    revoke(&mut f, 3);
    f.round(Some(MASS_BUDGET)); // the pass begins: bulk stopped
    std::thread::sleep(Duration::from_millis(400));
    f.round(Some(MASS_BUDGET)); // acme0..2: suspect, keys pending
    assert!(!f.store.deny_pending(&key(&a0)).unwrap().is_empty());
    f.bbc().max_staleness = Duration::from_secs(2);
    f.bbc().sweep_every = Duration::from_millis(500);
    // Past the pass bound (start + 2 s − 0.5 s), well short of joining + 2 s.
    std::thread::sleep(Duration::from_millis(1200));
    f.round(Some(MASS_BUDGET));
    assert!(
        f.store.deny_pending_repos(f.hs.id()).unwrap().is_empty(),
        "released by the pass bound: the keys are dropped"
    );
    assert!(has_alice(&f, &a0), "kept, not confirmed");
}

/// The `perm_round_deferred` lines held since `log::hold`, as
/// (level, reason, part).
fn deferred_events() -> Vec<(String, String, String)> {
    lanternfish_daemon::log::take_held()
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["event"] == "perm_round_deferred")
        .map(|v| {
            let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
            (s("level"), s("reason"), s("part"))
        })
        .collect()
}

/// Step (f), §7: `perm_round_deferred reason=budget part=repo_sweep` is
/// normal for a large workspace, so it is info when the pass advanced in
/// that round (it committed repositories), warn otherwise (that half:
/// `a_budget_stop_that_committed_nothing_is_a_warning`). Mutation:
/// "always warn".
#[test]
fn a_budget_stop_that_advanced_the_pass_is_info() {
    let _log = log_sink::alone();
    let mut f = Fx::new(Stand::new(6, 0));
    f.setup();
    mode_r(&mut f);
    lanternfish_daemon::log::hold();
    f.round(Some(2.0));
    let ev = deferred_events();
    assert_eq!(
        ev,
        vec![("info".into(), "budget".into(), "repo_sweep".into())],
        "advanced: {ev:?}"
    );
}

/// The other half (the fixture the last builder dropped): a round that
/// commits nothing before the budget stops it keeps the stop at warn. The
/// one repository was learned at one call; it has grown to five pages,
/// and a room of two stops its read part-way. Mutation: "always info".
#[test]
fn a_budget_stop_that_committed_nothing_is_a_warning() {
    let _log = log_sink::alone();
    let mut s = Stand::new(1, 0);
    s.ws[0][0].readers = vec![alice()];
    let mut f = Fx::new(s);
    f.setup();
    f.stand.ws[0][0].readers = readers(8); // 5 pages
    mode_r(&mut f);
    let big = f.repo(0, 0);
    let before = f.as_of(&big);
    lanternfish_daemon::log::hold();
    let t = f.round_room(2.0, |_, _| {});
    assert!(calls_on(&t, &big) > 0, "the read was started");
    assert_eq!(f.as_of(&big), before, "nothing was committed");
    let ev = deferred_events();
    assert_eq!(
        ev,
        vec![("warn".into(), "budget".into(), "repo_sweep".into())],
        "committed nothing: {ev:?}"
    );
}

/// The `name` lines held since `log::hold`.
fn events(name: &str) -> Vec<Value> {
    lanternfish_daemon::log::take_held()
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["event"] == name)
        .collect()
}

/// Item 16 while a pass runs (review LOW-1): the bound is also checked at
/// each round that leaves the pass open, from the time the pass has run so
/// far (E + I + W + L): once it is over `max_staleness`, the gauge is
/// raised and `bbc_sweep_pass_over_staleness` (`checked: running`) is
/// logged once per pass, before the pass finishes. Red before the fix: no
/// `running` line. Mutations: "warn every round"; "clear the gauge".
#[test]
fn a_running_pass_over_the_bound_warns_once() {
    let _log = log_sink::alone();
    // "all within" leaves an hour of margin (re-read NIT-B): the running
    // bound counts wall time, so a slow machine must not trip it.
    for (case, below, over) in [
        ("+ L beyond", 1_499, true),
        ("all within", 1_500 + 3_600, false),
    ] {
        let mut f = Fx::new(Stand::new(10, 1));
        f.setup();
        let max = f.bbc().max_staleness;
        let interval = max - Duration::from_secs(below);
        f.bbc().sweep_every = interval;
        let first = f.last_sweep().unwrap();
        lanternfish_daemon::log::hold();
        let mut open_rounds = 0;
        while f.last_sweep() == Some(first) && open_rounds < 12 {
            f.round(Some(4.0));
            if f.last_sweep() == Some(first) {
                open_rounds += 1;
                let gauge = f.over_budget();
                if over {
                    assert!(
                        gauge.is_some_and(|b| b > max.as_secs()),
                        "{case}: raised while open: {gauge:?}"
                    );
                } else {
                    assert_eq!(gauge, None, "{case}: the bound fits");
                }
            }
        }
        assert!(open_rounds >= 2, "{case}: the pass spanned rounds");
        assert!(f.last_sweep() > Some(first), "{case}: a pass finished");
        let running: Vec<Value> = events("bbc_sweep_pass_over_staleness")
            .into_iter()
            .filter(|v| v["checked"] == "running")
            .collect();
        assert_eq!(running.len(), usize::from(over), "{case}: {running:?}");
        if over {
            assert_eq!(running[0]["level"], "warn", "{case}");
            assert_eq!(running[0]["max_staleness_s"], max.as_secs(), "{case}");
        }
        assert_eq!(f.bbc().max_staleness, max, "{case}: never raised");
    }
}

/// Item 16 (M1, ruling 1; §4, §7): when the corrected bound D + I + W + L
/// (D the last pass's measured duration, I the round interval, W 600 s,
/// L 900 s) exceeds `max_staleness`, `bbc_sweep_pass_over_staleness` is
/// logged after the pass and at start, `lf_bbc_sweep_over_budget` reads 1,
/// the stale repositories are refused (fail closed), and `max_staleness`
/// is unchanged. D is 0 for a pass under a second, and on a slow machine
/// at most the seconds the round took; one case has D + I + W within the
/// bound but D + I + W + L beyond it, and still warns. Mutation: "warn from D + I + W".
#[test]
fn a_pass_over_the_bound_refuses_the_oldest_and_warns() {
    let _log = log_sink::alone();
    for (case, below, over) in [("+ L beyond", 1_499, true), ("all within", 1_560, false)] {
        let mut f = Fx::new(Stand::new(3, 1));
        f.setup();
        // The host's own bound, from the config (not raised below).
        let max = f.bbc().max_staleness;
        let interval = max - Duration::from_secs(below);
        f.bbc().sweep_every = interval;
        let first = f.last_sweep().unwrap();
        std::thread::sleep(Duration::from_millis(5));
        lanternfish_daemon::log::hold();
        let before = UnixMillis::now();
        f.round(None);
        let took = UnixMillis::now().since(before).as_secs();
        assert!(f.last_sweep() > Some(first), "{case}: a pass finished");
        let ev = events("bbc_sweep_pass_over_staleness");
        let bound = interval.as_secs() + 1_500;
        if over {
            assert_eq!(ev.len(), 1, "{case}: {ev:?}");
            assert_eq!(ev[0]["level"], "warn", "{case}");
            let said = ev[0]["bound_s"].as_u64().unwrap();
            assert!(
                (bound..=bound + took).contains(&said),
                "{case}: {said} is not {bound} plus at most {took}"
            );
            assert_eq!(ev[0]["max_staleness_s"], max.as_secs(), "{case}");
            assert_eq!(ev[0]["checked"], "pass", "{case}");
            assert_eq!(f.over_budget(), Some(said), "{case}: the gauge");
        } else {
            assert!(ev.is_empty(), "{case}: {ev:?}");
            assert_eq!(f.over_budget(), None, "{case}: the gauge");
        }
        // The daemon never raises the bound (ruling 1), and evidence past
        // it is refused, whatever the warning says.
        assert_eq!(f.bbc().max_staleness, max, "{case}");
        let late = UnixMillis(UnixMillis::now().0 + max.as_millis() as i64 + 1_000);
        assert!(f.readable_at(late).is_empty(), "{case}: fail closed");

        // At start: a restart checks the bound from the last pass the
        // store holds, before its first round reads anything.
        f.restart("");
        f.bbc().sweep_every = interval;
        lanternfish_daemon::log::hold();
        f.round(None);
        let at_start: Vec<Value> = events("bbc_sweep_pass_over_staleness")
            .into_iter()
            .filter(|v| v["checked"] == "start")
            .collect();
        assert_eq!(at_start.len(), usize::from(over), "{case}: {at_start:?}");
    }
}

/// R74 Track A F9: a `max_staleness_s` at or below the bound's fixed
/// floor (I + W + L) can never be met, whatever the workspace's size. The
/// warning says so and names the floor, not "a workspace of this size",
/// which pointed a 3-repo stand at the supported scope.
#[test]
fn a_staleness_below_the_bound_floor_is_named_as_such() {
    let _log = log_sink::alone();
    let mut f = Fx::new(Stand::new(3, 1));
    f.setup();
    let max = f.bbc().max_staleness;
    // The floor is max + 100 s: no pass, however short, fits.
    let interval = max + Duration::from_secs(100) - Duration::from_secs(1_500);
    f.bbc().sweep_every = interval;
    std::thread::sleep(Duration::from_millis(5));
    lanternfish_daemon::log::hold();
    f.round(None);
    let ev = events("bbc_sweep_pass_over_staleness");
    assert_eq!(ev.len(), 1, "{ev:?}");
    let floor = interval.as_secs() + 1_500;
    let action = ev[0]["action"].as_str().unwrap();
    assert!(
        action.contains(&format!(
            "max_staleness_s ({} s) is at or below the bound's fixed floor of {floor} s",
            max.as_secs()
        )),
        "{action}"
    );
    assert!(action.contains("no workspace size fits"), "{action}");
    assert!(!action.contains("a workspace of this size"), "{action}");
    assert_eq!(ev[0]["floor_s"], floor, "{ev:?}");
}

/// Step 3, LOW-A (re-read of step (f)): the start check of item 16's
/// bound is advisory, so a store that cannot answer `perm_freshness`
/// does not stop a pass from beginning. The round warns
/// (`bbc_pass_bound_unchecked`) and goes on; nothing is marked checked,
/// so the check runs again at the next pass, unless a pass this process
/// finished has judged the bound since (R151, NIT-1): then neither the
/// warning nor the start check is repeated, and once the read answers,
/// a restart makes the start check once (`checked: start`). The fault is a `host` row whose id is
/// not a valid host id, written beside the store: `perm_freshness`
/// decodes every host row, so it fails at every call while the row is
/// there. Red before the fix: `perm_round` returns the store error at
/// every round and no pass begins.
#[test]
fn a_store_fault_at_the_start_check_does_not_block_the_pass() {
    let _log = log_sink::alone();
    let mut f = Fx::new(Stand::new(3, 1));
    f.setup();
    let max = f.bbc().max_staleness;
    // Over the bound at start: the check, once made, warns.
    let interval = max - Duration::from_secs(1_499);
    f.restart("");
    f.bbc().sweep_every = interval;
    // A restart's pass waits for the inventory's listing (L2).
    f.list();
    let cfg = Config::parse(&config_text(f.dir.path(), "")).unwrap();
    let c = rusqlite::Connection::open(cfg.store_path()).unwrap();
    c.execute(
        "INSERT INTO host (host_id, kind, base_url, caps_json) \
         VALUES ('NOT A HOST', 'bbc', 'https://x.example.test', '{}')",
        [],
    )
    .unwrap();
    let finished = |f: &Fx| sweep_rows(f).iter().filter(|(_, done)| *done).count();
    for i in 1..=2 {
        let before = finished(&f);
        lanternfish_daemon::log::hold();
        let t = f.serve();
        let mut b = f.budget(None);
        let r = lanternfish_daemon::engine::perm_round(
            &mut f.store,
            &f.hs,
            true,
            false,
            &mut b,
            &std::sync::atomic::AtomicBool::new(false),
        );
        assert!(r.is_ok(), "round {i}: the pass is not blocked: {r:?}");
        assert!(t.misses().is_empty(), "unmatched: {:?}", t.misses());
        let held = lanternfish_daemon::log::take_held();
        let named = |name: &str| -> Vec<Value> {
            held.iter()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .filter(|v| v["event"] == name)
                .collect()
        };
        // Round 1 cannot make the start check and says so. Its finished
        // pass judges the bound (`checked: pass`), which supersedes the
        // start check for this process (R151, NIT-1): round 2 does not
        // try it again.
        let unchecked = named("bbc_pass_bound_unchecked");
        assert_eq!(
            unchecked.len(),
            usize::from(i == 1),
            "round {i}: {unchecked:?}"
        );
        if i == 1 {
            assert_eq!(unchecked[0]["level"], "warn", "round {i}");
        }
        let checked = |how: &str| -> Vec<Value> {
            named("bbc_sweep_pass_over_staleness")
                .into_iter()
                .filter(|v| v["checked"] == how)
                .collect()
        };
        let start = checked("start");
        assert!(start.is_empty(), "round {i}: not checked: {start:?}");
        let pass = checked("pass");
        assert_eq!(
            pass.len(),
            1,
            "round {i}: the finished pass is judged: {pass:?}"
        );
        assert!(finished(&f) > before, "round {i}: a pass ran and finished");
    }
    // The store answers again. The passes this process finished already
    // judged the bound (`checked: pass`), so the start check is not made
    // about them again (R151, review NIT-1).
    c.execute("DELETE FROM host WHERE host_id = 'NOT A HOST'", [])
        .unwrap();
    let start_lines = || -> Vec<Value> {
        events("bbc_sweep_pass_over_staleness")
            .into_iter()
            .filter(|v| v["checked"] == "start")
            .collect()
    };
    lanternfish_daemon::log::hold();
    f.round(None);
    let start = start_lines();
    assert!(
        start.is_empty(),
        "already judged by this process: {start:?}"
    );
    // A restart has judged nothing: its first pass makes the check, once.
    f.restart("");
    f.bbc().sweep_every = interval;
    f.list();
    lanternfish_daemon::log::hold();
    f.round(None);
    let start = start_lines();
    assert_eq!(start.len(), 1, "checked after a restart: {start:?}");
}

/// `discovery_hints` lines held since `log::hold` from the sweep's own
/// hints (`source: perm_sweep`).
fn sweep_hint_events() -> Vec<Value> {
    events("discovery_hints")
        .into_iter()
        .filter(|v| v["source"] == "perm_sweep")
        .collect()
}

/// Item 18 (R87, S3): hints seen during an unfinished pass are not
/// counted in `lf_bbc_discovery_hints` (`BbcStatus::discovery_hints`); the
/// pass's own hints are reported when it finishes. Mode R's discovery
/// listing produces them: acme (one repository, plus one the inventory
/// does not list) is listed while beta's six reads keep the pass open, so
/// the hint is known rounds before the finish. Mutations: "report every
/// round" (the gauge moves while the pass is open); "mode R without the
/// listing" (no hint at the finish).
#[test]
fn discovery_hints_only_from_a_finished_pass() {
    let _log = log_sink::alone();
    let mut f = Fx::new(Stand::new(1, 6));
    f.setup();
    f.bbc().sweep_per_repo(0);
    f.bbc().sweep_per_repo(1);
    std::thread::sleep(Duration::from_millis(5));
    f.list();
    let first = f.last_sweep().unwrap();
    let before = f.bbc().status.lock().unwrap().discovery_hints;
    assert_eq!(before, Some(0), "the first pass found no hint");
    // A repository only the perms account sees.
    let mut extra = repo(0, 9, &[alice()]);
    extra.name = "acme-unlisted".into();
    f.stand.inv_hidden.insert(extra.uuid.clone());
    f.stand.ws[0].push(extra);
    let acme_listing = format!(
        "/2.0/repositories/{}?pagelen=2&sort=created_on",
        enc(&Stand::ws_uuid(0))
    );
    let mut listed_open = false;
    let mut rounds = 0;
    while f.last_sweep() == Some(first) && rounds < 12 {
        lanternfish_daemon::log::hold();
        let t = f.round(Some(3.0));
        rounds += 1;
        let held = sweep_hint_events();
        if f.last_sweep() == Some(first) {
            listed_open |= t
                .log()
                .iter()
                .any(|r| r.path_and_query.starts_with(&acme_listing));
            assert_eq!(
                f.bbc().status.lock().unwrap().discovery_hints,
                before,
                "round {rounds}: the gauge moved while the pass was open"
            );
            assert!(held.is_empty(), "round {rounds}: {held:?}");
        } else {
            assert_eq!(
                f.bbc().status.lock().unwrap().discovery_hints,
                Some(1),
                "the finished pass reports its hint"
            );
            assert_eq!(held.len(), 1, "{held:?}");
            assert_eq!(held[0]["repos"], 1);
        }
    }
    assert!(f.last_sweep() > Some(first), "the pass finished");
    assert!(rounds >= 2, "the pass spanned rounds");
    assert!(listed_open, "acme was listed while the pass was open");
}

// ---- R154 review (MEDIUM-1, MEDIUM-2, LOW-1): mode R discovery listings
// and the host-wide undiscovered flag ---------------------------------------

const UNDISCOVERED: &str = "repositories the permission account lists are not indexed";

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
    /// The disclosure `p`'s answer carries now, through the serve role's
    /// own visibility over this store (`""`: complete).
    fn hint(&self, p: &str) -> String {
        use lanternfish_server::visibility::Visibility as _;
        let v = lanternfish_daemon::visibility::SyncedVisibility::new(
            Arc::new(lanternfish_daemon::perms::StorePermSource::open(&self.store_path).unwrap()),
            Arc::new(lanternfish_server::clock::ManualClock::new(
                std::time::SystemTime::now(),
            )),
            SyncedConfig {
                max_staleness: Duration::from_secs(86_400),
                host_max_staleness: Default::default(),
                public_visible_to_all: false,
                cache_ttl: Duration::from_millis(0),
                mirrors_root: self.dir.path().join("mirrors"),
            },
        );
        let view = v
            .view(&lanternfish_server::principal::Principal::user(p), &NoRepos)
            .unwrap();
        view.perm_stale()
            .map(|d| d.hint.clone())
            .unwrap_or_default()
    }

    /// The store's host-wide flag (what every answer's clause reads).
    fn undiscovered(&self) -> bool {
        self.store
            .perm_facts(&PrincipalId("alice".into()))
            .unwrap()
            .hosts[&HostId::new("bbc").unwrap()]
            .undiscovered
    }

    /// A listing, then rounds on `calls` until a pass finishes; returns
    /// whether acme's discovery listing was read to its last page during
    /// it.
    fn pass(&mut self, calls: Option<f64>) -> bool {
        self.try_pass(calls).expect("the pass did not finish")
    }

    /// [`Self::pass`], or `None` if the pass is still open after 8 rounds.
    fn try_pass(&mut self, calls: Option<f64>) -> Option<bool> {
        std::thread::sleep(Duration::from_millis(5));
        self.list();
        let first = self.last_sweep();
        let last = format!(
            "/2.0/repositories/{}?pagelen=2&sort=created_on&page={}",
            enc(&Stand::ws_uuid(0)),
            self.stand.ws[0].len().div_ceil(2).max(1)
        );
        let mut asked = false;
        for _ in 0..8 {
            let t = self.round(calls);
            // A round sends no inventory listing (`list` does), so a
            // request for this path is the perms account's.
            asked |= t.log().iter().any(|r| r.path_and_query == last);
            if self.last_sweep() != first {
                return Some(asked);
            }
        }
        None
    }
}

/// A repository in acme only the perms account sees (the inventory never
/// lists it), read by `readers`: a discovery hint once acme is listed.
fn hide(f: &mut Fx, readers: &[String]) {
    let mut r = repo(0, 9, readers);
    r.name = "acme-unlisted".into();
    f.stand.inv_hidden.insert(r.uuid.clone());
    f.stand.ws[0].push(r);
}

/// After the first (bulk) pass: a repository only the perms account sees,
/// and acme in mode R.
fn hidden_mode_r(readers: &[String]) -> Fx {
    let mut f = Fx::new(Stand::new(3, 0));
    f.setup();
    hide(&mut f, readers);
    f.bbc().sweep_per_repo(0);
    f
}

/// R154 review MEDIUM-1: a mode R workspace whose discovery listing fails
/// on every pass never shows its hints, so the flag could never set and
/// answers were `complete: true` while the repository was missing. Now
/// two finished passes without the listing set it (coverage unknown twice
/// is disclosed like a hint seen twice); one does not. It clears only on a
/// pass whose every listing answered with no hints.
fn a_mode_r_listing_that_fails(code: u16) {
    let mut f = hidden_mode_r(&[alice()]);
    f.stand.listing_status.insert(0, code);
    assert!(!f.pass(None), "{code}: the listing did not answer");
    assert!(!f.undiscovered(), "{code}: one pass is not yet persistent");
    assert!(!f.pass(None));
    assert!(f.undiscovered(), "{code}: two passes without the listing");
    assert!(
        f.hint("alice").contains(UNDISCOVERED),
        "{}",
        f.hint("alice")
    );
    // The listing answers again, with the hint: kept.
    f.stand.listing_status.clear();
    f.pass(None);
    assert!(f.undiscovered(), "{code}: a hint keeps it");
    // The inventory account gets read on it: a clean pass clears it.
    f.stand.inv_hidden.clear();
    f.pass(None);
    assert!(!f.undiscovered(), "{code}: a clean pass clears it");
    assert!(
        !f.hint("alice").contains(UNDISCOVERED),
        "{}",
        f.hint("alice")
    );
}

#[test]
fn r154_a_mode_r_listing_that_answers_404_makes_answers_incomplete() {
    let _log = log_sink::shared();
    a_mode_r_listing_that_fails(404);
}

#[test]
fn r154_a_mode_r_listing_that_answers_500_makes_answers_incomplete() {
    let _log = log_sink::shared();
    a_mode_r_listing_that_fails(500);
}

/// R154 review MEDIUM-1, the budget case: the listing is a workspace's
/// last call, so on a host with no bulk workspace to hold the pass open
/// (both in mode R), a round whose room the reads spend finishes the pass
/// without it. The smallest round budget whose pass finishes without the
/// listing is found on a twin stand; two such passes set the flag.
#[test]
fn r154_a_mode_r_listing_the_budget_refuses_makes_answers_incomplete() {
    let _log = log_sink::shared();
    let all_r = || {
        let mut f = hidden_mode_r(&[alice()]);
        f.bbc().sweep_per_repo(1);
        f
    };
    let k = (1..=12)
        .map(f64::from)
        .find(|k| all_r().try_pass(Some(*k)) == Some(false))
        .expect("some round budget finishes a pass without the listing");
    let mut f = all_r();
    assert!(!f.pass(Some(k)), "{k}: the listing was refused");
    assert!(!f.undiscovered(), "one pass is not yet persistent");
    assert!(!f.pass(Some(k)), "{k}: refused again");
    assert!(f.undiscovered(), "two passes without the listing");
    assert!(
        f.hint("alice").contains(UNDISCOVERED),
        "{}",
        f.hint("alice")
    );
}

/// R154 review MEDIUM-2: a pass whose listing did not answer must not
/// overwrite the hint memory, so a hint seen, then unseen (the listing
/// failed), then seen again still counts as persisting. One unanswered
/// pass alone does not set the flag, so only the memory can.
#[test]
fn r154_a_hint_seen_across_an_unanswered_pass_persists() {
    let _log = log_sink::shared();
    let mut f = hidden_mode_r(&[alice()]);
    assert!(f.pass(None));
    assert!(!f.undiscovered(), "first sight");
    f.stand.listing_status.insert(0, 404);
    f.pass(None);
    assert!(!f.undiscovered(), "one unanswered pass");
    f.stand.listing_status.clear();
    assert!(f.pass(None));
    assert!(
        f.undiscovered(),
        "X, then nothing known, then X: persisting"
    );
}

/// R154 review LOW-1: the two-pass window survives a restart. The last
/// pass's hints (`a`) and unanswered listings (`b`) are kept in the store,
/// so a restart between the two passes does not reset it.
#[test]
fn r154_a_restart_keeps_the_two_pass_window() {
    let _log = log_sink::shared();
    // (a) the hint, seen before and after a restart.
    let mut f = hidden_mode_r(&[alice()]);
    assert!(f.pass(None));
    assert!(!f.undiscovered());
    f.restart("");
    f.bbc().sweep_per_repo(0);
    assert!(f.pass(None));
    assert!(f.undiscovered(), "a hint before and after a restart");
    // (b) the listing, unanswered before and after a restart.
    let mut f = hidden_mode_r(&[alice()]);
    f.stand.listing_status.insert(0, 404);
    f.pass(None);
    assert!(!f.undiscovered());
    f.restart("");
    f.bbc().sweep_per_repo(0);
    f.pass(None);
    assert!(f.undiscovered(), "unanswered before and after a restart");
}

/// The store's window memo (R154), parsed: hint uuids and unanswered
/// counts by workspace slug.
fn stored_memo(f: &Fx) -> (Vec<String>, std::collections::BTreeMap<String, u32>) {
    let v = f
        .store
        .undiscovered_memo(&HostId::new("bbc").unwrap())
        .unwrap()
        .expect("a stored memo");
    let v: Value = serde_json::from_str(&v).unwrap();
    (
        serde_json::from_value(v["hints"].clone()).unwrap(),
        serde_json::from_value(v["unanswered"].clone()).unwrap(),
    )
}

/// R142 final pass A fixes, re-read 2 LOW-3 (mutant a): a restarted sync
/// role whose first store write of the window memo is the `Gone` seed
/// (`seed_gone_hints`, before its first finished pass) must read and
/// merge the stored memo first. Written over, the stored unanswered count
/// from before the restart is lost and R154's clause waits a pass longer.
/// acme's discovery listing fails across the restart, so the gone repo is
/// never a hint (the seed alone cannot set the clause): only the carried
/// count can.
#[test]
fn r142a_a_gone_seed_after_a_restart_keeps_the_stored_window() {
    let _log = log_sink::shared();
    let mut f = hidden_mode_r(&[alice()]);
    f.stand.listing_status.insert(0, 404);
    assert!(!f.pass(None), "the listing did not answer");
    assert!(!f.undiscovered(), "one unanswered pass");
    let (_, counts) = stored_memo(&f);
    assert_eq!(counts.get("acme"), Some(&1), "{counts:?}");
    f.restart("");
    f.bbc().sweep_per_repo(0);
    // The inventory account loses read on acme2: two complete listings
    // without it set it `Gone`, before this process's first pass.
    let gone = f.repo(0, 2);
    f.stand.inv_hidden.insert(gone.uuid.clone());
    f.list();
    f.list();
    assert_eq!(
        f.store.repo(&key(&gone)).unwrap().unwrap().state,
        RepoState::Gone
    );
    let (hints, counts) = stored_memo(&f);
    assert_eq!(counts.get("acme"), Some(&1), "the seed kept the count");
    assert!(hints.contains(&gone.uuid), "{hints:?}");
    assert!(!f.undiscovered(), "nothing sets the flag before the pass");
    // The second finished pass without acme's listing, across the
    // restart: coverage unknown twice, disclosed alike to everyone.
    assert!(!f.pass(None));
    let (_, counts) = stored_memo(&f);
    assert_eq!(counts.get("acme"), Some(&2), "{counts:?}");
    assert!(f.undiscovered(), "unanswered before and after a restart");
    let alice = f.hint("alice");
    assert!(alice.contains(UNDISCOVERED), "{alice}");
    // carol's answer also names her own state (not linked here).
    let carol = f.hint("carol");
    assert!(carol.contains(UNDISCOVERED), "{carol}");
}

/// R154 review, hidden equals absent under the new trigger: a listing
/// that never answers sets the flag whether or not a repository is
/// missing, and whoever it grants. Alice's answer, and an unknown
/// principal's, are byte-identical in a world where the unlisted
/// repository is hers and one where there is none.
#[test]
fn r154_an_unanswered_listing_discloses_the_same_whatever_is_hidden() {
    let _log = log_sink::shared();
    let world = |hidden: bool| {
        let mut f = Fx::new(Stand::new(3, 0));
        f.setup();
        if hidden {
            hide(&mut f, &[alice()]);
        }
        f.bbc().sweep_per_repo(0);
        f.stand.listing_status.insert(0, 404);
        f.pass(None);
        f.pass(None);
        (f.hint("alice"), f.hint("carol"), f)
    };
    let (alice_a, carol_a, _fa) = world(true);
    let (alice_b, carol_b, _fb) = world(false);
    assert!(alice_a.contains(UNDISCOVERED), "{alice_a}");
    assert!(carol_a.contains(UNDISCOVERED), "{carol_a}");
    assert_eq!(alice_a, alice_b, "alice: her repo vs none");
    assert_eq!(carol_a, carol_b, "carol: alice's repo vs none");
}
