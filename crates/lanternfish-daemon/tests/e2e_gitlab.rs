//! Live end to end against GitLab CE on Docker (design
//! `docs/design/scm-gitlab.md` GL§14.4; stand `ops/e2e-gitlab`): the
//! scenarios of `e2e_stand.rs` for one host, plus the GitLab-only cases.
//!
//! 1. **Matrix.** Each linked principal sees exactly the `gitlab` rows of
//!    `ops/stand/expected.tsv` through `search_code`, `list_refs` and
//!    `read_file`; the unlinked `anon` sees only the public project.
//! 2. **No leaks.** A hidden repo or ref answers byte-identically to a
//!    nonexistent one; a fully hidden token answers like one that never
//!    existed.
//! 3. **Freshness.** A push to core-api becomes searchable for a reader,
//!    never for a non-reader (non-gating timing, macOS dev box).
//! 4. **Revocation.** Removing dave from ops-secrets removes his access
//!    within the user-sync bound (GL§7.10), with no disclosure naming it.
//! 5. **Block and external.** Blocking bob removes everything but public
//!    code at his next user round; the external `xavier` never sees the
//!    internal projects.
//! 6. **Teardown.** `ops/e2e-gitlab/down.sh`: nothing of the project is
//!    left and every other container is unchanged.
//!
//! Gated: `#[ignore]`, and skipped unless `LANTERNFISH_E2E_GITLAB=1`. With
//! it set, the preconditions (`ops/e2e-gitlab/preflight.sh`) must hold and
//! the images must be pulled (`pull.sh`); nothing here pulls. Only
//! 127.0.0.1 is contacted. Compose project: `LF_E2E_GITLAB_PROJECT`
//! (default `lf-e2e-gitlab`; the scm-gitlab lane uses `lf-scm-gitlab`).
//!
//! Status: run against CE 19.6.2 (docs/status/gitlab-live.md): scenarios
//! 1 and 2 pass; see there for 3 onwards.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{Daemon, eventually, hash, private_file, spawn, tool};
use serde_json::{Value, json};

const USERS: [&str; 6] = ["alice", "bob", "carol", "dave", "erin", "frank"];
const EXTERNAL: &str = "xavier";
const ANON: &str = "anon";
const HOST: &str = "gitlab-e2e";
const SWEEP_S: u64 = 5;
const USER_S: u64 = 5;
const CACHE_S: u64 = 1;
const API: &str = "http://127.0.0.1:18929/api/v4";

