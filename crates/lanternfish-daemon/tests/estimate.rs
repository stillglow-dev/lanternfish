//! `lanternfish-daemon estimate` (R95, `docs/design/estimator.md` §7): the
//! self-checks against figures the docs state, the offline inputs (the
//! stand's listing pages, a generated inventory, a facts file exercising
//! each default), the account keying, and the binary's two guarantees:
//! no secret from the config in any output, and no connection to any host.

use std::io::ErrorKind;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use lanternfish_daemon::bbc::BBC_TARGETED_MAX;
use lanternfish_daemon::config::Config;
use lanternfish_daemon::estimate::{
    self, INDEX_PER_BLOB_BYTE, INDEX_RATIO_ALL_REFS, INDEX_RATIO_CAPPED, Inputs, Report, SweepBand,
    disk_total_gib, full_cycle_minutes, sweep_band, sweep_calls, sweep_calls_per_hour,
};
use lanternfish_scm::model::UnixMillis;

const GIB: u64 = 1 << 30;
/// 2026-12-01T00:00:00Z.
const NOW: UnixMillis = UnixMillis(1_764_547_200_000);

/// Distinctive secret bodies: none may appear in any output.
const SECRETS: [&str; 4] = [
    "lfsecret-perms-5d1e7c",
    "lfsecret-inv-a93b20",
    "lfsecret-user-0c44f1",
    "lfsecret-tokens-77e2aa",
];

fn secret(dir: &Path, name: &str, body: &str) -> String {
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    p.display().to_string()
}

/// A Bitbucket Cloud config like the `ops/pilot` template: an API token for the
/// perms role, an access token for the inventory (unless `same_secret`),
/// `bbc_extra` appended to `[host.bbc]`, `top` before the first table.
fn config_text(dir: &Path, base: &str, same_secret: bool, bbc_extra: &str, top: &str) -> String {
    let perms = secret(dir, "perms", &format!("{}\n", SECRETS[0]));
    let inv = if same_secret {
        String::new()
    } else {
        format!(
            "[host.bbc.inventory_identity]\ncred_kind = \"access_token\"\nsecret = \"file:{}\"\n",
            secret(dir, "inv", &format!("{}\n", SECRETS[1]))
        )
    };
    format!(
        r#"
data_dir = "{data}"
roles = ["sync"]
{top}

[serve]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{tokens}"

[perms]
repo_sweep_interval_s = 300

[[host]]
id = "bbc"
kind = "bbc"
base_url = "{base}"

[host.sync_identity]
cred_kind = "api_token"
secret = "file:{perms}"

[host.bbc]
workspaces = ["acme"]
git_base = "{base}"
{bbc_extra}

{inv}

[[host.bbc.user_token]]
account = "{{a1000000-0000-4000-8000-0000000000a1}}"
secret = "file:{user}"

[[principal]]
id = "alice"
links = {{ bbc = {{ id = "{{a1000000-0000-4000-8000-0000000000a1}}" }} }}
"#,
        data = dir.join("data").display(),
        tokens = secret(
            dir,
            "tokens.json",
            &format!("{{\"tokens\":[],\"note\":\"{}\"}}", SECRETS[3])
        ),
        user = secret(dir, "user", &format!("{}\n", SECRETS[2])),
    )
}

fn config(dir: &Path, same_secret: bool, bbc_extra: &str, top: &str) -> Config {
    parsed(&config_text(dir, API, same_secret, bbc_extra, top))
}

fn parsed(text: &str) -> Config {
    let c = Config::parse(text).unwrap();
    c.validate().unwrap();
    c
}

const API: &str = "https://api.bbc.example.test";

/// A policy file in `dir`, set on the config's host.
fn with_policy(c: &mut Config, dir: &Path, toml: &str) {
    let p = dir.join("policy.toml");
    std::fs::write(&p, toml).unwrap();
    c.hosts[0].policy_file = Some(p);
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6 * b.abs().max(1.0)
}

/// One complete listing page of `n` repos named `acme/r<i>`.
fn page(n: usize, private: bool, size: Option<u64>, updated: Option<&str>) -> serde_json::Value {
    ws_page("acme", 0, n, private, size, updated)
}

/// One complete listing page of `n` repos of workspace `ws`, uuids from
/// `start`.
fn ws_page(
    ws: &str,
    start: usize,
    n: usize,
    private: bool,
    size: Option<u64>,
    updated: Option<&str>,
) -> serde_json::Value {
    let values: Vec<serde_json::Value> = (start..start + n)
        .map(|i| {
            let mut v = serde_json::json!({
                "type": "repository",
                "uuid": format!("{{c0000000-0000-4000-8000-{i:012x}}}"),
                "full_name": format!("{ws}/r{i}"),
                "is_private": private,
            });
            if let Some(s) = size {
                v["size"] = s.into();
            }
            if let Some(u) = updated {
                v["updated_on"] = u.into();
            }
            v
        })
        .collect();
    serde_json::json!({"pagelen": 100, "page": 1, "size": n, "values": values})
}

fn run(c: &Config, inventory: &serde_json::Value, facts: Option<&str>) -> Report {
    estimate::estimate(&Inputs {
        config: c,
        host: None,
        inventory: inventory.to_string().as_bytes(),
        facts,
        perm_size: None,
        now: NOW,
        top: 0,
    })
    .unwrap()
}

fn central(r: &Report, id: &str) -> f64 {
    let l = r
        .line(id)
        .unwrap_or_else(|| panic!("no line {id}:\n{}", r.text()));
    l.value
        .central
        .unwrap_or_else(|| panic!("{id} has no central value:\n{}", r.text()))
}

fn verdict(r: &Report, id: &str) -> String {
    r.verdict(id)
        .unwrap_or_else(|| panic!("no verdict {id}:\n{}", r.text()))
        .to_string()
}

// ------------------------------------------------------------ self-checks

/// `operator-guide.md` §6.2: "T1 example: 46 + 56 + 5 + 20 ≈ 127 GB"
/// (its 0.6 index ratio and a 20 GB floor).
#[test]
fn disk_total_reproduces_the_guides_t1_example() {
    let total = disk_total_gib(46.32, 0.6 * 46.32, 20.0);
    assert_eq!(total.round(), 127.0, "{total}");
}

/// R111's thresholds (`status/r111-bbc-listing-sweep.md`): a listing of
/// P pages costs 2P - 1 calls (page n is read again after page n + 1),
/// one page costs 1. At 800 metered calls an hour: P <= 33 fits at 300 s,
/// P <= 100 at 900 s; at 1,000/h and 300 s, P <= 42; one sweep of P >= 401
/// pages is more than any round can spend.
#[test]
fn sweep_thresholds_reproduce_r111() {
    let per_hour = |rows, interval| sweep_calls_per_hour(rows, 100, interval);
    assert_eq!(per_hour(100.0, 3600), 1.0);
    assert_eq!(per_hour(250.0, 3600), 5.0);
    assert!(per_hour(3_300.0, 300) <= 800.0 && per_hour(3_400.0, 300) > 800.0);
    assert!(per_hour(10_000.0, 900) <= 800.0 && per_hour(10_100.0, 900) > 800.0);
    assert!(per_hour(4_200.0, 300) <= 1000.0 && per_hour(4_300.0, 300) > 1000.0);
    // One sweep's calls against the most one round can spend (800).
    assert!(per_hour(40_000.0, 3600) <= 800.0 && per_hour(40_100.0, 3600) > 800.0);
}

/// S2: 500 repos, one call a poll, 800/h, no listings: about 38 min; with
/// 60/h of listings and 10 % of polls fetching, about 45 min (§5.4).
#[test]
fn poll_cycle_reproduces_s2() {
    let m = full_cycle_minutes(500.0, 1.0, 800.0, 0.0);
    assert!((m - 37.5).abs() < 0.1, "{m}");
    let m = full_cycle_minutes(500.0, 1.1, 800.0, 60.0);
    assert!((m - 44.6).abs() < 0.1, "{m}");
}

/// I2's acceptance: the capped ratio predicts T0's and T1's measured index
/// within 2× (`operator-guide.md` §6.1: T0 3.21 GiB → 1.84 GB, T1 46.32
/// GiB → 23.3 GB).
#[test]
fn capped_index_ratio_predicts_t0_and_t1_within_2x() {
    for (mirrors_gib, index_gb) in [(3.21, 1.84), (46.32, 23.3)] {
        let measured_gib = index_gb * 1e9 / GIB as f64;
        // The predictions: low and central (the high, 3x, is a bound for
        // young repos, not a prediction of these long-history corpora).
        for r in [INDEX_RATIO_CAPPED.0, INDEX_RATIO_CAPPED.1] {
            let q = r * mirrors_gib / measured_gib;
            assert!((0.5..=2.0).contains(&q), "{mirrors_gib}: {q}");
        }
    }
}

/// The end-to-end sweep verdict turns at R111's threshold: 42 private repos
/// x 100 readers (42 pages, 83 calls, 12 sweeps an hour) is within
/// 1,000/h, 43 is over it.
#[test]
fn sweep_verdict_turns_at_the_r111_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), false, "", "");
    let under = run(
        &c,
        &page(42, true, Some(GIB), None),
        Some("members = 100\n"),
    );
    assert!(central(&under, "sweep.calls_per_hour") <= 1000.0);
    assert!(
        verdict(&under, "sweep").starts_with("over the 80 % target"),
        "{}",
        under.text()
    );
    let over = run(
        &c,
        &page(43, true, Some(GIB), None),
        Some("members = 100\n"),
    );
    assert!(central(&over, "sweep.calls_per_hour") > 1000.0);
    assert!(
        verdict(&over, "sweep").starts_with("over the allowance"),
        "{}",
        over.text()
    );
    let fits = run(&c, &page(10, true, Some(GIB), None), Some("members = 10\n"));
    assert!(
        verdict(&fits, "sweep").starts_with("fits"),
        "{}",
        fits.text()
    );
}

/// The poll cycle of 500 idle repos with the config's own listing cost
/// (5 pages, 9 calls with R111's re-reads, every 300 s = 108/h): 500 / 692 h.
#[test]
fn poll_cycle_of_a_generated_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), false, "", "");
    let old = Some("2025-01-01T00:00:00+00:00");
    let r = run(&c, &page(500, true, Some(GIB / 10), old), None);
    let m = central(&r, "polls.full_cycle");
    assert!((m - 500.0 / 692.0 * 60.0).abs() < 0.1, "{m}\n{}", r.text());
    assert!(central(&r, "rest.inventory.listings") == 108.0);
}

/// R83 (`location-check-cost.md` §3.5): a quiet poll that a listing
/// confirms costs no REST call, but a repo polled less often than
/// `confirm_lag_max_s` minus the listing interval forces G at its quiet
/// polls, one `GetRepo` each. A fetching poll costs 2 either way.
#[test]
fn quiet_polls_cost_a_read_only_when_slower_than_the_confirmation_lag() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), false, "", "");
    let one = |cpd: u32| {
        let facts = format!("[repo.\"acme/r0\"]\nchanges_per_day = {cpd}\n");
        run(&c, &page(1, true, Some(GIB / 10), None), Some(&facts))
    };
    // Idle: a poll every 2.6 h, past the 45 min line, so each one is a G.
    let r = one(0);
    let polls = central(&r, "polls.per_hour");
    assert!(polls > 0.0, "{}", r.text());
    assert!(
        close(central(&r, "rest.inventory.polls"), polls),
        "an idle repo: one read a poll\n{}",
        r.text()
    );
    // One change an hour: a poll every 5 min, always listing-confirmed.
    let r = one(24);
    let fetches = central(&r, "polls.fetches_per_hour");
    assert!(fetches > 0.0 && central(&r, "polls.per_hour") > fetches);
    assert!(
        close(central(&r, "rest.inventory.polls"), 2.0 * fetches),
        "a busy repo: 2 a fetching poll, 0 a quiet one\n{}",
        r.text()
    );
}

// ------------------------------------------------------------ offline inputs

/// The stand's own listing pages (the inventory identity's, unfiltered),
/// as the operator would save them, with a declared synthetic `size` on
/// three of the four repos.
#[test]
fn stand_listing_pages_with_declared_sizes() {
    let stand: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../lanternfish-scm/tests/fixtures/bbcloud/stand.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let mut pages: Vec<serde_json::Value> = stand["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| {
            e["sudo"] == "inv"
                && e["path"]
                    .as_str()
                    .is_some_and(|p| p.contains("?pagelen=2&sort=created_on&page="))
                && e["body"]["values"].is_array()
        })
        .map(|e| e["body"].clone())
        .collect();
    assert_eq!(pages.len(), 3);
    let mut sized = 0;
    for p in &mut pages {
        for v in p["values"].as_array_mut().unwrap() {
            if v["full_name"] != "acme/lib" {
                v["size"] = (2 * GIB).into();
                sized += 1;
            }
        }
    }
    assert_eq!(sized, 3);
    let dir = tempfile::tempdir().unwrap();
    let c = parsed(&config_text(dir.path(), API, false, "", "").replace(
        "workspaces = [\"acme\"]",
        "workspaces = [\"acme\", \"beta\"]",
    ));
    let r = run(&c, &serde_json::Value::Array(pages), Some("members = 5\n"));
    // The stand's acme page 1 links page 2, which is in the file: complete.
    assert!(
        r.disclosures
            .iter()
            .all(|d| !d.contains("listing incomplete")),
        "{:?}",
        r.disclosures
    );
    assert_eq!(r.inputs.repos, 4, "{}", r.text());
    assert_eq!(r.inputs.private, 3);
    assert_eq!(r.inputs.without_size, 1);
    // Mirrors: 6 GiB known, one repo unknown: "at least".
    let m = r.line("disk.mirrors").unwrap();
    assert_eq!(m.value.low, 6.0);
    assert_eq!(m.value.central, None, "{}", r.text());
    assert!(
        r.disclosures
            .iter()
            .any(|d| d.contains("disk unknown for 1 repo")),
        "{:?}",
        r.disclosures
    );
    assert!(r.text().contains("at least"), "{}", r.text());
    // The sweep: 3 private repos × 5 members = 15 rows, one page in
    // each of the two workspaces' listings: 2 calls.
    assert_eq!(central(&r, "sweep.rows"), 15.0);
    assert_eq!(central(&r, "sweep.pages"), 2.0);
}

