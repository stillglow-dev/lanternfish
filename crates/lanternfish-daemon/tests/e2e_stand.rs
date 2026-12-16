//! Live end to end on Docker (design `e2e.md` §9; runbook
//! `docs/status/e2e.md`): Gitea and Gerrit behind a TLS front (compose
//! project `lf-e2e`, `ops/e2e`), seeded by `ops/stand`'s scripts, and the
//! daemon binary with every role, syncing both over https with the
//! per-run CA.
//!
//! Scenarios, in order, on one stand:
//! 1. **Matrix.** Each synthetic principal sees exactly `ops/stand/
//!    expected.tsv` through `search_code`, `list_refs` and `read_file`
//!    (Gerrit per-branch BLOCK and the DENY trap included). The one known
//!    gap is asserted explicitly: the unlinked `anon` gets nothing from
//!    Gerrit (anonymous Read cannot be probed) and a host-level
//!    `perm_stale` disclosure.
//! 2. **No leaks.** Every token search returns only (repo, ref) pairs the
//!    principal may see; a hidden repo or ref answers byte-identically to a
//!    nonexistent one; a non-reader's answers stay byte-identical while a
//!    hidden ref moves (16 pushes).
//! 3. **Freshness.** Pushes to both hosts become searchable for a reader
//!    (never for a non-reader); p50/p95 push → searchable is reported
//!    (non-gating, macOS dev box) and bounded by the poll configuration.
//! 4. **Revocation.** Removing dave's grant on each host removes his access
//!    within the D4 bound, with no disclosure naming the repo.
//! 5. **Teardown.** `ops/e2e/down.sh`: no lf-e2e container is left and
//!    every other container is unchanged.
//!
//! Gated: `#[ignore]`, and skipped unless `LANTERNFISH_E2E=1`; with it set
//! and Docker unreachable, the test fails. Images must be pulled first
//! (`ops/e2e/pull.sh`); nothing here talks to anything but 127.0.0.1.
//! `LF_E2E_REPORT=<path>` writes the measurements as JSON.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{Daemon, eventually, hash, private_file, spawn, tool};
use serde_json::{Value, json};

const USERS: [&str; 6] = ["alice", "bob", "carol", "dave", "erin", "frank"];
const ANON: &str = "anon";
const HOSTS: [&str; 2] = ["gitea", "gerrit"];
/// Permission rounds of the test config **[T]**.
const SWEEP_S: u64 = 5;
const USER_S: u64 = 5;
const CACHE_S: u64 = 1;

fn token(p: &str) -> String {
    format!("e2e-{p}-token-6b1f")
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// `lft_<repo>_<ref>` as `ops/stand/make-repos.sh` writes it.
fn tok(repo: &str, short: &str) -> String {
    format!(
        "lft_{}_{}",
        repo.replace('-', "_"),
        short.replace(['/', '.', '-'], "_")
    )
}

/// The repo whose tokens a repo's files carry: `monorepo-child` is a
/// copy of `monorepo` (`make-repos.sh`).
fn content_of(repo: &str) -> &str {
    if repo == "monorepo-child" {
        "monorepo"
    } else {
        repo
    }
}

/// The stand's repos on `host` and their refs (`make-repos.sh`).
fn universe(host: &str) -> Vec<(&'static str, Vec<&'static str>)> {
    let std_refs = vec![
        "refs/heads/main",
        "refs/heads/dev",
        "refs/heads/feature/x",
        "refs/tags/v0.1",
        "refs/tags/v0.2-dev",
    ];
    let mono = vec![
        "refs/heads/main",
        "refs/heads/dev",
        "refs/heads/secret",
        "refs/heads/release/1.0",
        "refs/tags/v0.9",
        "refs/tags/v1.0",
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
    u.push(("monorepo", mono.clone()));
    if host == "gerrit" {
        u.push(("monorepo-child", mono));
    }
    u
}

fn repo_id(host: &str, repo: &str) -> String {
    match host {
        "gitea" if repo == "oss-tool" => format!("gitea-e2e/acme-oss/{repo}"),
        "gitea" => format!("gitea-e2e/acme/{repo}"),
        _ => format!("gerrit-e2e/{repo}"),
    }
}

/// `expected.tsv`: (host, repo, ref) → readers; a ref not listed inherits
/// the repo's `*` row.
struct Expected(Vec<(Vec<String>, String, String, BTreeSet<String>)>);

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
            let readers = if c[3] == "-" {
                BTreeSet::new()
            } else {
                c[3].split(',').map(str::to_string).collect()
            };
            rows.push((
                c[0].split(',').map(str::to_string).collect(),
                c[1].to_string(),
                c[2].to_string(),
                readers,
            ));
        }
        Expected(rows)
    }

    fn readers(&self, host: &str, repo: &str, r: &str) -> BTreeSet<String> {
        let applies = |hs: &Vec<String>| hs.iter().any(|h| h == "all" || h == host);
        let find = |want: &str| {
            self.0
                .iter()
                .find(|(hs, rp, rf, _)| applies(hs) && rp == repo && rf == want)
                .map(|x| x.3.clone())
        };
        find(r)
            .or_else(|| find("*"))
            .unwrap_or_else(|| panic!("no expected.tsv row for {host} {repo}"))
    }

    /// (repo id, ref) pairs `p` must see. `anon` on Gerrit: nothing (the
    /// known gap: anonymous Read cannot be probed).
    fn visible(&self, p: &str) -> BTreeSet<(String, String)> {
        let who = if p == ANON { "anonymous" } else { p };
        let mut out = BTreeSet::new();
        for h in HOSTS {
            if h == "gerrit" && p == ANON {
                continue;
            }
            for (repo, refs) in universe(h) {
                for r in refs {
                    if self.readers(h, repo, r).contains(who) {
                        out.insert((repo_id(h, repo), r.to_string()));
                    }
                }
            }
        }
        out
    }
}