fn token(p: &str) -> String {
    format!("e2e-gl-{p}-token-3c9d")
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn project() -> String {
    std::env::var("LF_E2E_GITLAB_PROJECT").unwrap_or_else(|_| "lf-e2e-gitlab".into())
}

/// `lft_<repo>_<ref>` as `ops/stand/make-repos.sh` writes it.
fn tok(repo: &str, short: &str) -> String {
    format!(
        "lft_{}_{}",
        repo.replace('-', "_"),
        short.replace(['/', '.', '-'], "_")
    )
}

/// The stand's repos and their refs (`make-repos.sh`).
fn universe() -> Vec<(&'static str, Vec<&'static str>)> {
    let std_refs = vec![
        "refs/heads/main",
        "refs/heads/dev",
        "refs/heads/feature/x",
        "refs/tags/v0.1",
        "refs/tags/v0.2-dev",
    ];
    let mut u: Vec<_> = [
        "core-api",
        "web-app",
        "shared-lib",
        "ops-secrets",
        "legacy",
        "handbook",
        "oss-tool",
    ]
    .into_iter()
    .map(|r| (r, std_refs.clone()))
    .collect();
    u.push((
        "monorepo",
        vec![
            "refs/heads/main",
            "refs/heads/dev",
            "refs/heads/secret",
            "refs/heads/release/1.0",
            "refs/tags/v0.9",
            "refs/tags/v1.0",
        ],
    ));
    u
}

fn repo_id(repo: &str) -> String {
    format!("{HOST}/acme/{repo}")
}

/// The `gitlab` rows of `expected.tsv`: (repo, ref) → readers; a ref not
/// listed inherits the repo's `*` row.
struct Expected(Vec<(String, String, BTreeSet<String>)>);

impl Expected {
    fn load() -> Self {
        let text = std::fs::read_to_string(root().join("ops/stand/expected.tsv")).unwrap();
        let mut rows = Vec::new();
        for l in text.lines() {
            if l.trim().is_empty() || l.starts_with('#') {
                continue;
            }
            let c: Vec<&str> = l.split('\t').collect();
            assert_eq!(c.len(), 4, "expected.tsv row {l:?}");
            if !c[0].split(',').any(|h| h == "all" || h == "gitlab") {
                continue;
            }
            let readers = if c[3] == "-" {
                BTreeSet::new()
            } else {
                c[3].split(',').map(str::to_string).collect()
            };
            rows.push((c[1].to_string(), c[2].to_string(), readers));
        }
        Expected(rows)
    }

    fn readers(&self, repo: &str, r: &str) -> BTreeSet<String> {
        let find = |want: &str| {
            self.0
                .iter()
                .find(|(rp, rf, _)| rp == repo && rf == want)
                .map(|x| x.2.clone())
        };
        find(r)
            .or_else(|| find("*"))
            .unwrap_or_else(|| panic!("no expected.tsv row for gitlab {repo}"))
    }

    /// (repo id, ref) pairs `p` must see. The external user: public only
    /// (F17; no membership on the stand's projects). `anon`: public only.
    fn visible(&self, p: &str) -> BTreeSet<(String, String)> {
        let who = if p == ANON || p == EXTERNAL {
            "anonymous"
        } else {
            p
        };
        let mut out = BTreeSet::new();
        for (repo, refs) in universe() {
            for r in refs {
                if self.readers(repo, r).contains(who) {
                    out.insert((repo_id(repo), r.to_string()));
                }
            }
        }
        out
    }
}

/// The stand: preflight + up + seed on creation, down on drop.
struct Stand {
    run: PathBuf,
    down: bool,
}

impl Stand {
    fn script(&self, name: &str) -> Command {
        let mut c = Command::new(root().join("ops/e2e-gitlab").join(name));
        c.env("LF_E2E_GITLAB_RUN", &self.run)
            .env("LF_E2E_GITLAB_PROJECT", project())
            .stdin(Stdio::null());
        c
    }

    fn up(run: PathBuf) -> Stand {
        let s = Stand { run, down: false };
        for step in ["preflight.sh", "down.sh", "up.sh", "seed.sh"] {
            let out = s.script(step).output().unwrap();
            assert!(
                out.status.success(),
                "ops/e2e-gitlab/{step} failed:\n{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        s
    }

    fn down(&mut self) {
        if !self.down {
            self.down = true;
            let out = self.script("down.sh").output().unwrap();
            assert!(
                out.status.success(),
                "down.sh: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    fn secret(&self, key: &str) -> String {
        let text = std::fs::read_to_string(self.run.join("secrets.env")).unwrap();
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("{key} not in secrets.env"))
            .to_string()
    }

    /// name → numeric GitLab user id (`accounts.tsv`).
    fn accounts(&self) -> BTreeMap<String, String> {
        std::fs::read_to_string(self.run.join("accounts.tsv"))
            .unwrap()
            .lines()
            .filter_map(|l| {
                let c: Vec<&str> = l.split('\t').collect();
                (c.len() == 3 && c[0] == "gitlab").then(|| (c[1].to_string(), c[2].to_string()))
            })
            .collect()
    }
}

impl Drop for Stand {
    fn drop(&mut self) {
        if !self.down {
            self.down = true;
            let _ = self.script("down.sh").status();
        }
    }
}

/// Every container outside the project.
fn others() -> BTreeSet<String> {
    let out = Command::new("docker")
        .args([
            "ps",
            "-a",
            "--format",
            "{{.ID}} {{.Names}} {{.Image}} {{.CreatedAt}} {{.Label \"com.docker.compose.project\"}}",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "docker ps");
    let suffix = format!(" {}", project());
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.ends_with(&suffix))
        .map(str::to_string)
        .collect()
}

fn ours(kind: &str) -> String {
    let filter = format!("label=com.docker.compose.project={}", project());
    let args: Vec<&str> = match kind {
        "containers" => vec!["ps", "-aq", "--filter", &filter],
        "volumes" => vec!["volume", "ls", "-q", "--filter", &filter],
        _ => vec!["network", "ls", "-q", "--filter", &filter],
    };
    let out = Command::new("docker").args(args).output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn write_config(s: &Stand) -> PathBuf {
    let run = &s.run;
    let ids = s.accounts();
    let mut tokens = Vec::new();
    for p in USERS.iter().chain([&EXTERNAL, &ANON]) {
        tokens.push(json!({"blake3": hash(&token(p)),
            "principal": {"id": p, "display": format!("{p}@example.test")}}));
    }
    private_file(
        &run.join("tokens.json"),
        &json!({ "tokens": tokens }).to_string(),
    );
    let mut t = format!(
        r#"
data_dir = "{run}/daemon"
roles = ["sync", "index", "serve"]

[serve]
listen = "127.0.0.1:0"

[ops]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{run}/tokens.json"

[perms]
repo_sweep_interval_s = {SWEEP_S}
user_sync_interval_s = {USER_S}
view_cache_ttl_s = {CACHE_S}
max_staleness_s = 600

[sync]
min_interval_s = 1
max_interval_s = 2
tick_ms = 100

[index]
debounce_ms = 200
max_delay_s = 1
resync_s = 5
disk_floor_gb = 0

[[host]]
id = "{HOST}"
kind = "gitlab"
base_url = "https://127.0.0.1:18945"
ca_file = "{run}/tls/ca.pem"
sync_identity = {{ cred_kind = "pat", secret = "file:{run}/gitlab.token", scopes = ["read_api", "sudo", "read_repository"] }}

[[principal]]
id = "{ANON}"
kind = "service"
"#,
        run = run.display()
    );
    for u in USERS.iter().chain([&EXTERNAL]) {
        let g = &ids[*u];
        t.push_str(&format!(
            "\n[[principal]]\nid = \"{u}\"\nlinks = {{ {HOST} = {{ id = \"{g}\" }} }}\n"
        ));
    }
    let p = run.join("daemon.toml");
    std::fs::write(&p, t).unwrap();
    p
}

fn call(q: &str, p: &str, name: &str, args: Value) -> (u16, Value) {
    tool(q, &token(p), name, args)
}

fn search(q: &str, p: &str, query: &str, mode: &str) -> (Value, BTreeSet<(String, String)>) {
    let (st, v) = call(
        q,
        p,
        "search_code",
        json!({"query": query, "k": null, "mode": mode, "refs": ["refs/**"]}),
    );
    assert_eq!(st, 200, "{p} search {query}: {v}");
    assert!(
        v["truncation_reason"].is_null(),
        "{p} search truncated: {v}"
    );
    let mut out = BTreeSet::new();
    for r in v["results"].as_array().into_iter().flatten() {
        out.insert((
            r["repo"].as_str().unwrap().to_string(),
            r["ref"].as_str().unwrap().to_string(),
        ));
    }
    (v, out)
}

fn stable(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.remove("perm_staleness_s");
        o.remove("perm_as_of");
    }
    v
}

/// Scenarios 1 and 2 for one principal; mismatches as text.
fn matrix(q: &str, p: &str, exp: &Expected) -> Vec<String> {
    let mut bad = Vec::new();
    let want = exp.visible(p);
    let (_, got) = search(q, p, "lft_", "files");
    for x in want.difference(&got) {
        bad.push(format!("{p}: missing {}@{}", x.0, x.1));
    }
    for x in got.difference(&want) {
        bad.push(format!("{p}: LEAK {}@{}", x.0, x.1));
    }
    let (none, _) = search(q, p, "lft_never_existed_zz", "files");
    for (repo, refs) in universe() {
        let id = repo_id(repo);
        let vis: BTreeSet<&str> = refs
            .iter()
            .copied()
            .filter(|r| want.contains(&(id.clone(), r.to_string())))
            .collect();
        let (st, lr) = call(q, p, "list_refs", json!({ "repo": id }));
        if vis.is_empty() {
            let ghost = format!("{id}-ghost");
            let (_, g) = call(q, p, "list_refs", json!({ "repo": ghost }));
            if st == 200 || lr.to_string().replace(&id, "R") != g.to_string().replace(&ghost, "R") {
                bad.push(format!(
                    "{p}: list_refs {id} is not unknown_repo-uniform: {lr}"
                ));
            }
        } else {
            let names: BTreeSet<&str> = lr["results"]["refs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| r["name"].as_str())
                .collect();
            if names != vis {
                bad.push(format!("{p}: list_refs {id}: {names:?} != {vis:?}"));
            }
        }
        for r in &refs {
            let (st, rf) = call(
                q,
                p,
                "read_file",
                json!({"repo": id, "ref": r, "path": "README.md"}),
            );
            if vis.contains(r) {
                if st != 200 || !rf.to_string().contains(&tok(repo, "main")) {
                    bad.push(format!("{p}: read_file {id}@{r}: {st} {rf}"));
                }
            } else if vis.is_empty() && rf["error"]["code"] != "unknown_repo" {
                bad.push(format!("{p}: read_file {id}@{r} not unknown_repo: {rf}"));
            }
        }
        for r in refs.iter().filter(|r| r.starts_with("refs/heads/")) {
            let t = tok(repo, r.trim_start_matches("refs/heads/"));
            let (tv, hits) = search(q, p, &t, "matches");
            for hit in &hits {
                if !want.contains(hit) {
                    bad.push(format!("{p}: LEAK {t} at {}@{}", hit.0, hit.1));
                }
            }
            if hits.is_empty() && stable(tv.clone()) != stable(none.clone()) {
                bad.push(format!("{p}: hidden {t} differs from a nonexistent token"));
            }
        }
    }
    bad
}

fn git(dir: &Path, args: &[&str], envs: &[(&str, String)]) -> String {
    let mut c = Command::new("git");
    c.current_dir(dir)
        .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "E2E Push")
        .env("GIT_AUTHOR_EMAIL", "push@example.test")
        .env("GIT_COMMITTER_NAME", "E2E Push")
        .env("GIT_COMMITTER_EMAIL", "push@example.test")
        .stdin(Stdio::null());
    for (k, v) in envs {
        c.env(k, v);
    }
    let out = c.output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// Push one commit to core-api main over the TLS front (the token travels
/// in a header, never the URL). Git over HTTPS takes the token as a Basic
/// password; a `PRIVATE-TOKEN` header is ignored there and git falls back
/// to prompting for a username (seen on CE 19.6.2).
fn push(s: &Stand, n: usize, body: &str) {
    let repo = s.run.join("work/repos/core-api");
    if n == 0 {
        git(
            &repo,
            &["checkout", "-q", "-B", "fresh-gitlab", "main"],
            &[],
        );
    } else {
        git(&repo, &["checkout", "-q", "fresh-gitlab"], &[]);
    }
    std::fs::write(
        repo.join(format!("fresh-gitlab-{n}.txt")),
        format!("{body}\n"),
    )
    .unwrap();
    git(&repo, &["add", "-A"], &[]);
    git(&repo, &["commit", "-q", "-m", &format!("fresh {n}")], &[]);
    let envs = [
        ("GIT_CONFIG_COUNT", "2".to_string()),
        ("GIT_CONFIG_KEY_0", "http.sslCAInfo".to_string()),
        (
            "GIT_CONFIG_VALUE_0",
            s.run.join("tls/ca.pem").display().to_string(),
        ),
        ("GIT_CONFIG_KEY_1", "http.extraHeader".to_string()),
        (
            "GIT_CONFIG_VALUE_1",
            format!(
                "Authorization: Basic {}",
                lanternfish_scm::hosts::bbdc::wire::base64(
                    format!("root:{}", s.secret("GITLAB_SEED_TOKEN")).as_bytes()
                )
            ),
        ),
    ];
    git(
        &repo,
        &[
            "push",
            "-q",
            "https://127.0.0.1:18945/acme/core-api.git",
            "fresh-gitlab:refs/heads/main",
        ],
        &envs,
    );
}

/// A GitLab API call with the seed (root) token; the HTTP status.
fn gitlab_api(s: &Stand, method: &str, path: &str) -> u16 {
    let out = Command::new("curl")
        .args([
            "-s",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "-X",
            method,
            "-H",
        ])
        .arg(format!("PRIVATE-TOKEN: {}", s.secret("GITLAB_SEED_TOKEN")))
        .arg(format!("{API}{path}"))
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().parse().unwrap_or(0)
}

fn project_id(s: &Stand, repo: &str) -> String {
    let out = Command::new("curl")
        .args(["-fsS", "-H"])
        .arg(format!("PRIVATE-TOKEN: {}", s.secret("GITLAB_SEED_TOKEN")))
        .arg(format!("{API}/projects/acme%2F{repo}"))
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    v["id"].as_i64().map(|i| i.to_string()).unwrap_or_default()
}

#[test]
#[ignore = "live Docker GitLab: LANTERNFISH_E2E_GITLAB=1 cargo test -p lanternfish-daemon --test e2e_gitlab -- --ignored"]
fn live_gitlab_end_to_end() {
    if std::env::var("LANTERNFISH_E2E_GITLAB").as_deref() != Ok("1") {
        eprintln!("skipped: set LANTERNFISH_E2E_GITLAB=1 to run the GitLab end-to-end test");
        return;
    }
    let _serial = common::serial();
    let ok = Command::new("docker")
        .args(["info"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "LANTERNFISH_E2E_GITLAB=1 but Docker is not reachable");
    let data = std::env::var("LANTERNFISH_DATA").map_or_else(
        |_| PathBuf::from(std::env::var("HOME").unwrap()).join("lanternfish-data"),
        PathBuf::from,
    );
    let run = data.join("tmp/e2e-gitlab").join(project());
    let before = others();
    let mut report = serde_json::Map::new();

    let t_up = Instant::now();
    let mut stand = Stand::up(run.clone());
    report.insert(
        "stand_up_and_seed_s".into(),
        json!(t_up.elapsed().as_secs_f64()),
    );
    let ids = stand.accounts();
    let config = write_config(&stand);
    let mut d: Daemon = spawn(&config, &[]);
    let q = d.wait_query(Duration::from_secs(600));
    let exp = Expected::load();

    // 1 + 2.
    let principals: Vec<&str> = USERS.iter().copied().chain([EXTERNAL, ANON]).collect();
    let mut last = Vec::new();
    let settled = (0..24).any(|_| {
        last = principals
            .iter()
            .flat_map(|p| matrix(&q, p, &exp))
            .collect();
        if last.is_empty() {
            return true;
        }
        std::thread::sleep(Duration::from_secs(SWEEP_S));
        false
    });
    assert!(
        settled,
        "matrix mismatches:\n{}\n--- daemon log tail:\n{}",
        last[..last.len().min(40)].join("\n"),
        tail(&d)
    );

    // 3: freshness; carol (no core-api) never sees the pushes.
    let carol_before = stable(search(&q, "carol", "lft_", "files").0);
    let nonce = std::process::id();
    let mut samples = Vec::new();
    for n in 0..4 {
        let t = format!("lft_fresh_gitlab_{n}_{nonce}");
        push(&stand, n, &t);
        let t0 = Instant::now();
        let secs = eventually(Duration::from_secs(90), &format!("{t} searchable"), || {
            let (_, nh) = search(&q, "carol", &t, "matches");
            assert!(nh.is_empty(), "LEAK: carol sees {t}: {nh:?}");
            let (_, hits) = search(&q, "alice", &t, "matches");
            hits.iter()
                .any(|h| h.0 == repo_id("core-api"))
                .then(|| t0.elapsed().as_secs_f64())
        });
        samples.push(secs);
    }
    report.insert(
        "push_to_searchable_s".into(),
        json!({"samples": samples, "label": "non-gating (macOS dev box)"}),
    );
    let carol_after = stable(search(&q, "carol", "lft_", "files").0);
    // The round lines (GL§7.5 a): printed whatever the outcome, so a run
    // attributes scenario 3 (own listing aged past the bound, or a failed
    // listing / self-check).
    for x in d.log.lock().unwrap().lines().filter(|x| {
        [
            "gitlab_user_round",
            "gitlab_inventory_stale",
            "self_check",
            "inventory_failed",
            "list_failed",
        ]
        .iter()
        .any(|k| x.contains(k))
    }) {
        eprintln!("round: {x}");
    }
    if carol_after != carol_before {
        // Say how it differs, whether it heals, and what the daemon said.
        let repos = |v: &Value| -> BTreeSet<String> {
            v["results"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| r["repo"].as_str().map(str::to_string))
                .collect()
        };
        let t0 = Instant::now();
        let healed = (0..30).find_map(|_| {
            std::thread::sleep(Duration::from_secs(2));
            (stable(search(&q, "carol", "lft_", "files").0) == carol_before)
                .then(|| t0.elapsed().as_secs_f64())
        });
        let l = d.log.lock().unwrap();
        let notes: Vec<&str> = l
            .lines()
            .filter(|x| {
                [
                    "\"warn\"",
                    "gitlab_",
                    "inventory",
                    "perm_sweep",
                    "user_sync",
                    "self_check",
                ]
                .iter()
                .any(|k| x.contains(k))
            })
            .collect();
        panic!(
            "a non-reader's answer changed while a hidden ref moved: before {:?}, after {:?}; \
             back to the earlier answer after {healed:?} s\n{}",
            repos(&carol_before),
            repos(&carol_after),
            notes[notes.len().saturating_sub(80)..].join("\n")
        );
    }

    // 4: revocation of dave on ops-secrets (direct membership).
    let bound = Duration::from_secs(SWEEP_S + USER_S + CACHE_S + 30);
    let secret_tok = tok("ops-secrets", "main");
    let ops = repo_id("ops-secrets");
    assert!(
        search(&q, "dave", &secret_tok, "matches")
            .1
            .iter()
            .any(|x| x.0 == ops)
    );
    let st = gitlab_api(
        &stand,
        "DELETE",
        &format!(
            "/projects/{}/members/{}",
            project_id(&stand, "ops-secrets"),
            ids["dave"]
        ),
    );
    assert!((200..300).contains(&st), "removing dave answered {st}");
    let t0 = Instant::now();
    let secs = eventually(bound, "dave loses ops-secrets", || {
        let (_, hits) = search(&q, "dave", &secret_tok, "matches");
        (!hits.iter().any(|x| x.0 == ops)).then(|| t0.elapsed().as_secs_f64())
    });
    let (v, _) = search(&q, "dave", "lft_", "files");
    assert!(
        !v.to_string().contains(&ops),
        "dave's answer names {ops}: {v}"
    );
    report.insert(
        "revoke_dave_s".into(),
        json!({"seconds": secs, "bound_s": bound.as_secs()}),
    );

    // 5: block bob; external xavier never sees internal projects.
    let st = gitlab_api(&stand, "POST", &format!("/users/{}/block", ids["bob"]));
    assert!((200..300).contains(&st), "blocking bob answered {st}");
    let public = exp.visible(ANON);
    eventually(bound, "blocked bob sees public code only", || {
        let (_, got) = search(&q, "bob", "lft_", "files");
        (got == public).then_some(())
    });
    let (_, x) = search(&q, EXTERNAL, "lft_", "files");
    for internal in ["handbook", "monorepo"] {
        assert!(
            !x.iter().any(|h| h.0 == repo_id(internal)),
            "external user sees internal {internal}"
        );
    }

    // 6: teardown.
    d.kill9();
    drop(d);
    stand.down();
    for kind in ["containers", "volumes", "networks"] {
        assert_eq!(ours(kind), "", "{kind} of {} left after down.sh", project());
    }
    assert!(!run.exists(), "run directory {} left behind", run.display());
    assert_eq!(others(), before, "containers outside {} changed", project());
    eprintln!("E2E_GITLAB_REPORT {}", Value::Object(report));
}

fn tail(d: &Daemon) -> String {
    let l = d.log.lock().unwrap();
    let lines: Vec<&str> = l.lines().filter(|x| !x.contains("index_phase")).collect();
    lines[lines.len().saturating_sub(40)..].join("\n")
}