/// No facts: every default is stated, the sweep is not estimable, the
/// inventory limit is the unscaled 1,000/h, two accounts are assumed.
#[test]
fn no_facts_states_each_default() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), false, "", "");
    let r = run(&c, &page(20, true, Some(GIB), None), None);
    assert!(r.line("sweep.calls_per_hour").is_none());
    assert!(
        verdict(&r, "sweep").contains("not estimable"),
        "{}",
        r.text()
    );
    let d = r.defaults.join("\n");
    for needle in ["members", "plan", "accounts", "changes_per_day", "readers"] {
        assert!(d.contains(needle), "{needle} not in defaults:\n{d}");
    }
    assert_eq!(r.accounts.len(), 2, "{:?}", r.accounts);
    assert!(r.accounts.iter().all(|a| a.limit_per_hour == 1000.0));
    // The default policy indexes every branch and tag: no central index.
    assert_eq!(r.line("disk.index").unwrap().value.central, None);
}

/// A facts file using each fact: a capped policy narrows the index, a
/// readers figure tightens E, per-repo facts override, the scaled plan is
/// checked against the config.
#[test]
fn facts_and_a_capped_policy_narrow_the_figures() {
    let dir = tempfile::tempdir().unwrap();
    let policy = dir.path().join("policy.toml");
    std::fs::write(&policy, "[default.refs]\nmax_refs = 8\n").unwrap();
    let mut c = config(dir.path(), false, "scaled_rest_per_hour = 5000", "");
    c.hosts[0].policy_file = Some(policy);
    let facts = r#"
plan = "premium"
paid_users = 300
members = 50
readers_per_repo = 4
inventory_account = "svc-inventory"
perms_account = "svc-perms"

[repo."acme/r0"]
readers = 40
changes_per_day = 24
"#;
    let r = run(&c, &page(10, true, Some(GIB), None), Some(facts));
    // 9 × 4 + 40.
    assert_eq!(central(&r, "sweep.rows"), 76.0, "{}", r.text());
    let idx = r.line("disk.index").unwrap();
    assert!((central(&r, "disk.index") - 10.0 * INDEX_RATIO_CAPPED.1).abs() < 1e-9);
    // M2: the capped high is a real upper bound, 3x [I] (a young repo's
    // mirror is about zlib'd HEAD), not the measured corpora's 0.6x.
    assert!(close(idx.value.high.unwrap(), 10.0 * 3.0), "{}", r.text());
    // The mirror term's high carries the uncalibrated size's margin, 1.5x.
    let m = r.line("disk.mirrors").unwrap().value;
    assert!(
        close(m.central.unwrap(), 10.0) && close(m.high.unwrap(), 15.0),
        "{m:?}"
    );
    let inv = r.accounts.iter().find(|a| a.role == "inventory").unwrap();
    assert_eq!(inv.limit_per_hour, 5000.0);
    // Premium, 300 paid users: 1,000 + 10 × 200 = 3,000/h, below the
    // configured 5,000: disclosed.
    assert!(
        r.disclosures
            .iter()
            .any(|d| d.contains("3000") && d.contains("scaled_rest_per_hour")),
        "{:?}",
        r.disclosures
    );
    assert!(r.defaults.iter().all(|d| !d.contains("members")));
}

/// R97: an all-refs index follows the logical size of unique indexable
/// blobs, so a per-repo `blob_bytes` replaces the 0.5x to 10.3x mirror
/// range with a central figure; a repo without it keeps the range.
#[test]
fn blob_bytes_narrow_an_all_refs_index() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), false, "", "");
    let inv = page(2, true, Some(GIB), None);
    let only_mirrors = run(&c, &inv, None);
    let wide = only_mirrors.line("disk.index").unwrap().value;
    // H2: without blob_bytes an all-refs index has no high: "at least".
    assert_eq!(wide.central, None);
    assert_eq!(wide.high, None, "{}", only_mirrors.text());
    assert!(close(wide.low, 2.0 * INDEX_RATIO_ALL_REFS));
    assert!(only_mirrors.text().contains("at least"));

    let both = "[repo.\"acme/r0\"]\nblob_bytes = 10737418240\n\n[repo.\"acme/r1\"]\nblob_bytes = 10737418240\n";
    let r = run(&c, &inv, Some(both));
    let v = r.line("disk.index").unwrap().value;
    // M1: a fresh full mirror's indexable share is about 0.95 (R97), times
    // the idx share 1.079; the low is T1-refs' 0.46.
    assert!(
        close(v.central.unwrap(), 20.0 * 0.95 * 1.079),
        "{}",
        r.text()
    );
    assert!(close(v.low, 20.0 * 0.46 * 1.079));
    assert!(close(v.high.unwrap(), 20.0 * INDEX_PER_BLOB_BYTE.2));
    assert!(
        r.defaults.iter().all(|d| !d.contains("blob_bytes")),
        "{:?}",
        r.defaults
    );

    let one = "[repo.\"acme/r0\"]\nblob_bytes = 10737418240\n";
    let r = run(&c, &inv, Some(one));
    let v = r.line("disk.index").unwrap().value;
    assert_eq!(v.central, None, "{}", r.text());
    assert!(
        r.defaults
            .iter()
            .any(|d| d.contains("blob_bytes") && d.contains("1 repos"))
    );
}

/// One account behind both roles (R96): the same label in the facts adds
/// both demands into one allowance even though the daemon meters two
/// buckets; the same secret is one account whatever the labels say.
#[test]
fn budgets_are_keyed_on_account() {
    // Two API tokens (R96's case: an access token is its own account).
    let dir = tempfile::tempdir().unwrap();
    let text = config_text(dir.path(), API, false, "", "")
        .replace("cred_kind = \"access_token\"", "cred_kind = \"api_token\"");
    let c = Config::parse(&text).unwrap();
    c.validate().unwrap();
    let facts = "members = 10\ninventory_account = \"svc\"\nperms_account = \"svc\"\n";
    let r = run(
        &c,
        &page(30, true, Some(GIB), Some("2025-01-01T00:00:00+00:00")),
        Some(facts),
    );
    assert_eq!(r.accounts.len(), 1, "{:?}", r.accounts);
    let a = &r.accounts[0];
    assert_eq!(a.limit_per_hour, 1000.0);
    let both = central(&r, "rest.inventory.total") + central(&r, "sweep.calls_per_hour");
    assert!((a.demand.central.unwrap() - both).abs() < 1e-6);
    assert!(
        r.disclosures
            .iter()
            .any(|d| d.contains("R96") && d.contains("first credential check")),
        "{:?}",
        r.disclosures
    );

    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), true, "", "");
    let facts = "members = 10\ninventory_account = \"a\"\nperms_account = \"b\"\n";
    let r = run(
        &c,
        &page(30, true, Some(GIB), Some("2025-01-01T00:00:00+00:00")),
        Some(facts),
    );
    assert_eq!(r.accounts.len(), 1, "{:?}", r.accounts);
    assert!(
        r.disclosures.iter().any(|d| d.contains("one secret")),
        "{:?}",
        r.disclosures
    );
}

/// Repos over the mirror ceiling are listed apart, not in the index.
#[test]
fn oversize_repos_are_listed_apart() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), false, "", "");
    let mut inv = page(3, true, Some(GIB), None);
    inv["values"][0]["size"] = (60 * GIB).into();
    let r = run(&c, &inv, None);
    assert_eq!(r.inputs.over_cap, 1, "{}", r.text());
    assert!(r.line("disk.index").unwrap().value.low <= 2.0 * 0.5 + 1e-9);
}

/// A row without a uuid or full name refuses the inventory, as the
/// adapter's listing does; the error names the position, not the row.
#[test]
fn rows_without_identity_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), false, "", "");
    let mut inv = page(2, true, None, None);
    inv["values"][1]
        .as_object_mut()
        .unwrap()
        .remove("full_name");
    let e = estimate::estimate(&Inputs {
        config: &c,
        host: None,
        inventory: inv.to_string().as_bytes(),
        facts: None,
        perm_size: None,
        now: NOW,
        top: 0,
    })
    .unwrap_err();
    assert!(format!("{e:#}").contains("row 2"), "{e:#}");
}

// ------------------------------------------------------------ the binary

fn bin(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
        .arg("estimate")
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(dir)
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// Every output of the command (text, `--json`, `--top`, and its errors)
/// holds no secret of the config, and the command never connects to the
/// configured host: its API and git origin are a local listener that must
/// see no connection.
#[test]
fn binary_prints_no_secret_and_opens_no_connection() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!(
        "https://127.0.0.1:{}",
        listener.local_addr().unwrap().port()
    );
    let cfg = d.join("lanternfish.toml");
    std::fs::write(&cfg, config_text(d, &base, false, "", "")).unwrap();
    let inv = d.join("repos.json");
    std::fs::write(
        &inv,
        page(5, true, Some(GIB), Some("2026-11-30T12:00:00+00:00")).to_string(),
    )
    .unwrap();
    let facts = d.join("facts.toml");
    std::fs::write(&facts, "members = 10\n").unwrap();
    let bad_inv = d.join("bad.json");
    std::fs::write(&bad_inv, "{\"values\":[{\"uuid\":\"x\"}]}").unwrap();
    let bad_facts = d.join("bad.toml");
    std::fs::write(&bad_facts, "members = \"lfsecret-perms-5d1e7c\"\n").unwrap();

    let c = cfg.to_str().unwrap();
    let i = inv.to_str().unwrap();
    let f = facts.to_str().unwrap();
    let runs: Vec<(Vec<&str>, bool)> = vec![
        (vec!["--config", c, "--inventory", i], true),
        (vec!["--config", c, "--inventory", i, "--facts", f], true),
        (
            vec!["--config", c, "--inventory", i, "--facts", f, "--json"],
            true,
        ),
        (
            vec!["--config", c, "--inventory", i, "--facts", f, "--top", "3"],
            true,
        ),
        (
            vec!["--config", c, "--inventory", bad_inv.to_str().unwrap()],
            false,
        ),
        (
            vec![
                "--config",
                c,
                "--inventory",
                i,
                "--facts",
                bad_facts.to_str().unwrap(),
            ],
            false,
        ),
    ];
    for (args, ok) in runs {
        let (success, out) = bin(d, &args);
        assert_eq!(success, ok, "{args:?}:\n{out}");
        for s in SECRETS {
            assert!(!out.contains(s), "LEAK {s} in {args:?}:\n{out}");
        }
        if ok {
            assert!(out.contains("K10"), "{out}");
        }
    }
    let (_, json) = bin(d, &["--config", c, "--inventory", i, "--json"]);
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(v["lines"].is_array(), "{json}");

    // No connection reached the configured host.
    listener.set_nonblocking(true).unwrap();
    match listener.accept() {
        Err(e) if e.kind() == ErrorKind::WouldBlock => {}
        other => panic!("estimate connected to the configured host: {other:?}"),
    }
    // Control: the listener does see a connection.
    let _s = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(listener.accept().is_ok());
}

/// The estimate path names no transport, host client or sync machinery:
/// it cannot reach a host because it has no code that would.
#[test]
fn estimate_path_builds_no_transport() {
    let src =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/estimate.rs")).unwrap();
    let main =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/main.rs")).unwrap();
    let arm = main
        .split("Cmd::Estimate {")
        .nth(1)
        .expect("the estimate arm")
        .split("Cmd::")
        .next()
        .unwrap();
    for (what, text) in [("estimate.rs", src.as_str()), ("main.rs arm", arm)] {
        for banned in [
            "Transport",
            "ureq",
            "HostSync",
            "BbcHost",
            "TcpStream",
            "run::",
            "Store::open",
            "check_startup_files",
            "preflight",
            "log::",
            "Config::load(",
            "std::net",
            "Command",
            "UdpSocket",
        ] {
            assert!(!text.contains(banned), "{what} names {banned}");
        }
    }
}

// ------------------------------------------------------------ R95 review

fn has(r: &Report, needle: &str) -> bool {
    r.disclosures.iter().any(|d| d.contains(needle))
}

/// Every fleet-wide figure of `r` is a lower bound: no central value
/// claims to cover the fleet, and no verdict says it fits.
fn all_at_least(r: &Report) {
    for id in [
        "disk.mirrors",
        "disk.total",
        "first_sync.rest_hours",
        "first_sync.total_hours",
        "rest.inventory.listings",
        "rest.inventory.total",
        "polls.per_hour",
        "sweep.rows",
        "sweep.calls_per_hour",
    ] {
        let l = r
            .line(id)
            .unwrap_or_else(|| panic!("no {id}:\n{}", r.text()));
        assert_eq!(l.value.central, None, "{id} has a central:\n{}", r.text());
        assert_eq!(l.value.high, None, "{id} has a high:\n{}", r.text());
    }
    for a in &r.accounts {
        assert_eq!(a.demand.central, None, "{a:?}");
        assert!(!a.verdict.starts_with("within"), "{a:?}");
    }
    for v in ["sweep", "polls"] {
        let t = verdict(r, v);
        assert!(
            !t.starts_with("fits") && !t.starts_with("within"),
            "{v}: {t}"
        );
    }
}

/// HIGH-1: the first page of a listing saved alone (its `next` not in the
/// file, its total above the rows read) is a lower bound, never the fleet.
#[test]
fn a_partial_listing_is_at_least_and_names_the_gap() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), false, "", "");
    let mut p = page(1, true, Some(GIB), None);
    p["size"] = 250.into();
    p["next"] = format!("{API}/2.0/repositories/acme?page=2").into();
    let r = run(&c, &p, Some("members = 10\n"));
    assert!(
        has(&r, "listing incomplete") && has(&r, "acme") && has(&r, "1 of 250"),
        "{:?}",
        r.disclosures
    );
    all_at_least(&r);

    // A `next` link with its page in the file is complete.
    let mut p1 = ws_page("acme", 0, 1, true, Some(GIB), None);
    p1["size"] = 2.into();
    p1["next"] = format!("{API}/2.0/repositories/acme?pagelen=1&page=2").into();
    let mut p2 = ws_page("acme", 1, 1, true, Some(GIB), None);
    p2["page"] = 2.into();
    p2["size"] = 2.into();
    let r = run(&c, &serde_json::json!([p1, p2]), Some("members = 10\n"));
    assert!(!has(&r, "listing incomplete"), "{:?}", r.disclosures);
    assert_eq!(central(&r, "disk.mirrors"), 2.0);

    // Only a `next` link (no total): still incomplete.
    let mut p = page(3, true, Some(GIB), None);
    p.as_object_mut().unwrap().remove("size");
    p["next"] = format!("{API}/2.0/repositories/acme?page=2").into();
    let r = run(&c, &p, Some("members = 10\n"));
    assert!(has(&r, "listing incomplete"), "{:?}", r.disclosures);
    all_at_least(&r);
}