/// The lf-e2e stand: `up.sh` + `seed.sh` on creation, `down.sh` on drop.
struct Stand {
    run: PathBuf,
    down: bool,
}

impl Stand {
    fn script(&self, name: &str) -> Command {
        let mut c = Command::new(root().join("ops/e2e").join(name));
        c.env("LF_E2E_RUN", &self.run).stdin(Stdio::null());
        c
    }

    fn up(run: PathBuf) -> Stand {
        let s = Stand { run, down: false };
        for step in ["down.sh", "up.sh", "seed.sh"] {
            let out = s.script(step).output().unwrap();
            assert!(
                out.status.success(),
                "ops/e2e/{step} failed:\n{}",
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

    fn accounts(&self) -> BTreeMap<(String, String), String> {
        let text = std::fs::read_to_string(self.run.join("accounts.tsv")).unwrap();
        text.lines()
            .filter(|l| !l.is_empty())
            .map(|l| {
                let c: Vec<&str> = l.split('\t').collect();
                ((c[0].to_string(), c[1].to_string()), c[2].to_string())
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

/// Every container outside lf-e2e (state left out: it carries restarts).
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
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.ends_with(" lf-e2e"))
        .map(str::to_string)
        .collect()
}

fn lf_e2e_containers() -> String {
    let out = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            "label=com.docker.compose.project=lf-e2e",
        ])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn write_config(s: &Stand) -> PathBuf {
    let run = &s.run;
    let ids = s.accounts();
    let mut tokens = Vec::new();
    for p in USERS.iter().chain([&ANON]) {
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
id = "gitea-e2e"
kind = "gitea"
base_url = "https://127.0.0.1:18443"
ca_file = "{run}/tls/ca.pem"
anonymous_public = true
sync_identity = {{ cred_kind = "token", secret = "file:{run}/gitea.token", scopes = ["all"] }}

[[host]]
id = "gerrit-e2e"
kind = "gerrit"
base_url = "https://127.0.0.1:18444"
ca_file = "{run}/tls/ca.pem"
sync_identity = {{ cred_kind = "basic", secret = "file:{run}/gerrit.token", username = "admin" }}

[[principal]]
id = "{ANON}"
kind = "service"
"#,
        run = run.display()
    );
    for u in USERS {
        let g = &ids[&("gitea".to_string(), u.to_string())];
        let r = &ids[&("gerrit".to_string(), u.to_string())];
        t.push_str(&format!(
            "\n[[principal]]\nid = \"{u}\"\nlinks = {{ gitea-e2e = {{ id = \"{g}\" }}, gerrit-e2e = {{ id = \"{r}\" }} }}\n"
        ));
    }
    let p = run.join("daemon.toml");
    std::fs::write(&p, t).unwrap();
    p
}

/// A tool call as `p`; `(status, body)`.
/// Tool calls made so far (reported, so a run that checks nothing shows).
static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn call(q: &str, p: &str, name: &str, args: Value) -> (u16, Value) {
    CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tool(q, &token(p), name, args)
}

/// Every (repo, ref) of an exhaustive search for `query`.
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

/// The body with request-time fields masked (two calls a moment apart).
fn stable(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.remove("perm_staleness_s");
        o.remove("perm_as_of");
    }
    v
}

/// Every success envelope: synced permissions, fresh within the rounds.
fn check_envelope(p: &str, v: &Value) {
    assert_eq!(v["perm_source"], "synced", "{p}: {v}");
    assert!(v["perm_as_of"].is_string(), "{p}: {v}");
    let st = v["perm_staleness_s"].as_u64().unwrap();
    assert!(
        st <= SWEEP_S.max(USER_S) * 3 + 10,
        "{p}: perm_staleness_s {st} beyond the permission rounds"
    );
}

/// Scenario 1 and 2 for one principal; mismatches as text.
fn matrix(q: &str, p: &str, exp: &Expected) -> Vec<String> {
    let mut bad = Vec::new();
    let want = exp.visible(p);
    let (v, got) = search(q, p, "lft_", "files");
    check_envelope(p, &v);
    for x in want.difference(&got) {
        bad.push(format!("{p}: missing {}@{}", x.0, x.1));
    }
    for x in got.difference(&want) {
        bad.push(format!("{p}: LEAK {}@{}", x.0, x.1));
    }
    if p == ANON {
        let hint = v["skipped"].to_string();
        if !hint.contains("host gerrit-e2e: not linked") {
            bad.push(format!("anon: no gerrit-e2e disclosure: {hint}"));
        }
    }
    // A search for a never-existing token is the baseline for hidden ones.
    let (none, _) = search(q, p, "lft_never_existed_zz", "files");
    for h in HOSTS {
        for (repo, refs) in universe(h) {
            let id = repo_id(h, repo);
            let vis: BTreeSet<&str> = refs
                .iter()
                .copied()
                .filter(|r| want.contains(&(id.clone(), r.to_string())))
                .collect();
            // list_refs: exactly the visible refs, or the uniform
            // unknown_repo of a nonexistent repo.
            let (st, lr) = call(q, p, "list_refs", json!({ "repo": id }));
            if vis.is_empty() {
                let ghost = format!("{id}-ghost");
                let (_, g) = call(q, p, "list_refs", json!({ "repo": ghost }));
                if st == 200
                    || lr.to_string().replace(&id, "R") != g.to_string().replace(&ghost, "R")
                {
                    bad.push(format!(
                        "{p}: list_refs {id} is not unknown_repo-uniform: {lr}"
                    ));
                }
            } else {
                check_envelope(p, &lr);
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
                    if st != 200 || !rf.to_string().contains(&tok(content_of(repo), "main")) {
                        bad.push(format!("{p}: read_file {id}@{r}: {st} {rf}"));
                    }
                } else if vis.is_empty() {
                    if rf["error"]["code"] != "unknown_repo" {
                        bad.push(format!("{p}: read_file {id}@{r} not unknown_repo: {rf}"));
                    }
                } else {
                    // A hidden ref answers like a nonexistent one.
                    let ghost = "refs/heads/ghost/never";
                    let (_, g) = call(
                        q,
                        p,
                        "read_file",
                        json!({"repo": id, "ref": ghost, "path": "README.md"}),
                    );
                    if rf.to_string().replace(r, "REF") != g.to_string().replace(ghost, "REF") {
                        bad.push(format!(
                            "{p}: read_file {id}@{r} differs from a ghost: {rf}"
                        ));
                    }
                }
            }
            // Every branch token: hits only on visible (repo, ref) pairs,
            // and a fully hidden token answers like one that never existed.
            for r in refs.iter().filter(|r| r.starts_with("refs/heads/")) {
                let t = tok(content_of(repo), r.trim_start_matches("refs/heads/"));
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

/// Push one commit with `body` to `host`'s core-api main (test-side git
/// over the TLS front; the credential travels in a header, never the URL).
fn push(s: &Stand, host: &str, n: usize, body: &str) {
    let repo = s.run.join("work/repos/core-api");
    let branch = format!("fresh-{host}");
    if n == 0 {
        git(&repo, &["checkout", "-q", "-B", &branch, "main"], &[]);
    } else {
        git(&repo, &["checkout", "-q", &branch], &[]);
    }
    std::fs::write(
        repo.join(format!("fresh-{host}-{n}.txt")),
        format!("{body}\n"),
    )
    .unwrap();
    git(&repo, &["add", "-A"], &[]);
    git(
        &repo,
        &["commit", "-q", "-m", &format!("fresh {host} {n}")],
        &[],
    );
    let ca = s.run.join("tls/ca.pem");
    let (url, header) = match host {
        "gitea" => (
            "https://127.0.0.1:18443/acme/core-api.git".to_string(),
            format!(
                "Authorization: token {}",
                std::fs::read_to_string(s.run.join("gitea.token"))
                    .unwrap()
                    .trim()
            ),
        ),
        _ => (
            "https://127.0.0.1:18444/a/core-api".to_string(),
            format!(
                "Authorization: Basic {}",
                b64(&format!("admin:{}", s.secret("GERRIT_ADMIN_PASSWORD")))
            ),
        ),
    };
    let envs = [
        ("GIT_CONFIG_COUNT", "2".to_string()),
        ("GIT_CONFIG_KEY_0", "http.sslCAInfo".to_string()),
        ("GIT_CONFIG_VALUE_0", ca.display().to_string()),
        ("GIT_CONFIG_KEY_1", "http.extraHeader".to_string()),
        ("GIT_CONFIG_VALUE_1", header),
    ];
    git(
        &repo,
        &["push", "-q", &url, &format!("{branch}:refs/heads/main")],
        &envs,
    );
}

fn b64(s: &str) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b = s.as_bytes();
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    let i = ((p * v.len() as f64).ceil() as usize).clamp(1, v.len()) - 1;
    v[i]
}

/// Seconds until `p` (and never `nonreader`) sees `t` on `repo`.
fn time_to_visible(q: &str, p: &str, nonreader: &str, t: &str, repo: &str, bound: Duration) -> f64 {
    let t0 = Instant::now();
    let mut i = 0u64;
    loop {
        let (_, hits) = search(q, p, t, "matches");
        if hits.iter().any(|h| h.0 == repo) {
            return t0.elapsed().as_secs_f64();
        }
        if i % 5 == 0 {
            let (_, nh) = search(q, nonreader, t, "matches");
            assert!(nh.is_empty(), "LEAK: {nonreader} sees {t}: {nh:?}");
        }
        i += 1;
        assert!(
            t0.elapsed() < bound,
            "{t} not searchable for {p} within {bound:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn host_api(method: &str, url: &str, user: &str, pw: &str, body: Option<&str>) -> u16 {
    let mut c = Command::new("curl");
    c.args([
        "-s",
        "-o",
        "/dev/null",
        "-w",
        "%{http_code}",
        "-X",
        method,
        "-u",
    ])
    .arg(format!("{user}:{pw}"));
    if let Some(b) = body {
        c.args(["-H", "Content-Type: application/json", "--data", b]);
    }
    let out = c.arg(url).output().unwrap();
    String::from_utf8(out.stdout).unwrap().parse().unwrap_or(0)
}

#[test]
#[ignore = "live Docker stand: LANTERNFISH_E2E=1 cargo test -p lanternfish-daemon --test e2e_stand -- --ignored"]
fn live_stand_end_to_end() {
    if std::env::var("LANTERNFISH_E2E").as_deref() != Ok("1") {
        eprintln!("skipped: set LANTERNFISH_E2E=1 to run the Docker end-to-end test");
        return;
    }
    let _serial = common::serial();
    let ok = Command::new("docker")
        .args(["info"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "LANTERNFISH_E2E=1 but Docker is not reachable");
    let data = std::env::var("LANTERNFISH_DATA").map_or_else(
        |_| PathBuf::from(std::env::var("HOME").unwrap()).join("lanternfish-data"),
        PathBuf::from,
    );
    let run = data
        .join("tmp/e2e")
        .join(format!("run-{}", std::process::id()));
    let before = others();
    let mut report = serde_json::Map::new();

    let t_up = Instant::now();
    let mut stand = Stand::up(run.clone());
    report.insert(
        "stand_up_and_seed_s".into(),
        json!(t_up.elapsed().as_secs_f64()),
    );
    let config = write_config(&stand);
    let t_start = Instant::now();
    let mut d: Daemon = spawn(&config, &[]);
    let q = d.wait_query(Duration::from_secs(300));
    report.insert(
        "first_serve_s".into(),
        json!(t_start.elapsed().as_secs_f64()),
    );
    let exp = Expected::load();

    // 1 + 2: the matrix and the leak probes, per principal.
    let t_m = Instant::now();
    let mut last = Vec::new();
    let settled = (0..12).any(|_| {
        last = USERS
            .iter()
            .chain([&ANON])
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
    report.insert("matrix_s".into(), json!(t_m.elapsed().as_secs_f64()));
    report.insert(
        "matrix_tool_calls".into(),
        json!(CALLS.load(std::sync::atomic::Ordering::Relaxed)),
    );

    // Carol cannot read core-api on either host: her answers must not
    // change at all while its main moves (differential leak check).
    let carol_before = (
        stable(search(&q, "carol", "lft_", "files").0),
        stable(
            call(
                &q,
                "carol",
                "list_refs",
                json!({"repo": repo_id("gitea", "web-app")}),
            )
            .1,
        ),
    );

    // 3: freshness. A reader sees each push; a non-reader never does.
    let nonce = std::process::id();
    let bound = Duration::from_secs(60);
    for h in HOSTS {
        let mut samples = Vec::new();
        for n in 0..8 {
            let t = format!("lft_fresh_{h}_{n}_{nonce}");
            push(&stand, h, n, &t);
            samples.push(time_to_visible(
                &q,
                "alice",
                "carol",
                &t,
                &repo_id(h, "core-api"),
                bound,
            ));
        }
        let mut s2 = samples.clone();
        report.insert(
            format!("push_to_searchable_{h}"),
            json!({"samples_s": samples, "p50_s": pct(&mut s2, 0.5), "p95_s": pct(&mut s2.clone(), 0.95),
                   "label": "non-gating (macOS dev box)"}),
        );
    }

    let carol_after = (
        stable(search(&q, "carol", "lft_", "files").0),
        stable(
            call(
                &q,
                "carol",
                "list_refs",
                json!({"repo": repo_id("gitea", "web-app")}),
            )
            .1,
        ),
    );
    assert_eq!(
        carol_before, carol_after,
        "a non-reader's answers changed while a hidden ref moved"
    );

    // 4: revocation on each host, timed from the host's answer.
    let d4 = Duration::from_secs(SWEEP_S + USER_S + CACHE_S + 20);
    let gitea_pw = stand.secret("GITEA_ADMIN_PASSWORD");
    let gerrit_pw = stand.secret("GERRIT_ADMIN_PASSWORD");
    let secret_tok = tok("ops-secrets", "main");
    for h in HOSTS {
        let id = repo_id(h, "ops-secrets");
        let (_, hits) = search(&q, "dave", &secret_tok, "matches");
        assert!(
            hits.iter().any(|x| x.0 == id),
            "dave reads {id} before revocation"
        );
        let st = match h {
            "gitea" => host_api(
                "DELETE",
                "http://127.0.0.1:18300/api/v1/repos/acme/ops-secrets/collaborators/dave",
                "stadmin",
                &gitea_pw,
                None,
            ),
            _ => host_api(
                "POST",
                "http://127.0.0.1:18480/a/groups/only-dave/members.delete",
                "admin",
                &gerrit_pw,
                Some(r#"{"members":["dave"]}"#),
            ),
        };
        assert!((200..300).contains(&st), "{h}: revoking dave answered {st}");
        let t0 = Instant::now();
        let secs = eventually(d4, &format!("dave loses {id} within the D4 bound"), || {
            let (_, hits) = search(&q, "dave", &secret_tok, "matches");
            (!hits.iter().any(|x| x.0 == id)).then(|| t0.elapsed().as_secs_f64())
        });
        // Nothing names the repo now, disclosures included.
        let (v, _) = search(&q, "dave", "lft_", "files");
        assert!(
            !v.to_string().contains(&id),
            "dave's answer names {id}: {v}"
        );
        report.insert(
            format!("revoke_{h}_s"),
            json!({"seconds": secs, "bound_s": d4.as_secs(), "label": "non-gating (macOS dev box)"}),
        );
    }

    // 5: teardown.
    d.kill9();
    drop(d);
    stand.down();
    assert_eq!(
        lf_e2e_containers(),
        "",
        "lf-e2e containers left after down.sh"
    );
    assert!(!run.exists(), "run directory {} left behind", run.display());
    assert_eq!(others(), before, "containers outside lf-e2e changed");

    let rep = Value::Object(report);
    eprintln!("E2E_REPORT {rep}");
    if let Ok(p) = std::env::var("LF_E2E_REPORT") {
        std::fs::write(p, serde_json::to_string_pretty(&rep).unwrap()).unwrap();
    }
}

fn tail(d: &Daemon) -> String {
    let l = d.log.lock().unwrap();
    let lines: Vec<&str> = l.lines().filter(|x| !x.contains("index_phase")).collect();
    lines[lines.len().saturating_sub(40)..].join("\n")
}