/// HIGH-1: a configured workspace with no rows makes the figures lower
/// bounds; rows of a workspace the config does not have are excluded.
#[test]
fn workspaces_are_matched_against_the_config() {
    let dir = tempfile::tempdir().unwrap();
    let c = parsed(&config_text(dir.path(), API, false, "", "").replace(
        "workspaces = [\"acme\"]",
        "workspaces = [\"acme\", \"beta\"]",
    ));
    let r = run(&c, &page(5, true, Some(GIB), None), Some("members = 10\n"));
    assert!(
        has(&r, "listing incomplete") && has(&r, "beta"),
        "{:?}",
        r.disclosures
    );
    all_at_least(&r);

    let c = config(dir.path(), false, "", "");
    let inv = serde_json::json!([
        page(5, true, Some(GIB), None),
        ws_page("other", 100, 3, true, Some(GIB), None)
    ]);
    let r = run(&c, &inv, Some("members = 10\n"));
    assert_eq!(r.inputs.repos, 5, "{}", r.text());
    assert_eq!(r.inputs.excluded, 3);
    assert!(
        has(&r, "3 repos") && has(&r, "not configured"),
        "{:?}",
        r.disclosures
    );
    assert_eq!(central(&r, "disk.mirrors"), 5.0);
}

/// MEDIUM-5 (mutations 1, 8, 12, 15, 21): the disk total through the
/// estimate, with the compaction reserve, the mirror cap, the default
/// floor and the unknown-index rule.
#[test]
fn disk_figures_are_pinned_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path(), false, "", "");
    with_policy(
        &mut c,
        dir.path(),
        "[default.refs]\nmax_refs = 8\n\n[default.budget]\nmax_mirror_bytes = \"2GiB\"\n",
    );
    // 4 repos of 1 GiB: mirrors 4, index 4 x 0.57, total
    // 1.1 x 4 + 2 x 2.28 + 70 (the default floor).
    let r = run(&c, &page(4, true, Some(GIB), None), None);
    assert!(close(central(&r, "disk.index"), 4.0 * 0.57), "{}", r.text());
    assert!(
        close(
            central(&r, "disk.total"),
            1.1 * 4.0 + 2.0 * 4.0 * 0.57 + 70.0
        ),
        "{}",
        r.text()
    );
    assert!(close(central(&r, "disk.floor"), 70.0));

    // The cap: a 3 GiB repo over the 2 GiB cap counts 2 in the mirrors.
    let mut inv = page(2, true, Some(GIB / 2), None);
    inv["values"][1]["size"] = (3 * GIB).into();
    let r = run(&c, &inv, None);
    assert!(close(central(&r, "disk.mirrors"), 2.5), "{}", r.text());
    assert_eq!(r.inputs.over_cap, 1);

    // A capped repo ignores blob_bytes (its refs are capped, not all).
    let facts = "[repo.\"acme/r0\"]\nblob_bytes = 10737418240\n";
    let r = run(&c, &page(1, true, Some(GIB), None), Some(facts));
    assert!(close(central(&r, "disk.index"), 0.57), "{}", r.text());

    // A repo with no size and no blob_bytes: the index is "at least".
    let mut inv = page(2, true, Some(GIB), None);
    inv["values"][1].as_object_mut().unwrap().remove("size");
    let r = run(&c, &inv, None);
    assert_eq!(r.line("disk.index").unwrap().value.central, None);
    assert_eq!(r.line("disk.total").unwrap().value.central, None);
}

/// MEDIUM-5 (mutations 16, 17): a REST-bound first sync. 2,000 small
/// repos, 20 listing pages (39 calls with R111's re-reads) every 300 s
/// (468/h): 4,000 calls at 332/h.
#[test]
fn a_rest_bound_first_sync_is_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path(), false, "", "");
    with_policy(&mut c, dir.path(), "[default.refs]\nmax_refs = 8\n");
    let r = run(&c, &page(2000, true, Some(1 << 20), None), None);
    let rest = 4000.0 / (800.0 - 468.0);
    assert!(
        close(central(&r, "first_sync.rest_hours"), rest),
        "{}",
        r.text()
    );
    let total = r.line("first_sync.total_hours").unwrap().value;
    assert!(total.low >= rest - 1e-9, "{}", r.text());
    assert!(
        close(
            total.central.unwrap(),
            rest + central(&r, "first_sync.index_hours")
        ),
        "{}",
        r.text()
    );
    assert!(verdict(&r, "first_sync").starts_with("REST-bound"));
}

/// MEDIUM-5 (mutations 10, 13, 18) and LOW-2: listings follow the shorter
/// of the two intervals and page per workspace; an unknown `is_private`
/// is swept; one secret's sweep is on the inventory's budget.
#[test]
fn rest_demand_is_pinned_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let text = config_text(dir.path(), API, false, "", "")
        .replace(
            "repo_sweep_interval_s = 300",
            "repo_sweep_interval_s = 300\nuser_sync_interval_s = 60",
        )
        .replace(
            "workspaces = [\"acme\"]",
            "workspaces = [\"acme\", \"beta\"]",
        );
    let c = parsed(&text);
    // 101 + 1 repos: 2 + 1 pages a listing (per workspace), 3 + 1 calls
    // with R111's re-read, 60 listings an hour.
    let inv = serde_json::json!([
        page(101, true, Some(GIB), Some("2025-01-01T00:00:00+00:00")),
        ws_page(
            "beta",
            500,
            1,
            true,
            Some(GIB),
            Some("2025-01-01T00:00:00+00:00")
        )
    ]);
    let r = run(&c, &inv, None);
    assert!(
        close(central(&r, "rest.inventory.listings"), 4.0 * 60.0),
        "{}",
        r.text()
    );

    // An unknown is_private is counted as private.
    let mut p = page(4, true, Some(GIB), None);
    for v in p["values"].as_array_mut().unwrap() {
        v.as_object_mut().unwrap().remove("is_private");
    }
    let c = config(dir.path(), false, "", "");
    let r = run(&c, &p, Some("members = 10\n"));
    assert_eq!(central(&r, "sweep.rows"), 40.0, "{}", r.text());

    // One secret: the sweep shares the inventory's budget. 100 idle
    // repos, 10 members: 10 pages, 19 calls x 12 = 228/h of sweep, 12/h
    // listings, 800/h metered: a full cycle of 100 / (800 - 12 - 228) h.
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), true, "", "");
    let r = run(
        &c,
        &page(100, true, Some(GIB), Some("2025-01-01T00:00:00+00:00")),
        Some("members = 10\n"),
    );
    assert!(
        close(
            central(&r, "polls.full_cycle"),
            100.0 / (800.0 - 12.0 - 228.0) * 60.0
        ),
        "{}",
        r.text()
    );
}

/// LOW-2: a repo with neither updated_on nor changes_per_day has unknown
/// activity, not none; the first-generation share is an upper bound.
#[test]
fn unknown_activity_is_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), false, "", "");
    let r = run(&c, &page(3, true, Some(GIB), None), None);
    assert_eq!(r.line("polls.per_hour").unwrap().value.central, None);
    assert_eq!(r.line("rest.inventory.total").unwrap().value.central, None);
    let g = r.line("first_sync.first_generation").unwrap();
    assert!(g.label.contains("at most"), "{}", g.label);
}

/// MEDIUM-4 (R87 L4, R96): the account keying of main's buckets.
#[test]
fn accounts_follow_the_daemons_buckets() {
    let limits = |r: &Report| {
        r.accounts
            .iter()
            .map(|a| (a.role, a.limit_per_hour))
            .collect::<Vec<_>>()
    };
    // One secret for both roles: a raised perms limit is capped at the
    // documented 1000/h (R87 L4); a lowered one applies.
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), true, "perms_rest_per_hour = 5000", "");
    let r = run(&c, &page(3, true, Some(GIB), None), Some("members = 3\n"));
    assert_eq!(limits(&r), vec![("inventory+perms", 1000.0)]);
    let c = config(dir.path(), true, "perms_rest_per_hour = 500", "");
    let r = run(&c, &page(3, true, Some(GIB), None), Some("members = 3\n"));
    assert_eq!(limits(&r), vec![("inventory+perms", 500.0)]);

    // Separate tokens: the raised perms limit applies, unless a hooks
    // token shares the perms account (by secret or by label, R96).
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), false, "perms_rest_per_hour = 5000", "");
    let r = run(&c, &page(3, true, Some(GIB), None), Some("members = 3\n"));
    assert!(limits(&r).contains(&("perms", 5000.0)), "{:?}", limits(&r));
    let hooks_same_secret = format!(
        "perms_rest_per_hour = 5000\n\n[host.bbc.hooks_identity]\ncred_kind = \"api_token\"\nsecret = \"file:{}\"\n",
        dir.path().join("perms").display()
    );
    let c = config(dir.path(), false, &hooks_same_secret, "");
    let r = run(&c, &page(3, true, Some(GIB), None), Some("members = 3\n"));
    assert!(limits(&r).contains(&("perms", 1000.0)), "{:?}", limits(&r));
    let hooks_other = format!(
        "perms_rest_per_hour = 5000\n\n[host.bbc.hooks_identity]\ncred_kind = \"api_token\"\nsecret = \"file:{}\"\n",
        secret(dir.path(), "hooks", "lfsecret-hooks-1\n")
    );
    let c = config(dir.path(), false, &hooks_other, "");
    let facts = "members = 3\nperms_account = \"p\"\nhooks_account = \"p\"\n";
    let r = run(&c, &page(3, true, Some(GIB), None), Some(facts));
    assert!(limits(&r).contains(&("perms", 1000.0)), "{:?}", limits(&r));

    // A workspace access token is its own account, whatever the label.
    let c = config(dir.path(), false, "", "");
    let facts = "members = 3\ninventory_account = \"x\"\nperms_account = \"x\"\n";
    let r = run(&c, &page(3, true, Some(GIB), None), Some(facts));
    assert_eq!(r.accounts.len(), 2, "{:?}", r.accounts);
    assert!(has(&r, "its own account"), "{:?}", r.disclosures);
}

/// MEDIUM-3: the command reads no secret. Every secret file is absent and
/// an `env:` secret's variable is unset: it still succeeds. With the
/// variable set to a canary, the canary is nowhere in the output.
#[test]
fn binary_reads_no_secret() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let text = config_text(d, API, false, "", "").replace(
        &format!("file:{}", d.join("inv").display()),
        "env:LF_ESTIMATE_CANARY",
    );
    for f in ["perms", "inv", "user", "tokens.json"] {
        let _ = std::fs::remove_file(d.join(f));
    }
    let cfg = d.join("lanternfish.toml");
    std::fs::write(&cfg, &text).unwrap();
    let inv = d.join("repos.json");
    std::fs::write(&inv, page(3, true, Some(GIB), None).to_string()).unwrap();
    let args = [
        "--config",
        cfg.to_str().unwrap(),
        "--inventory",
        inv.to_str().unwrap(),
    ];
    let (ok, out) = bin(d, &args);
    assert!(ok, "with every secret absent:\n{out}");

    let canary = "lfsecret-env-9b31c7";
    let out = Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
        .arg("estimate")
        .args(args)
        .arg("--json")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LF_ESTIMATE_CANARY", canary)
        .current_dir(d)
        .output()
        .unwrap();
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{all}");
    assert!(!all.contains(canary), "LEAK:\n{all}");
}

/// R111: every multi-page listing reads page n again after page n + 1, so
/// a listing of P pages costs 2P - 1 calls, per workspace, for the sweep,
/// the inventory's listings and a targeted repo's own rows. A sweep one
/// round cannot hold is never completed by one round, at any interval: it
/// is read in passes across rounds (R115, R152).
#[test]
fn multi_page_listings_cost_two_p_minus_one() {
    let dir = tempfile::tempdir().unwrap();
    let text = config_text(dir.path(), API, false, "", "").replace(
        "workspaces = [\"acme\"]",
        "workspaces = [\"acme\", \"beta\"]",
    );
    let c = parsed(&text);
    let old = Some("2025-01-01T00:00:00+00:00");
    // acme 250 repos (3 pages, 5 calls), beta 50 (1 page, 1 call); one
    // reader each: the sweep is 250 rows (5 calls) and 50 rows (1 call).
    let inv = serde_json::json!([
        ws_page("acme", 1, 250, true, Some(GIB), old),
        ws_page("beta", 1000, 50, true, Some(GIB), old)
    ]);
    let r = run(&c, &inv, Some("members = 1\n"));
    assert_eq!(central(&r, "sweep.pages"), 6.0, "{}", r.text());
    assert!(close(central(&r, "sweep.calls_per_hour"), 6.0 * 12.0));
    assert!(close(central(&r, "rest.inventory.listings"), 6.0 * 12.0));

    // A targeted repo sync lists the repo's rows: 250 readers are 3 pages,
    // 5 calls, plus the repo's own read.
    let c = config(dir.path(), false, "", "");
    let r = run(&c, &page(1, true, Some(GIB), old), Some("members = 250\n"));
    let t = r.line("sweep.targeted_worst").unwrap().value.high.unwrap();
    assert!(
        close(t, BBC_TARGETED_MAX as f64 * 6.0 * 12.0),
        "{t}\n{}",
        r.text()
    );

    // 400 repos x 100 readers: 400 pages, 799 calls, fits one round; the
    // shortest interval is 799 x 3600 / 800 s.
    let r = run(
        &c,
        &page(400, true, Some(GIB), old),
        Some("members = 100\n"),
    );
    let v = verdict(&r, "sweep");
    assert!(v.contains("3596 s"), "{v}");
    assert!(!v.contains("never completes"), "{v}");
    // 401 repos: 801 calls, more than a round can spend: no interval fits.
    let r = run(
        &c,
        &page(401, true, Some(GIB), old),
        Some("members = 100\n"),
    );
    let v = verdict(&r, "sweep");
    // R152: no single round completes it, but it is read in passes (R115).
    assert!(v.contains("never in one round"), "{v}");
    assert!(!v.contains("never completes"), "{v}");
    assert!(v.contains("passes across rounds"), "{v}");
    assert!(!v.contains(" fits"), "{v}");
}

/// R152 (R151 review LOW-2): a sweep no single round completes is read in
/// passes (R115, mode R), so the revocation bound D + I + W + L decides,
/// not the band (design decision: the intake gate reads the bound). The
/// review's figures at 30 readers, 900 s, a 4 h max_staleness_s and 800
/// calls an hour (R115 design §5): 1,340 repos are 402 pages, never in one
/// round, yet a pass of 1,340 + 27 calls takes about 1.7 h and its bound
/// is about 2.4 h, within; 3,000 repos are 3,000 + 59 calls, about 3.8 h,
/// bound about 4.5 h, over. A plain "within" needs every repository's own
/// readers (R152 review MEDIUM-1): `readers_per_repo` is a mean, and a
/// pass costs each repository 2 ceil(readers / 100) - 1, so from a mean it
/// is "within the bound only if no repository has more than 100 readers".
#[test]
fn a_never_sweep_follows_the_pass_bound() {
    let dir = tempfile::tempdir().unwrap();
    let c = pass_config(dir.path());
    let old = Some("2025-01-01T00:00:00+00:00");
    let facts = Some("readers_per_repo = 30\n");

    // From the mean: only if.
    let r = run(&c, &page(1_340, true, Some(GIB), old), facts);
    let v = verdict(&r, "sweep");
    assert!(!v.contains("never completes"), "{v}");
    let p = verdict(&r, "sweep_pass");
    assert!(
        p.starts_with(
            "conditional: within the bound only if no repository has more than 100 readers"
        ),
        "{p}"
    );
    assert!(p.contains("at least 1367 calls"), "{p}");
    assert!(p.contains("is at least 2.38 h"), "{p}");

    // Every repository's own readers, measured at their sum: plain within
    // (re-read 3 LOW-2: not measured, only if the facts are complete).
    let r = run_sized(
        &c,
        &page(1_340, true, Some(GIB), old),
        Some(&per_repo(1_340, |_| 30)),
        &serde_json::json!({"acme": perm_page1("acme", 40_200, true)}),
    );
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("pass: within the bound: "), "{p}");
    assert!(p.contains("needs 1367 calls"), "{p}");
    assert!(p.contains("is 2.38 h"), "{p}");

    let r = run(&c, &page(3_000, true, Some(GIB), old), facts);
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("over the bound: "), "{p}");
    assert!(p.contains("3059 calls"), "{p}");
    assert!(p.contains("4.49 h"), "{p}");
    assert!(p.contains("lf_bbc_sweep_over_budget"), "{p}");

    // Readers unknown (members only): a lower figure, never "within".
    let r = run(
        &c,
        &page(1_340, true, Some(GIB), old),
        Some("members = 30\n"),
    );
    let p = verdict(&r, "sweep_pass");
    assert!(
        p.starts_with("conditional: within the bound only if"),
        "{p}"
    );
    assert!(p.contains("at least 1367 calls"), "{p}");

    // A sweep that fits every round has no pass verdict.
    let r = run(&c, &page(10, true, Some(GIB), old), facts);
    assert!(r.verdict("sweep_pass").is_none(), "{}", r.text());
}

/// R142 final B, NIT-4: the verdicts the intake gate reads start with
/// distinct words ("pass: within the bound" against "conditional: within
/// the bound only if"), and the text's last line is the gate, `gate: pass
/// (…)` or `gate: fail (…)`: pass only on a plain within, or with no
/// `sweep_pass` when the measured sweep (`--perm-size`) fits in one round.
#[test]
fn the_estimate_ends_with_a_machine_readable_gate_line() {
    let dir = tempfile::tempdir().unwrap();
    let c = pass_config(dir.path());
    let old = Some("2025-01-01T00:00:00+00:00");
    let gate = |r: &Report| r.text().lines().last().unwrap_or_default().to_string();
    let inv = page(1_340, true, Some(GIB), old);

    // From the mean: conditional, and the gate fails.
    let r = run(&c, &inv, Some("readers_per_repo = 30\n"));
    let p = verdict(&r, "sweep_pass");
    assert!(
        p.starts_with("conditional: within the bound only if"),
        "{p}"
    );
    assert!(gate(&r).starts_with("gate: fail ("), "{}", r.text());

    // Exact and measured: a plain within, and the gate passes.
    let r = run_sized(
        &c,
        &inv,
        Some(&per_repo(1_340, |_| 30)),
        &serde_json::json!({"acme": perm_page1("acme", 40_200, true)}),
    );
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("pass: within the bound: "), "{p}");
    assert!(gate(&r).starts_with("gate: pass ("), "{}", r.text());

    // Over, and unknown: fail.
    let r = run(
        &c,
        &page(3_000, true, Some(GIB), old),
        Some("readers_per_repo = 30\n"),
    );
    assert!(verdict(&r, "sweep_pass").starts_with("over the bound: "));
    assert!(gate(&r).starts_with("gate: fail ("), "{}", r.text());
    let r = run(&c, &inv, Some("members = 30\n"));
    assert!(!verdict(&r, "sweep_pass").starts_with("pass: "));
    assert!(gate(&r).starts_with("gate: fail ("), "{}", r.text());

    // The content measured from the mirrors (`--manifest`) is printed
    // before the gate, which stays the last line; without it the JSON has
    // no `content` key.
    let mut r = run(&c, &inv, Some("members = 30\n"));
    let before = gate(&r);
    let json = serde_json::to_value(&r).unwrap();
    assert!(json.get("content").is_none(), "{json}");
    r.content = Some(estimate::MirrorContent {
        repos: 1,
        refs: 2,
        files: 3,
        unique_blobs: 1,
        content_bytes: 4096,
        max_content_bytes: 2 << 20,
        binary_probe_len: 8192,
        globs: false,
        skipped: Default::default(),
    });
    let t = r.text();
    assert_eq!(gate(&r), before, "{t}");
    assert!(
        t.contains("\nFrom the fetched mirrors\n  index content (content.bin): 4096 bytes"),
        "{t}"
    );
    assert!(
        t.contains("  counts: unique blobs of the kept refs' tip trees"),
        "{t}"
    );
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["content"]["content_bytes"], 4096, "{json}");

    // A sweep that fits every round on unmeasured facts (a mean, no
    // --perm-size): no sweep_pass, but the gate fails closed and names
    // the next step (r142-final-b-fixes LOW-1: never a pass on a mean).
    let r = run(
        &c,
        &page(10, true, Some(GIB), old),
        Some("readers_per_repo = 30\n"),
    );
    assert!(r.verdict("sweep_pass").is_none(), "{}", r.text());
    let g = gate(&r);
    assert!(g.starts_with("gate: fail ("), "{}", r.text());
    assert!(g.contains("unmeasured"), "{g}");
    assert!(g.contains("--perm-size"), "{g}");
    assert!(!r.gate.pass, "{g}");
    // NIT-2: the line says what it covers.
    assert!(g.contains("permission-sweep budget only"), "{g}");
    // Exactly one gate line.
    assert_eq!(
        r.text().lines().filter(|l| l.starts_with("gate: ")).count(),
        1
    );
}

/// r142-final-b-fixes LOW-1: the same small sweep, measured with a
/// `--perm-size` that fits, passes the gate.
#[test]
fn a_measured_sweep_that_fits_passes_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let c = pass_config(dir.path());
    let old = Some("2025-01-01T00:00:00+00:00");
    let r = run_sized(
        &c,
        &page(10, true, Some(GIB), old),
        Some("readers_per_repo = 30\n"),
        &serde_json::json!({"acme": perm_page1("acme", 300, true)}),
    );
    assert!(r.verdict("sweep_pass").is_none(), "{}", r.text());
    let g = r.text().lines().last().unwrap_or_default().to_string();
    assert!(g.starts_with("gate: pass ("), "{}", r.text());
    assert!(r.gate.pass, "{g}");
    assert!(g.contains("permission-sweep budget only"), "{g}");
}

/// The R152 config: 900 s, a 4 h max_staleness_s, its own perms account
/// (800 calls an hour metered).
fn pass_config(dir: &Path) -> Config {
    parsed(&config_text(dir, API, false, "", "").replace(
        "repo_sweep_interval_s = 300",
        "repo_sweep_interval_s = 900\nmax_staleness_s = 14400",
    ))
}

/// A facts file giving `acme/r<i>` its own readers, for `n` repos.
fn per_repo(n: usize, readers: impl Fn(usize) -> u32) -> String {
    (0..n)
        .map(|i| format!("[repo.\"acme/r{i}\"]\nreaders = {}\n", readers(i)))
        .collect()
}

/// `run` with a `--perm-size` file.
fn run_sized(
    c: &Config,
    inventory: &serde_json::Value,
    facts: Option<&str>,
    perm: &serde_json::Value,
) -> Report {
    estimate::estimate(&Inputs {
        config: c,
        host: None,
        inventory: inventory.to_string().as_bytes(),
        facts,
        perm_size: Some(perm.to_string().as_bytes()),
        now: NOW,
        top: 0,
    })
    .unwrap()
}

/// R152 review MEDIUM-1: the mean hides a skew. 2,000 repos, half with
/// 101 readers and half with 1, have a mean of 51: from the mean a pass is
/// 2,000 + 39 calls (bound about 3.2 h, within only if); from each
/// repository's readers it is 1,000 x 3 + 1,000 + 39 = 4,039 calls, D
/// about 5 h: over. A mean above 100 cannot meet "no repository has more
/// than 100 readers", so a floor within the bound is unknown.
#[test]
fn a_mean_of_readers_never_gives_a_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let c = pass_config(dir.path());
    let old = Some("2025-01-01T00:00:00+00:00");
    let inv = page(2_000, true, Some(GIB), old);

    let r = run(&c, &inv, Some("readers_per_repo = 51\n"));
    let p = verdict(&r, "sweep_pass");
    assert!(
        p.starts_with("conditional: within the bound only if"),
        "{p}"
    );
    assert!(p.contains("at least 2039 calls"), "{p}");

    let skew = per_repo(2_000, |i| if i < 1_000 { 101 } else { 1 });
    let r = run(&c, &inv, Some(&skew));
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("over the bound: "), "{p}");
    // Not measured, so "at least" (re-read 3 LOW-2).
    assert!(p.contains("needs at least 4039 calls"), "{p}");

    // A mean of 150 over 100 repos: 15,000 rows, over a round's room; at
    // least 2 calls a repository (2 x 150 / 100 - 1), 201 in all, within
    // on that floor, yet some repository has more than 100 readers.
    let r = run(
        &c,
        &page(100, true, Some(GIB), old),
        Some("readers_per_repo = 150\n"),
    );
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("unknown: "), "{p}");
    assert!(p.contains("at least 201 calls"), "{p}");
    assert!(p.contains("treat it as over"), "{p}");
}

/// R152 re-read 7 LOW-1 (pins 1d6e5f48): an empty configured workspace is
/// still charged its discovery listing's one page a pass. acme alone (1,340
/// repos at 30 readers) is 1,367 calls and a bound of 8551.5 s, within a
/// 8,552 s `max_staleness_s`; with an empty configured beta it is 1,368
/// calls and 8,556 s, over.
#[test]
fn an_empty_configured_workspace_costs_its_listing_page() {
    let dir = tempfile::tempdir().unwrap();
    let text = config_text(dir.path(), API, false, "", "").replace(
        "repo_sweep_interval_s = 300",
        "repo_sweep_interval_s = 900\nmax_staleness_s = 8552",
    );
    let one = parsed(&text);
    let two = parsed(&text.replace(
        r#"workspaces = ["acme"]"#,
        r#"workspaces = ["acme", "beta"]"#,
    ));
    let old = Some("2025-01-01T00:00:00+00:00");
    let facts = per_repo(1_340, |_| 30);
    let acme = ws_page("acme", 0, 1_340, true, Some(GIB), old);

    let m = serde_json::json!({"acme": perm_page1("acme", 40_200, true)});
    let p = verdict(&run_sized(&one, &acme, Some(&facts), &m), "sweep_pass");
    assert!(p.starts_with("pass: within the bound: "), "{p}");
    assert!(p.contains("needs 1367 calls"), "{p}");

    let both = serde_json::json!([acme, ws_page("beta", 1_340, 0, true, Some(GIB), old)]);
    let m = serde_json::json!({"acme": perm_page1("acme", 40_200, true),
                               "beta": perm_page1("beta", 0, true)});
    let p = verdict(&run_sized(&two, &both, Some(&facts), &m), "sweep_pass");
    assert!(p.starts_with("over the bound: "), "{p}");
    assert!(p.contains("1368 calls"), "{p}");
}

/// R152 review MEDIUM-2: the measured listing (`--perm-size`, R119) floors
/// the pass. Its rows are the sum of the repositories' readers, and a
/// repository costs at least 2 readers / 100 - 1 calls, so a workspace's
/// pass is at least 2 ceil(rows / 100) - N. 1,340 repos said to have 30
/// readers each, but measured at 300,000 rows: at least 6,000 - 1,340 =
/// 4,660 calls plus 27, D about 5.9 h: over, whatever the facts say.
#[test]
fn the_measured_listing_floors_the_pass() {
    let dir = tempfile::tempdir().unwrap();
    let c = pass_config(dir.path());
    let old = Some("2025-01-01T00:00:00+00:00");
    let inv = page(1_340, true, Some(GIB), old);
    let facts = per_repo(1_340, |_| 30);
    let measured = |rows| serde_json::json!({"acme": perm_page1("acme", rows, true)});

    let r = run_sized(&c, &inv, Some(&facts), &measured(300_000));
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("over the bound: "), "{p}");
    assert!(p.contains("at least 4687 calls"), "{p}");
    assert!(has(&r, "measured listing"), "{:?}", r.disclosures);

    // The measurement agrees with the facts (40,200 rows): the facts stand.
    let r = run_sized(&c, &inv, Some(&facts), &measured(40_200));
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("pass: within the bound: "), "{p}");
    assert!(p.contains("needs 1367 calls"), "{p}");
}

/// R152 re-read MEDIUM: exact per-repo readers that the measured listing
/// contradicts never read a plain within, even when the rows are too few
/// for the calls floor (2 ceil(rows / 100) - N) to win. 1,340 repos at 30
/// readers each are 40,200 rows; 100,000 measured rows floor the pass at
/// only 660 calls, below the facts' 1,340, yet the 59,800 rows the facts
/// miss could sit on a few hundred repositories at 101 readers (990 such
/// repos give an over bound, 3,347 calls). Within is then unknown.
#[test]
fn rows_above_exact_facts_never_read_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let c = pass_config(dir.path());
    let old = Some("2025-01-01T00:00:00+00:00");
    let inv = page(1_340, true, Some(GIB), old);
    let facts = per_repo(1_340, |_| 30);
    let measured = |rows| serde_json::json!({"acme": perm_page1("acme", rows, true)});

    for rows in [100_000, 40_201] {
        let r = run_sized(&c, &inv, Some(&facts), &measured(rows));
        let p = verdict(&r, "sweep_pass");
        assert!(!p.starts_with("pass: "), "{rows}: {p}");
        assert!(p.starts_with("unknown: "), "{rows}: {p}");
        assert!(p.contains("at least 1367 calls"), "{rows}: {p}");
        assert!(
            has(&r, &format!("has {rows} rows, more than")),
            "{rows}: {:?}",
            r.disclosures
        );
    }

    // At the facts' own sum the facts stand: plain within.
    let r = run_sized(&c, &inv, Some(&facts), &measured(40_200));
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("pass: within the bound: "), "{p}");
    assert!(!has(&r, "more than the facts"), "{:?}", r.disclosures);
}

/// R152 re-read 2 MEDIUM: rows BELOW the sum of every repository's own
/// readers also contradict the facts (a stale-high facts file), and the
/// rows can still sit on repositories past a page: 133,000 rows as 1,316
/// repos at 101, 12 at 3 and 12 at 4 are 3,999 calls, over. So any rows
/// that differ from the sum read unknown (or over), never plain within.
#[test]
fn rows_below_exact_facts_never_read_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let c = pass_config(dir.path());
    let old = Some("2025-01-01T00:00:00+00:00");
    let inv = page(1_340, true, Some(GIB), old);
    let measured = |rows| serde_json::json!({"acme": perm_page1("acme", rows, true)});

    // What 133,000 rows can cost when laid out consistently.
    let worst = per_repo(1_340, |i| match i {
        0..1_316 => 101,
        1_316..1_328 => 3,
        _ => 4,
    });
    let w = verdict(
        &run_sized(&c, &inv, Some(&worst), &measured(133_000)),
        "sweep_pass",
    );
    assert!(w.starts_with("over the bound: "), "{w}");

    for (readers, rows) in [(100, 133_000u64), (50, 66_000), (30, 40_199), (30, 0)] {
        let facts = per_repo(1_340, |_| readers);
        let r = run_sized(&c, &inv, Some(&facts), &measured(rows));
        let p = verdict(&r, "sweep_pass");
        assert!(p.starts_with("unknown: "), "{readers}/{rows}: {p}");
        // The facts are not a lower figure once the rows refute them:
        // each repository's one call is.
        assert!(p.contains("at least 1367 calls"), "{readers}/{rows}: {p}");
        assert!(
            has(&r, &format!("has {rows} rows, fewer than")),
            "{readers}/{rows}: {:?}",
            r.disclosures
        );
    }
}

/// R152 re-read 2 LOW: in a workspace that mixes repositories with their
/// own readers and others (from the mean, or with no figure), "only if no
/// repository has more than 100 readers" cannot hold once the rows exceed
/// Σexact + 100 · n_other: it reads unknown, not "only if". Rows below the
/// exact readers' sum refute them too. Up to the limit "only if" stands.
/// `members` caps every repository's readers, so it lowers the limit, and
/// per-repo readers above it disagree.
#[test]
fn an_impossible_only_if_is_never_read_as_within() {
    let dir = tempfile::tempdir().unwrap();
    let c = pass_config(dir.path());
    let old = Some("2025-01-01T00:00:00+00:00");
    let inv = page(1_340, true, Some(GIB), old);
    let measured = |rows| serde_json::json!({"acme": perm_page1("acme", rows, true)});
    let half: String = (0..670)
        .map(|i| format!("[repo.\"acme/r{i}\"]\nreaders = 30\n"))
        .collect();
    // 670 at 30 are 20,100 rows; the other 670 hold at most 100 each under
    // the condition (67,000, limit 87,100), and with members = 50 at most
    // 50 each (33,500, limit 53,600).
    for (others, limit) in [
        ("readers_per_repo = 30\n", 87_100u64),
        ("members = 50\n", 53_600),
        ("readers_per_repo = 30\nmembers = 50\n", 53_600),
    ] {
        let facts = format!("{others}{half}");
        for rows in [100_000u64, limit + 1, 20_099] {
            let r = run_sized(&c, &inv, Some(&facts), &measured(rows));
            let p = verdict(&r, "sweep_pass");
            assert!(p.starts_with("unknown: "), "{others}{rows}: {p}");
            assert!(has(&r, &format!("has {rows} rows")), "{:?}", r.disclosures);
        }
        for rows in [limit, 20_100] {
            let r = run_sized(&c, &inv, Some(&facts), &measured(rows));
            let p = verdict(&r, "sweep_pass");
            assert!(
                p.starts_with("conditional: within the bound only if no repository"),
                "{others}{rows}: {p}"
            );
        }
    }

    // members is the most readers any repository can have: per-repo
    // readers above it disagree, even when the rows match their sum, and
    // so does a facts file not measured at all.
    let facts = format!("members = 20\n{}", per_repo(1_340, |_| 30));
    for r in [
        run_sized(&c, &inv, Some(&facts), &measured(40_200)),
        run(&c, &inv, Some(&facts)),
    ] {
        let p = verdict(&r, "sweep_pass");
        assert!(p.starts_with("unknown: "), "{p}");
        assert!(has(&r, "more than members (20)"), "{:?}", r.disclosures);
    }
    // At members the facts stand.
    let facts = format!("members = 30\n{}", per_repo(1_340, |_| 30));
    let p = verdict(
        &run_sized(&c, &inv, Some(&facts), &measured(40_200)),
        "sweep_pass",
    );
    assert!(p.starts_with("pass: within the bound: "), "{p}");
}

/// R152, the plain-within rule, the other contradictions: a measured
/// workspace the inventory has no repository of, facts for repositories
/// the inventory does not list, and a mean above a page the rows refute
/// (its figure is no lower bound then, so not "over" on it). A workspace
/// in the facts but not measured is no contradiction, but the facts are
/// unchecked: only if they are complete (re-read 3 LOW-2).
#[test]
fn inputs_that_disagree_never_read_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let c = parsed(
        &config_text(dir.path(), API, false, "", "")
            .replace(
                r#"workspaces = ["acme"]"#,
                r#"workspaces = ["acme", "beta"]"#,
            )
            .replace(
                "repo_sweep_interval_s = 300",
                "repo_sweep_interval_s = 900\nmax_staleness_s = 14400",
            ),
    );
    let old = Some("2025-01-01T00:00:00+00:00");
    let both = serde_json::json!([
        ws_page("acme", 0, 1_340, true, Some(GIB), old),
        ws_page("beta", 1_340, 10, true, Some(GIB), old)
    ]);
    let mut f = per_repo(1_340, |_| 30);
    for i in 1_340..1_350 {
        f.push_str(&format!("[repo.\"beta/r{i}\"]\nreaders = 30\n"));
    }
    // Both at their sums: within. Beta not measured: only if the facts
    // are complete (re-read 3 LOW-2), never plain.
    let m = serde_json::json!({"acme": perm_page1("acme", 40_200, true), "beta": perm_page1("beta", 300, true)});
    let p = verdict(&run_sized(&c, &both, Some(&f), &m), "sweep_pass");
    assert!(p.starts_with("pass: within the bound: "), "{m}: {p}");
    let m = serde_json::json!({"acme": perm_page1("acme", 40_200, true)});
    let p = verdict(&run_sized(&c, &both, Some(&f), &m), "sweep_pass");
    assert!(
        p.starts_with("conditional: within the bound only if the facts are complete"),
        "{m}: {p}"
    );
    // Beta below its sum, acme at its own.
    let m = serde_json::json!({"acme": perm_page1("acme", 40_200, true), "beta": perm_page1("beta", 299, true)});
    let p = verdict(&run_sized(&c, &both, Some(&f), &m), "sweep_pass");
    assert!(p.starts_with("unknown: "), "{p}");

    // Beta measured at 5,000 rows, but the inventory lists none of it.
    let acme_only = page(1_340, true, Some(GIB), old);
    let m = serde_json::json!({"acme": perm_page1("acme", 40_200, true), "beta": perm_page1("beta", 5_000, true)});
    let r = run_sized(&c, &acme_only, Some(&per_repo(1_340, |_| 30)), &m);
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("unknown: "), "{p}");
    assert!(has(&r, "lists no repository of it"), "{:?}", r.disclosures);

    // Facts for a repository of a configured workspace the inventory
    // does not list: the repository counts disagree.
    let c1 = pass_config(dir.path());
    let extra = format!(
        "{}[repo.\"acme/gone\"]\nreaders = 500\n",
        per_repo(1_340, |_| 30)
    );
    for m in [None, Some(40_200u64), Some(40_700)] {
        let r = match m {
            None => run(&c1, &acme_only, Some(&extra)),
            Some(rows) => run_sized(
                &c1,
                &acme_only,
                Some(&extra),
                &serde_json::json!({"acme": perm_page1("acme", rows, true)}),
            ),
        };
        let p = verdict(&r, "sweep_pass");
        assert!(p.starts_with("unknown: "), "{m:?}: {p}");
        assert!(
            has(
                &r,
                "sweep_pass: workspace acme: the facts give 1 repositories"
            ),
            "{:?}",
            r.disclosures
        );
    }

    // A mean of 150 says 201,000 rows; 40,200 are measured. The mean's
    // figure (2,707 calls, over) is no lower bound then: unknown.
    let r = run_sized(
        &c1,
        &acme_only,
        Some("readers_per_repo = 150\n"),
        &serde_json::json!({"acme": perm_page1("acme", 40_200, true)}),
    );
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("unknown: "), "{p}");
    assert!(p.contains("at least 1367 calls"), "{p}");
}

/// Pages `1..=n` of a `pagelen=100` permission listing without `size`,
/// 100 rows each; the last has a `next` when `last_has_next`.
fn perm_pages(ws: &str, n: u64, last_has_next: bool) -> serde_json::Value {
    let pages: Vec<serde_json::Value> = (1..=n)
        .map(|pg| {
            let values: Vec<serde_json::Value> = (0..100u64)
                .map(|i| {
                    serde_json::json!({"type": "repository_permission", "permission": "read",
                        "user": {"uuid": format!("{{e0000000-0000-4000-8000-{:012x}}}", pg * 1000 + i)},
                        "repository": {"uuid": "{c0000000-0000-4000-8000-000000000000}"}})
                })
                .collect();
            let mut p = serde_json::json!({"pagelen": 100, "page": pg, "values": values});
            if pg < n || last_has_next {
                p["next"] = format!(
                    "{API}/2.0/workspaces/{ws}/permissions/repositories?pagelen=100&page={}",
                    pg + 1
                )
                .into();
            }
            p
        })
        .collect();
    serde_json::Value::Array(pages)
}

// R152 re-read 3 MEDIUM-1: a `--perm-size` entry the operator supplied
// that gives no exact row count makes its workspace disagree, so the pass
// is never a plain within: two keys differing only in case (one refuting
// the facts), pages without `size` that stop short (400 rows counted
// against the facts' 300), one page without `size`, and an entry with no
// page at all. The rows counted are a lower bound and floor the pass.

/// The re-read 3 inputs: 1,340 repositories at 30 readers (40,200 rows),
/// and 10 at 30 (300 rows).
fn rr3_inputs(dir: &Path) -> (Config, serde_json::Value, String, serde_json::Value, String) {
    let old = Some("2025-01-01T00:00:00+00:00");
    (
        pass_config(dir),
        page(1_340, true, Some(GIB), old),
        per_repo(1_340, |_| 30),
        page(10, true, Some(GIB), old),
        per_repo(10, |_| 30),
    )
}

#[test]
fn perm_size_keys_differing_in_case_never_read_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let (c, big, big_facts, _, _) = rr3_inputs(dir.path());
    let m = serde_json::json!({"acme": perm_page1("acme", 40_200, true), "ACME": perm_page1("ACME", 100_000, true)});
    let r = run_sized(&c, &big, Some(&big_facts), &m);
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("unknown: "), "{p}");
    assert!(
        has(&r, "sweep_pass: workspace acme: "),
        "{:?}",
        r.disclosures
    );
}

#[test]
fn perm_size_pages_that_stop_short_never_read_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let (c, _, _, small, small_facts) = rr3_inputs(dir.path());
    // Four full pages, the last with a next: at least 400 rows, more than
    // the facts' 300.
    let m = serde_json::json!({"acme": perm_pages("acme", 4, true)});
    let r = run_sized(&c, &small, Some(&small_facts), &m);
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("unknown: "), "{p}");
    assert!(
        has(&r, "at least 400 rows, more than the facts allow (300)"),
        "{:?}",
        r.disclosures
    );
    // The counted rows floor the pass: 40 full pages and more on 10
    // repositories need at least 2 x 40 - 10 = 70 calls, plus 1.
    let m = serde_json::json!({"acme": perm_pages("acme", 40, true)});
    let p = verdict(&run_sized(&c, &small, Some(&small_facts), &m), "sweep_pass");
    assert!(p.contains("at least 71.0 calls"), "{p}");
}

#[test]
fn perm_size_without_a_count_never_reads_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let (c, _, _, small, small_facts) = rr3_inputs(dir.path());
    // One page without size, an entry with no page, one that is not a page.
    for e in [
        perm_page1("acme", 100_000, false),
        serde_json::json!([]),
        serde_json::json!(7),
    ] {
        let r = run_sized(
            &c,
            &small,
            Some(&small_facts),
            &serde_json::json!({"acme": e}),
        );
        let p = verdict(&r, "sweep_pass");
        assert!(p.starts_with("unknown: "), "{e}: {p}");
        // Unknown never says within.
        assert!(!p.contains("within"), "{p}");
        assert!(has(&r, "gives no row count"), "{:?}", r.disclosures);
    }
}

/// Re-read 3 LOW-1: pages that disagree on `size` disagree, even when one
/// of them is the facts' sum.
#[test]
fn perm_size_pages_that_disagree_on_size_never_read_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let (c, big, big_facts, _, _) = rr3_inputs(dir.path());
    let mut p2 = perm_page1("acme", 40_199, true);
    p2["page"] = 2.into();
    let m = serde_json::json!({"acme": [perm_page1("acme", 40_200, true), p2]});
    let r = run_sized(&c, &big, Some(&big_facts), &m);
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("unknown: "), "{p}");
    assert!(
        has(&r, "sweep_pass: workspace acme: its measured listing"),
        "{:?}",
        r.disclosures
    );
}

// R152 re-read 4 (N1, N2, L1, L2): the `--perm-size` acceptance rule. A
// workspace's measurement is exact only when its entry has exactly the
// expected shape and agrees with itself (`estimator.md`, "--perm-size
// acceptance"); anything else is supplied but not exact, so the pass is
// never a plain within. These are the inputs that each read a plain
// within on a0c7f39e.

/// `run_sized` on raw bytes, which may repeat a key (`json!` cannot).
fn run_raw(c: &Config, inventory: &serde_json::Value, facts: Option<&str>, perm: &str) -> Report {
    estimate::estimate(&Inputs {
        config: c,
        host: None,
        inventory: inventory.to_string().as_bytes(),
        facts,
        perm_size: Some(perm.as_bytes()),
        now: NOW,
        top: 0,
    })
    .unwrap()
}

/// Pages 1..=n of `per` rows each (bare zeros), page n without a `next`;
/// each page's `size` is `size` when given.
fn counted_pages(n: u64, per: usize, size: Option<serde_json::Value>) -> serde_json::Value {
    let pages: Vec<serde_json::Value> = (1..=n)
        .map(|pg| {
            let mut p = serde_json::json!({"pagelen": 100, "page": pg, "values": vec![0; per]});
            if let Some(s) = &size {
                p["size"] = s.clone();
            }
            if pg < n {
                p["next"] = format!(
                    "{API}/2.0/workspaces/acme/permissions/repositories?pagelen=100&page={}",
                    pg + 1
                )
                .into();
            }
            p
        })
        .collect();
    serde_json::Value::Array(pages)
}

/// What is wrong with a verdict that should not be a plain within, if
/// anything: each case is collected, so a run names every one that fails.
fn not_plain_within(r: &Report, tag: &str) -> Option<String> {
    let p = verdict(r, "sweep_pass");
    let disclosed = has(
        r,
        "sweep_pass: workspace acme: its measured listing (--perm-size) gives no row count",
    );
    let ok = (p.starts_with("unknown: ") || p.starts_with("over the bound")) && disclosed;
    (!ok).then(|| format!("{tag}: {p} (disclosed: {disclosed})"))
}

/// N1: a key repeated exactly, in either order, and a page repeating
/// `size`. serde_json's `Value` keeps the last, so the verdict hung on the
/// order of the keys.
#[test]
fn perm_size_repeated_keys_never_read_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let (c, big, big_facts, _, _) = rr3_inputs(dir.path());
    let mut bad = Vec::new();
    let (hi, eq) = (
        perm_page1("acme", 100_000, true),
        perm_page1("acme", 40_200, true),
    );
    for (tag, raw) in [
        (
            "refuting first",
            format!("{{\"acme\": {hi}, \"acme\": {eq}}}"),
        ),
        (
            "refuting last",
            format!("{{\"acme\": {eq}, \"acme\": {hi}}}"),
        ),
        (
            "case and repeat",
            format!("{{\"acme\": {eq}, \"Acme\": {eq}, \"acme\": {eq}}}"),
        ),
    ] {
        bad.extend(not_plain_within(
            &run_raw(&c, &big, Some(&big_facts), &raw),
            tag,
        ));
    }
    // One page repeating `size`.
    let page = eq
        .to_string()
        .replacen("\"size\":40200", "\"size\":100000,\"size\":40200", 1);
    assert!(page.contains("\"size\":100000,\"size\":40200"), "{page}");
    let r = run_raw(&c, &big, Some(&big_facts), &format!("{{\"acme\": {page}}}"));
    bad.extend(not_plain_within(&r, "page repeats size"));
    assert!(bad.is_empty(), "{bad:#?}");
}

/// N2: a `size` the file's own pages refute. 1,000 complete pages of 100
/// (100,000 rows) each saying 40,200; and 402 complete pages counting
/// 40,100 against a `size` of 40,200. 402 complete pages counting 40,200
/// with that `size` stay a plain within.
#[test]
fn perm_size_refuted_by_its_pages_never_reads_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let (c, big, big_facts, _, _) = rr3_inputs(dir.path());
    let mut bad = Vec::new();
    let m = serde_json::json!({"acme": counted_pages(1_000, 100, Some(40_200.into()))});
    let r = run_sized(&c, &big, Some(&big_facts), &m);
    bad.extend(not_plain_within(&r, "pages above size"));
    if !has(&r, "at least 100000 rows") {
        bad.push(format!(
            "pages above size: no lower bound of 100000 in {:?}",
            r.disclosures
        ));
    }
    let mut short = counted_pages(402, 100, Some(40_200.into()));
    short[401]["values"] = serde_json::json!([]);
    let r = run_sized(
        &c,
        &big,
        Some(&big_facts),
        &serde_json::json!({"acme": short}),
    );
    bad.extend(not_plain_within(&r, "complete count below size"));
    let m = serde_json::json!({"acme": counted_pages(402, 100, Some(40_200.into()))});
    let p = verdict(&run_sized(&c, &big, Some(&big_facts), &m), "sweep_pass");
    assert!(p.starts_with("pass: within the bound: "), "{p}");
    assert!(bad.is_empty(), "{bad:#?}");
}

/// L1: a `size` that is not a whole number is no count, even when the
/// pages count 40,200 complete; a page field the rule does not know
/// (`Size`) likewise.
#[test]
fn perm_size_of_the_wrong_type_never_reads_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let (c, big, big_facts, _, _) = rr3_inputs(dir.path());
    let mut bad = Vec::new();
    for (tag, s) in [
        ("float", serde_json::json!(40_200.0)),
        ("string", serde_json::json!("40200")),
        ("negative", serde_json::json!(-1)),
        ("null", serde_json::Value::Null),
    ] {
        let m = serde_json::json!({"acme": counted_pages(402, 100, Some(s))});
        bad.extend(not_plain_within(
            &run_sized(&c, &big, Some(&big_facts), &m),
            tag,
        ));
    }
    // One page's size of the wrong type beside a whole one.
    let mut pages = counted_pages(402, 100, Some(40_200.into()));
    pages[1]["size"] = serde_json::json!(100_000.5);
    let m = serde_json::json!({"acme": pages});
    bad.extend(not_plain_within(
        &run_sized(&c, &big, Some(&big_facts), &m),
        "mixed float",
    ));
    // A field the rule does not know.
    let mut pages = counted_pages(402, 100, None);
    pages[0]["Size"] = 100_000.into();
    let m = serde_json::json!({"acme": pages});
    bad.extend(not_plain_within(
        &run_sized(&c, &big, Some(&big_facts), &m),
        "Size",
    ));
    assert!(bad.is_empty(), "{bad:#?}");
}

/// L2 (design decision): the pass is judged at the documented 1,000/h
/// metered at 80 % (800/h) at most. A raised `perms_rest_per_hour` is
/// unmeasured for the permission endpoint [U] (R73 stage 2) and is
/// disclosed. 1,340 repositories, 990 at 101 readers and 350 at 1
/// (100,340 rows measured): 3,347 calls, over at 800/h.
#[test]
fn a_raised_perms_rate_is_not_the_passs_rate() {
    let dir = tempfile::tempdir().unwrap();
    let c = parsed(
        &config_text(dir.path(), API, false, "perms_rest_per_hour = 10000\n", "").replace(
            "repo_sweep_interval_s = 300",
            "repo_sweep_interval_s = 900\nmax_staleness_s = 14400",
        ),
    );
    let inv = page(1_340, true, Some(GIB), Some("2025-01-01T00:00:00+00:00"));
    let f = per_repo(1_340, |i| if i < 990 { 101 } else { 1 });
    let m = serde_json::json!({"acme": perm_page1("acme", 990 * 101 + 350, true)});
    let r = run_sized(&c, &inv, Some(&f), &m);
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("over the bound: "), "{p}");
    assert!(p.contains("at 800/h"), "{p}");
    assert!(
        has(
            &r,
            "sweep_pass: perms_rest_per_hour = 10000 is above the documented 1000/h"
        ),
        "{:?}",
        r.disclosures
    );
}

/// Re-read 3 LOW-2: a plain within needs measured rows. Every
/// repository's own readers, not measured: only if the facts are complete.
#[test]
fn unmeasured_facts_never_read_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let (c, big, big_facts, _, _) = rr3_inputs(dir.path());
    let p = verdict(&run(&c, &big, Some(&big_facts)), "sweep_pass");
    assert!(
        p.starts_with("conditional: within the bound only if the facts are complete"),
        "{p}"
    );
    assert!(p.contains("--perm-size"), "{p}");
    assert!(p.contains("needs at least 1367 calls"), "{p}");
}

/// R152 re-read NIT-1: on an account shared with the inventory, the
/// sweep's own verdict compares with the inventory's central figure, but
/// the pass's room is what its high figure and the reserves leave; so
/// without `--perm-size` a sweep that reads unknown or fits there still
/// has a `sweep_pass` verdict.
#[test]
fn a_shared_account_always_has_a_pass_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let c = parsed(&config_text(dir.path(), API, true, "", "").replace(
        "repo_sweep_interval_s = 300",
        "repo_sweep_interval_s = 900\nmax_staleness_s = 14400",
    ));
    let old = Some("2025-01-01T00:00:00+00:00");
    for n in [10, 200] {
        let r = run(
            &c,
            &page(n, true, Some(GIB), old),
            Some("readers_per_repo = 30\n"),
        );
        let s = verdict(&r, "sweep");
        assert!(r.verdict("sweep_pass").is_some(), "{n}: {s}\n{}", r.text());
    }
}

/// R152 review LOW-2: the intake gate reads `sweep_pass`, so it is never
/// absent when the sweep may outgrow a round. With no readers (neither
/// members nor readers given) it is unknown, or over when the measured
/// floor alone is over. A partial listing never reads a plain within.
#[test]
fn a_pass_without_readers_or_a_whole_listing_is_never_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let c = pass_config(dir.path());
    let old = Some("2025-01-01T00:00:00+00:00");
    let inv = page(1_340, true, Some(GIB), old);

    // Neither estimable nor measured: unknown, not absent.
    let r = run(&c, &inv, None);
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("unknown: "), "{p}");
    assert!(p.contains("readers"), "{p}");

    // Measured never (50,000 rows, 999 calls a round), readers not given:
    // the floor (1,340 + 27) is within, so unknown.
    let r = run_sized(
        &c,
        &inv,
        None,
        &serde_json::json!({"acme": perm_page1("acme", 50_000, true)}),
    );
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("unknown: "), "{p}");
    // Measured at 300,000 rows: the floor alone is over.
    let r = run_sized(
        &c,
        &inv,
        None,
        &serde_json::json!({"acme": perm_page1("acme", 300_000, true)}),
    );
    let p = verdict(&r, "sweep_pass");
    assert!(p.starts_with("over the bound: "), "{p}");

    // A partial listing (1,340 of 5,000 rows read), every listed repo's
    // readers given: only if the listing is complete.
    let mut p1 = inv.clone();
    p1["size"] = 5_000.into();
    p1["next"] = format!("{API}/2.0/repositories/acme?page=2").into();
    let r = run(&c, &p1, Some(&per_repo(1_340, |_| 30)));
    let p = verdict(&r, "sweep_pass");
    assert!(
        p.starts_with("conditional: within the bound only if the listing is complete"),
        "{p}"
    );
}

// ---------------------------------------------------- R119: intake sizing

/// R119's bands at R111's edges (`status/r111-bbc-listing-sweep.md`): a
/// round of the sweep costs Σ(2Pᵢ − 1) calls over every workspace; at 800
/// metered calls an hour it finishes every round while that is at most
/// 800 × interval / 3600 (200 at 900 s, 66.7 at 300 s), may finish while
/// it is at most 800, and never finishes above 800.
#[test]
fn sweep_bands_turn_at_r111s_edges() {
    assert_eq!(
        sweep_calls(0, 100),
        1,
        "an empty listing still reads page 1"
    );
    assert_eq!(sweep_calls(100, 100), 1);
    assert_eq!(sweep_calls(101, 100), 3);
    let band = |pages: u64, interval| sweep_band(sweep_calls(pages * 100, 100), 800.0, interval);
    // 900 s: 100 pages are 199 of 200 calls, 101 are 201.
    assert_eq!(sweep_calls(100 * 100, 100), 199);
    assert_eq!(band(100, 900), SweepBand::Fine);
    assert_eq!(band(101, 900), SweepBand::Intermittent);
    // 300 s: 33 pages are 65 of 66.7, 34 are 67.
    assert_eq!(band(33, 300), SweepBand::Fine);
    assert_eq!(band(34, 300), SweepBand::Intermittent);
    // Any interval: 400 pages are 799 of 800, 401 are 801.
    assert_eq!(band(400, 900), SweepBand::Intermittent);
    assert_eq!(band(401, 900), SweepBand::Never);
    assert_eq!(band(400, 3600), SweepBand::Fine);
    assert_eq!(band(401, 7200), SweepBand::Never, "never at any interval");
    // The bands are for the sum over workspaces (R111 review L1): 60 and
    // 41 pages are 119 + 81 = 200 calls, fine at 900 s; 60 and 42 are 202.
    let sum = |a: u64, b: u64| sweep_calls(a * 100, 100) + sweep_calls(b * 100, 100);
    assert_eq!(sweep_band(sum(60, 41), 800.0, 900), SweepBand::Fine);
    assert_eq!(sweep_band(sum(60, 42), 800.0, 900), SweepBand::Intermittent);
    assert_eq!(
        [
            SweepBand::Fine,
            SweepBand::Intermittent,
            SweepBand::Never,
            SweepBand::Unknown
        ]
        .map(|b| (b.as_str(), b.gauge())),
        [
            ("fine", 0),
            ("intermittent", 1),
            ("never", 2),
            ("unknown", 3)
        ]
    );
}

/// A config with workspaces acme and beta (the template's 300 s interval).
fn two_ws(dir: &Path) -> Config {
    parsed(&config_text(dir, API, false, "", "").replace(
        r#"workspaces = ["acme"]"#,
        r#"workspaces = ["acme", "beta"]"#,
    ))
}

/// The first page of a `pagelen=1` permission listing of `rows` rows;
/// `size` only when `with_size`.
fn perm_page1(ws: &str, rows: u64, with_size: bool) -> serde_json::Value {
    let mut p = serde_json::json!({
        "pagelen": 1, "page": 1,
        "values": [{"type": "repository_permission", "permission": "read",
                    "user": {"uuid": "{e0000000-0000-4000-8000-000000000001}"},
                    "repository": {"uuid": "{d0000000-0000-4000-8000-000000000001}"}}],
    });
    if with_size {
        p["size"] = rows.into();
    }
    // R152 re-read 4: an empty listing's page has no value (one value
    // against `size` 0 is a page that refutes its own size).
    if rows == 0 {
        p["values"] = serde_json::json!([]);
    }
    if rows > 1 {
        p["next"] =
            format!("{API}/2.0/workspaces/{ws}/permissions/repositories?pagelen=1&page=2").into();
    }
    p
}

fn sized(c: &Config, perm: &serde_json::Value) -> Report {
    let inv = serde_json::json!([
        ws_page("acme", 0, 2, true, Some(GIB), None),
        ws_page("beta", 2, 2, true, Some(GIB), None)
    ]);
    estimate::estimate(&Inputs {
        config: c,
        host: None,
        inventory: inv.to_string().as_bytes(),
        facts: None,
        perm_size: Some(perm.to_string().as_bytes()),
        now: NOW,
        top: 0,
    })
    .unwrap()
}

/// R119: `--perm-size` gives each workspace's rows from `size`, and the
/// verdict is on the sum: at 300 s, fine up to 66 calls, never above 800.
#[test]
fn perm_size_gives_the_measured_verdict_on_the_sum() {
    let dir = tempfile::tempdir().unwrap();
    let c = two_ws(dir.path());
    let r = sized(
        &c,
        &serde_json::json!({"acme": perm_page1("acme", 1_000, true),
                            "beta": perm_page1("beta", 500, true)}),
    );
    let s = r.sweep_size.as_ref().expect("sweep_size");
    // At 300 s a round gets 66.7 of 800/h; 28 calls and the margin of 32
    // (targeted syncs, review M4) are 60.
    assert_eq!(s.margin, 32);
    assert_eq!((s.calls, s.band), (19 + 9, SweepBand::Fine), "{}", r.text());
    assert_eq!(s.interval_s, 300);
    assert_eq!(s.metered_per_hour, 800.0);
    assert_eq!(
        s.workspaces
            .iter()
            .map(|w| (w.workspace.as_str(), w.rows, w.source))
            .collect::<Vec<_>>(),
        [("acme", Some(1_000), "size"), ("beta", Some(500), "size")]
    );
    assert!(
        verdict(&r, "sweep_size").starts_with("fine"),
        "{}",
        r.text()
    );
    // Each alone is fine at 300 s (29 and 9 calls, each with the margin),
    // together they are not (38 + 32 = 70).
    let r = sized(
        &c,
        &serde_json::json!({"acme": perm_page1("acme", 1_500, true),
                            "beta": perm_page1("beta", 500, true)}),
    );
    assert_eq!(r.sweep_size.as_ref().unwrap().band, SweepBand::Intermittent);
    assert!(
        verdict(&r, "sweep_size").starts_with("intermittent"),
        "{}",
        r.text()
    );
    let r = sized(
        &c,
        &serde_json::json!({"acme": perm_page1("acme", 40_100, true),
                            "beta": perm_page1("beta", 1, true)}),
    );
    assert_eq!(r.sweep_size.as_ref().unwrap().calls, 801 + 1);
    assert!(
        verdict(&r, "sweep_size").starts_with("never"),
        "{}",
        r.text()
    );
}

/// R119: no `size` is unknown (fail closed), unless the file holds that
/// workspace's whole listing, whose rows are then counted. A workspace
/// missing from the file is unknown too. A known part that is already
/// never stays never: more rows only add calls.
#[test]
fn perm_size_without_size_is_unknown_or_counted() {
    let dir = tempfile::tempdir().unwrap();
    let c = two_ws(dir.path());
    // The stand's own pagelen=1 pages carry no size.
    let r = sized(
        &c,
        &serde_json::json!({"acme": perm_page1("acme", 5, false),
                            "beta": perm_page1("beta", 1_000, true)}),
    );
    let s = r.sweep_size.as_ref().unwrap();
    assert_eq!(s.band, SweepBand::Unknown, "{}", r.text());
    assert_eq!(s.workspaces[0].source, "unknown");
    assert!(
        verdict(&r, "sweep_size").starts_with("unknown"),
        "{}",
        r.text()
    );
    // Every page of acme's listing, without size: 3 rows counted.
    let mut pages = vec![perm_page1("acme", 3, false)];
    for n in 2..=3u64 {
        let mut p = perm_page1("acme", 3, false);
        p["page"] = n.into();
        if n < 3 {
            p["next"] = format!(
                "{API}/2.0/workspaces/acme/permissions/repositories?pagelen=1&page={}",
                n + 1
            )
            .into();
        } else {
            p.as_object_mut().unwrap().remove("next");
        }
        pages.push(p);
    }
    let r = sized(
        &c,
        &serde_json::json!({"acme": pages, "beta": perm_page1("beta", 1_000, true)}),
    );
    let s = r.sweep_size.as_ref().unwrap();
    assert_eq!(
        (s.workspaces[0].rows, s.workspaces[0].source),
        (Some(3), "counted")
    );
    assert_eq!((s.calls, s.band), (1 + 19, SweepBand::Fine), "{}", r.text());
    // A page missing from the chain is not a count.
    let r = sized(
        &c,
        &serde_json::json!({"acme": [pages[0].clone(), pages[2].clone()],
                            "beta": perm_page1("beta", 1_000, true)}),
    );
    assert_eq!(r.sweep_size.as_ref().unwrap().band, SweepBand::Unknown);
    // beta missing from the file.
    let r = sized(
        &c,
        &serde_json::json!({"acme": perm_page1("acme", 100, true)}),
    );
    let s = r.sweep_size.as_ref().unwrap();
    assert_eq!(s.band, SweepBand::Unknown);
    assert_eq!(s.workspaces[1].source, "unknown");
    // acme alone is already never: beta's unknown cannot help.
    let r = sized(
        &c,
        &serde_json::json!({"acme": perm_page1("acme", 40_100, true)}),
    );
    assert_eq!(r.sweep_size.as_ref().unwrap().band, SweepBand::Never);
    // Without --perm-size there is no measurement, and the verdict says so.
    let r = run(&c, &page(2, true, Some(GIB), None), None);
    assert!(r.sweep_size.is_none());
    assert!(
        verdict(&r, "sweep_size").starts_with("not measured"),
        "{}",
        r.text()
    );
}

/// R119: a workspace the config does not have is not silently counted.
/// Re-read 5 LOW-1: the disclosure counts such keys and does not quote
/// them (the file is untrusted input).
#[test]
fn perm_size_names_an_unconfigured_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let c = two_ws(dir.path());
    let r = sized(
        &c,
        &serde_json::json!({"acme": perm_page1("acme", 100, true),
                            "beta": perm_page1("beta", 100, true),
                            "gamma": perm_page1("gamma", 90_000, true)}),
    );
    assert_eq!(r.sweep_size.as_ref().unwrap().calls, 2);
    assert!(
        has(
            &r,
            "perm-size: 1 key of the file names no configured workspace"
        ),
        "{}",
        r.text()
    );
    assert!(!has(&r, "gamma"), "{}", r.text());
}

/// R119: the binary takes `--perm-size` and prints the band, in text and
/// in `--json`.
#[test]
fn binary_takes_perm_size() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let cfg = d.join("lanternfish.toml");
    std::fs::write(&cfg, config_text(d, API, false, "", "")).unwrap();
    let inv = d.join("repos.json");
    std::fs::write(&inv, page(3, true, Some(GIB), None).to_string()).unwrap();
    let perm = d.join("perm-size.json");
    std::fs::write(
        &perm,
        serde_json::json!({"acme": perm_page1("acme", 40_100, true)}).to_string(),
    )
    .unwrap();
    let args = [
        "--config",
        cfg.to_str().unwrap(),
        "--inventory",
        inv.to_str().unwrap(),
        "--perm-size",
        perm.to_str().unwrap(),
    ];
    let (ok, out) = bin(d, &args);
    assert!(ok, "{out}");
    // The verdict's own words: "never" alone is also in the footer.
    assert!(out.contains("never: 801 calls a round"), "{out}");
    let (ok, out) = bin(d, &[&args[..], &["--json"]].concat());
    assert!(ok, "{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["sweep_size"]["band"], "never", "{out}");
    assert_eq!(v["sweep_size"]["calls"], 801);
}

/// R119 (review H1, H2, M4): the sweep's room is the bucket less what
/// other demand keeps from it, and fine needs the round's calls plus the
/// margin to fit what one interval gives it.
#[test]
fn the_room_counts_other_demand_and_the_margin() {
    use lanternfish_daemon::estimate::{other_load, sweep_band_in, sweep_margin};
    // M4: 32 targeted syncs a round; 64 when each also reads the shared
    // inventory bucket; a hooks token on the bucket adds its check.
    assert_eq!(sweep_margin(false, false, 2), 32);
    assert_eq!(sweep_margin(true, false, 2), 64);
    assert_eq!(sweep_margin(false, true, 2), 32 + 2 + 2 * 2);
    // At 900 s a round gets 200 of 800/h: with the margin, fine ends at
    // 168 calls, so R111's 100 pages (199 calls) are intermittent.
    assert_eq!(sweep_band_in(168, 800.0, 0.0, 32, 900), SweepBand::Fine);
    assert_eq!(
        sweep_band_in(169, 800.0, 0.0, 32, 900),
        SweepBand::Intermittent
    );
    assert_eq!(
        sweep_band_in(199, 800.0, 0.0, 32, 900),
        SweepBand::Intermittent
    );
    // H2: other demand shrinks the room; 400/h left gives 100 a round.
    assert_eq!(sweep_band_in(36, 800.0, 400.0, 64, 900), SweepBand::Fine);
    assert_eq!(
        sweep_band_in(37, 800.0, 400.0, 64, 900),
        SweepBand::Intermittent
    );
    assert_eq!(
        sweep_band_in(400, 800.0, 400.0, 64, 900),
        SweepBand::Intermittent
    );
    assert_eq!(sweep_band_in(401, 800.0, 400.0, 64, 900), SweepBand::Never);
    // H1: a tier that spent counts at no less than its reserve, an idle
    // one not at all; calls the budget never sees are added on top.
    assert_eq!(
        other_load(10.0, &[(1.0, 240.0), (300.0, 80.0), (0.0, 120.0)]),
        10.0 + 240.0 + 300.0
    );
}

/// R119: the sizing fails closed: unmeasured shared demand is unknown, a
/// budget-stopped sweep is never fine (M3), a workspace a stopped sweep
/// never reached is unknown without an earlier entry (M22), sizes that
/// would overflow are never (L1), and Σ at exactly the bucket is not
/// never (L5).
#[test]
fn sweep_sizing_fails_closed() {
    use lanternfish_daemon::estimate::{
        SWEEP_CALLS_CAP, WorkspaceSize, first_page_sizes, sweep_sizing,
    };
    let ws = |rows: &[u64], page_len: u32| -> Vec<WorkspaceSize> {
        rows.iter()
            .enumerate()
            .map(|(i, r)| WorkspaceSize {
                workspace: i.to_string(),
                rows: Some(*r),
                source: "size",
                calls: Some(sweep_calls(*r, page_len)),
            })
            .collect()
    };
    // H2: on a shared bucket, demand not yet measured: unknown; never
    // stays never.
    let z = sweep_sizing(ws(&[500], 100), 800.0, 900).with_other(None, true);
    assert_eq!(
        (z.band, z.shared_with_inventory),
        (SweepBand::Unknown, true)
    );
    assert_eq!(
        sweep_sizing(ws(&[40_100], 100), 800.0, 900)
            .with_other(None, true)
            .band,
        SweepBand::Never
    );
    // H2: measured demand flips fine to intermittent at the edge (37
    // calls and a margin of 64 are 101 a round, 404/h at 900 s).
    let z = sweep_sizing(ws(&[1_800], 100), 800.0, 900).with_margin(64);
    assert_eq!((z.calls, z.band), (35, SweepBand::Fine));
    let z = sweep_sizing(ws(&[1_801], 100), 800.0, 900).with_margin(64);
    assert_eq!((z.calls, z.band), (37, SweepBand::Fine));
    assert_eq!(
        z.clone().with_other(Some(400.0), true).band,
        SweepBand::Intermittent
    );
    assert_eq!(
        z.clone().with_other(Some(396.0), true).band,
        SweepBand::Fine
    );
    // M3: the budget stopped the sweep: not fine, whatever the sizes.
    let z = sweep_sizing(ws(&[500], 100), 800.0, 900).stopped_by_budget();
    assert_eq!((z.band, z.budget_stopped), (SweepBand::Intermittent, true));
    assert!(
        z.text().starts_with("intermittent: the budget stopped"),
        "{}",
        z.text()
    );
    assert_eq!(
        sweep_sizing(ws(&[40_100], 100), 800.0, 900)
            .stopped_by_budget()
            .band,
        SweepBand::Never
    );
    // M22: a workspace the stopped sweep never reached, with no earlier
    // entry, is unknown, not 0 calls.
    let after = first_page_sizes(2, &[(0, 300)], None, 100);
    assert_eq!(
        after
            .iter()
            .map(|w| (w.rows, w.source, w.calls))
            .collect::<Vec<_>>(),
        [(Some(300), "sweep", Some(5)), (None, "unknown", None)]
    );
    assert_eq!(sweep_sizing(after, 800.0, 900).band, SweepBand::Unknown);
    // With an earlier entry it keeps it.
    let prev = sweep_sizing(ws(&[100, 700], 100), 800.0, 900);
    let after = first_page_sizes(2, &[(0, 300)], Some(&prev), 100);
    assert_eq!((after[1].rows, after[1].calls), (Some(700), Some(13)));
    // L1: a `size` that would wrap the sum: capped, never.
    let huge = (1u64 << 62) + 1;
    assert_eq!(sweep_calls(huge, 1), SWEEP_CALLS_CAP);
    assert_eq!(sweep_calls(u64::MAX, 1), SWEEP_CALLS_CAP);
    let z = sweep_sizing(ws(&[huge, huge], 1), 800.0, 900);
    assert_eq!((z.calls, z.band), (SWEEP_CALLS_CAP, SweepBand::Never));
    // L5: Σ at exactly 800 is intermittent; one more page is never.
    let z = sweep_sizing(ws(&[20_000, 20_100], 100), 800.0, 900);
    assert_eq!((z.calls, z.band), (399 + 401, SweepBand::Intermittent));
    let z = sweep_sizing(ws(&[20_000, 20_200], 100), 800.0, 900);
    assert_eq!((z.calls, z.band), (399 + 403, SweepBand::Never));
}

/// R119 (review M2, M5): on a shared account the estimator's room is the
/// inventory's high figure plus the poll tiers' reserves (or unknown with
/// no high figure), never the whole bucket: a sweep fine on its own
/// account is not fine on one token, and says why.
#[test]
fn perm_size_on_a_shared_account_is_not_the_whole_bucket() {
    let dir = tempfile::tempdir().unwrap();
    let inv = serde_json::json!([ws_page("acme", 0, 2, true, Some(GIB), None)]);
    let perm = serde_json::json!({"acme": perm_page1("acme", 5, true)});
    // Both repos' activity given, so the inventory's demand has a high
    // figure and the room is a number.
    let facts =
        "[repo.\"acme/r0\"]\nchanges_per_day = 1\n[repo.\"acme/r1\"]\nchanges_per_day = 1\n";
    let run = |same_secret: bool| {
        let c = config(dir.path(), same_secret, "", "");
        estimate::estimate(&Inputs {
            config: &c,
            host: None,
            inventory: inv.to_string().as_bytes(),
            facts: Some(facts),
            perm_size: Some(perm.to_string().as_bytes()),
            now: NOW,
            top: 0,
        })
        .unwrap()
    };
    let own = run(false);
    let z = own.sweep_size.as_ref().unwrap();
    assert_eq!((z.band, z.shared_with_inventory), (SweepBand::Fine, false));
    let one = run(true);
    let z = one.sweep_size.as_ref().unwrap();
    assert!(z.shared_with_inventory, "{}", one.text());
    assert_eq!(z.margin, 64);
    // Round 2 L1: the room is the bucket less the inventory's high figure
    // and the reserves of Hot (30 %), WarmCold (10 %) and Meta (10 %, the
    // listings), as the daemon counts them: zeroing any reserve fails.
    let high = one
        .line("rest.inventory.total")
        .unwrap()
        .value
        .high
        .expect("a high figure");
    assert_eq!(z.metered_per_hour, 800.0);
    let other = z.other_per_hour.expect("measured");
    assert!(
        (other - (high + 240.0 + 80.0 + 80.0)).abs() < 1e-9,
        "{other} against {high}: {}",
        one.text()
    );
    assert_ne!(z.band, SweepBand::Fine, "{}", one.text());
    assert!(
        one.disclosures
            .iter()
            .any(|d| d.starts_with("sweep_size: the inventory shares the perms account")),
        "{}",
        one.text()
    );
}

/// R119 (review L4): two keys that differ only in letter case name one
/// workspace; it is unknown, and said.
#[test]
fn perm_size_keys_differing_in_case_are_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let c = two_ws(dir.path());
    let r = sized(
        &c,
        &serde_json::json!({"acme": perm_page1("acme", 5, true),
                            "ACME": perm_page1("acme", 50_000, true),
                            "beta": perm_page1("beta", 1, true)}),
    );
    let s = r.sweep_size.as_ref().unwrap();
    assert_eq!(s.workspaces[0].source, "unknown", "{}", r.text());
    assert_eq!(s.band, SweepBand::Unknown);
    assert!(
        r.disclosures
            .iter()
            .any(|d| d.contains("differ only in letter case")),
        "{}",
        r.text()
    );
}

/// R149 (R74 Track A F6): the rehearsal's never band. With
/// `perms_rest_per_hour = 1` the perms bucket meters 0.8 calls an hour, so
/// a sweep of 5 calls (a `pagelen=1` page whose `size` is 5) is never.
/// The plain text names the band in the `sweep_size` verdict and prints
/// the perms account's line; both come after the first 40 lines, which is
/// where the rehearsal's `| head -40` cut the output (the estimator was not
/// at fault).
#[test]
fn the_never_band_is_printed_past_the_first_forty_lines() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path(), false, "perms_rest_per_hour = 1", "");
    let inv = serde_json::json!([ws_page("acme", 0, 3, true, None, None)]);
    let perm = serde_json::json!({"acme": perm_page1("acme", 5, true)});
    let r = estimate::estimate(&Inputs {
        config: &c,
        host: None,
        inventory: inv.to_string().as_bytes(),
        facts: None,
        perm_size: Some(perm.to_string().as_bytes()),
        now: NOW,
        top: 0,
    })
    .unwrap();
    let s = r.sweep_size.as_ref().expect("sweep_size");
    assert_eq!(s.band, SweepBand::Never, "{}", r.text());
    let text = r.text();
    let lines: Vec<&str> = text.lines().collect();
    let at = |needle: &str| {
        lines
            .iter()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no {needle:?} in:\n{text}"))
    };
    let perms = at("(perms): ");
    let band = at("  sweep_size: never");
    assert!(perms >= 40 && band >= 40, "{perms} {band}:\n{text}");
}

/// Re-read 5 MEDIUM A: unnumbered pages hide rows above `size`. 1,000
/// pages of 100 distinct rows with no `page` field, each saying `size`
/// 40,200: the file shows 100,000 rows, so neither `size` nor the facts
/// (1,340 x 30) are exact. One numbered page 1 among them likewise.
#[test]
fn unnumbered_pages_never_read_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let (c, big, big_facts, _, _) = rr3_inputs(dir.path());
    let pages = |first_numbered: bool| -> serde_json::Value {
        let v: Vec<serde_json::Value> = (0..1000u64)
            .map(|i| {
                let mut p = serde_json::json!({"pagelen": 100, "size": 40_200,
                    "values": (0..100u64).map(|k| i * 100 + k).collect::<Vec<_>>()});
                if i < 999 {
                    p["next"] = "n".into();
                }
                if first_numbered && i == 0 {
                    p["page"] = 1.into();
                }
                p
            })
            .collect();
        serde_json::Value::Array(v)
    };
    let mut bad = Vec::new();
    for (tag, first) in [("unnumbered", false), ("page 1 then unnumbered", true)] {
        let m = serde_json::json!({"acme": pages(first)});
        bad.extend(not_plain_within(
            &run_sized(&c, &big, Some(&big_facts), &m),
            tag,
        ));
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Re-read 5 LOW-1 (design decision): a key of the `--perm-size` file
/// that names no configured workspace (compared as the inventory compares
/// workspaces: ignoring ASCII case) leaves the file not exactly accounted
/// for, so `sweep_pass` is never a plain within, and the disclosure gives
/// how many such keys there are, not their text.
#[test]
fn a_perm_size_key_that_names_no_workspace_never_reads_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let (c, big, big_facts, _, _) = rr3_inputs(dir.path());
    let mut bad = Vec::new();
    for key in [
        "acme ",
        "\u{feff}acme",
        "a\u{0441}me",
        "\u{ff21}CME",
        "acme\u{0}",
        "zeta",
    ] {
        let mut m = serde_json::Map::new();
        m.insert("acme".into(), perm_page1("acme", 40_200, true));
        m.insert(key.into(), perm_page1("acme", 100_000, true));
        let r = run_sized(&c, &big, Some(&big_facts), &serde_json::Value::Object(m));
        let p = verdict(&r, "sweep_pass");
        let counted = has(
            &r,
            "perm-size: 1 key of the file names no configured workspace",
        );
        let quoted = r.disclosures.iter().any(|d| d.contains(key));
        if !(p.starts_with("unknown: ") && counted && !quoted) {
            bad.push(format!("{key:?}: {p} (counted {counted}, quoted {quoted})"));
        }
    }
    // The same file with only the configured key is a plain within.
    let m = serde_json::json!({"acme": perm_page1("acme", 40_200, true)});
    let p = verdict(&run_sized(&c, &big, Some(&big_facts), &m), "sweep_pass");
    assert!(p.starts_with("pass: within the bound: "), "{p}");
    // On a fine band too, the pass is judged, and unknown.
    let c2 = two_ws(dir.path());
    let r = sized(
        &c2,
        &serde_json::json!({"acme": perm_page1("acme", 1, true),
                            "beta": perm_page1("beta", 1, true),
                            "zeta": perm_page1("zeta", 1, true),
                            "yota": perm_page1("yota", 1, true)}),
    );
    match r.verdict("sweep_pass") {
        Some(p) if p.starts_with("unknown: ") => {}
        other => bad.push(format!("fine band: {other:?}")),
    }
    if !has(
        &r,
        "perm-size: 2 keys of the file name no configured workspace",
    ) {
        bad.push(format!("fine band: {:?}", r.disclosures));
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Re-read 5 LOW-3 (design decision): whether the pass is judged is
/// decided at the clamped rate too. At `perms_rest_per_hour = 10000` a
/// round of 1,827 calls is fine at 8,000/h, yet it outgrows a round at
/// the documented 800/h: `sweep_pass` is given (over: 900 x 101 + 440 x 1
/// is 3,167 calls) with the [U] disclosure.
#[test]
fn a_raised_rate_never_hides_the_pass() {
    let dir = tempfile::tempdir().unwrap();
    let c = parsed(
        &config_text(dir.path(), API, false, "perms_rest_per_hour = 10000\n", "").replace(
            "repo_sweep_interval_s = 300",
            "repo_sweep_interval_s = 900\nmax_staleness_s = 14400",
        ),
    );
    let inv = page(1_340, true, Some(GIB), Some("2025-01-01T00:00:00+00:00"));
    let mut bad = Vec::new();
    for (tag, f, rows, want) in [
        (
            "900 x 101",
            per_repo(1_340, |i| if i < 900 { 101 } else { 1 }),
            900 * 101 + 440,
            "over the bound: ",
        ),
        (
            "1340 x 30",
            per_repo(1_340, |_| 30),
            40_200,
            "pass: within the bound: ",
        ),
    ] {
        let m = serde_json::json!({"acme": perm_page1("acme", rows, true)});
        let r = run_sized(&c, &inv, Some(&f), &m);
        let disclosed = has(
            &r,
            "sweep_pass: perms_rest_per_hour = 10000 is above the documented 1000/h",
        );
        match r.verdict("sweep_pass") {
            Some(p) if p.starts_with(want) && p.contains("at 800/h") && disclosed => {}
            other => bad.push(format!("{tag}: {other:?} (disclosed {disclosed})")),
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// R152 re-read 6 MEDIUM B: a truncated middle page passes the "a page
/// with a next is full" check when its own `pagelen` is dropped or
/// lowered. The true listing is 1,000 numbered pages of 100 (100,000 rows,
/// over the bound); the saved file keeps all 1,000 pages, numbered, with
/// their links, but pages 396 to 999 are cut to one value each, so the
/// complete listing counts 40,200, the facts' sum. In an array of several
/// pages every page carries one `pagelen`, and every page but the last
/// holds exactly that many values; otherwise the entry is inexact.
#[test]
fn a_cut_page_whose_pagelen_is_dropped_or_lowered_never_reads_plain_within() {
    let dir = tempfile::tempdir().unwrap();
    let c = pass_config(dir.path());
    let old = Some("2025-01-01T00:00:00+00:00");
    let inv = page(1_340, true, Some(GIB), old);
    let f = per_repo(1_340, |_| 30);
    let listing = |cut: Option<u64>, full: Option<u64>| -> serde_json::Value {
        let mut per = vec![(full, 100usize); 395];
        per.extend(std::iter::repeat_n((cut, 1usize), 604));
        per.push((full, 96));
        assert_eq!(per.iter().map(|x| x.1).sum::<usize>(), 40_200);
        let n = per.len();
        serde_json::Value::Array(
            per.iter()
                .enumerate()
                .map(|(i, (pl, v))| {
                    let mut p = serde_json::json!({"page": i as u64 + 1, "values": vec![0; *v]});
                    if let Some(l) = pl {
                        p["pagelen"] = (*l).into();
                    }
                    if i + 1 < n {
                        p["next"] = "n".into();
                    }
                    p
                })
                .collect(),
        )
    };
    for (tag, l) in [
        ("cut pages without pagelen", listing(None, Some(100))),
        ("cut pages at pagelen 1", listing(Some(1), Some(100))),
        ("no page has pagelen", listing(None, None)),
    ] {
        let r = run_sized(&c, &inv, Some(&f), &serde_json::json!({"acme": l}));
        let p = verdict(&r, "sweep_pass");
        assert!(p.starts_with("unknown: "), "{tag}: {p}");
        assert!(p.contains("at least 1367 calls"), "{tag}: {p}");
        assert!(
            has(&r, "sweep_pass: workspace acme: "),
            "{tag}: {:?}",
            r.disclosures
        );
    }
}
