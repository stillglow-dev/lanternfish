//! `[serve.rank]` and `[serve.in_flight]` reach the serving core of the
//! daemon binary (docs/status/rank-r1.md and docs/status/principal-cap.md
//! listed both as untested end to end): a serve-only daemon over a fixture
//! index, its store seeded as the sync role would leave it.
//!
//! - **Ranked order** (ranking design §4.7, §5.3, §5.5): with `enabled =
//!   false` a ranked request is refused and `/readyz` says so; with
//!   `default_order = "rank"` and the `open` opt-in a request without
//!   `order` is answered ranked under `open`, the start logs
//!   `rank_profile_open`, and `/readyz` `rank` counts exactly the ranked
//!   answers served (not the canonical ones, not the refusals); with the
//!   defaults a caller from whom indexed repos are hidden is ranked
//!   `strict`.
//! - **In-flight caps** (design `p5-server.md` §8.1, D46 item 1): with a
//!   cap of one interactive call, concurrent calls of one principal are
//!   refused with `429`, `Retry-After`, error `overloaded` and
//!   `retry_after_ms`, and `lf_tool_in_flight_refused_total` counts
//!   exactly the refusals seen. The binary has no hook to hold a call
//!   open, so each round releases many calls at once on a barrier and the
//!   rounds repeat until a refusal is seen (CPU load only makes overlap
//!   more likely); no fixed sleep synchronises anything.
//!
//! Offline: 127.0.0.1 only.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use lanternfish_core::{Engine, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_scm::caps::{HostCaps, HostKind};
use lanternfish_scm::fetch::{MARKER, mirror_dir};
use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
use lanternfish_scm::model::{
    AclUnit, Grant, Granularity, HostId, HostRepoId, IdentityId, PermSnapshot, RepoKey, RepoMeta,
    SnapshotScope, Subject, UnixMillis, Visibility,
};
use lanternfish_scm::store::{HostRecord, Store};
use serde_json::{Value, json};

const ALICE: &str = "alice-token-rank-5e2b";
const OPS: &str = "ops-token-rank-c48f-0123456789abcdef01";

/// A served fixture index with one repo (`fixtures/vendorer`) granted to
/// Gitea account 7, which alice is linked to. The other fixture repos are
/// indexed but unbound, so they are hidden from alice.
fn stand(dir: &Path) -> PathBuf {
    let data = dir.join("data");
    let mut m = fixtures::build(&dir.join("fixtures")).unwrap();
    let vendorer = RepoKey::new(
        HostId::new("gitea-e2e").unwrap(),
        HostRepoId::new("vendorer").unwrap(),
    );
    for r in &mut m.repos {
        if r.repo_id != "fixtures/vendorer" {
            continue;
        }
        let dest = mirror_dir(&data.join("mirrors"), &vendorer);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::rename(&r.mirror_path, &dest).unwrap();
        std::fs::write(
            dest.join(MARKER),
            json!({"repo_key": vendorer.encode()}).to_string(),
        )
        .unwrap();
        r.mirror_path = dest;
    }
    let idx = data.join("index");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();

    let mut st = Store::open(&lanternfish_scm::store::default_path(&data)).unwrap();
    let now = UnixMillis::now();
    let host = HostId::new("gitea-e2e").unwrap();
    st.upsert_host(
        &HostRecord {
            id: host.clone(),
            base_url: "https://127.0.0.1:18443".into(),
            caps: HostCaps::defaults(HostKind::Gitea),
            guard_mode: GuardMode::FailClosed,
        },
        now,
    )
    .unwrap();
    let sw = st.begin_sweep(&host, "sync", "repo", now).unwrap();
    st.finish_sweep(sw, 1, now).unwrap();
    let ok = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 1,
            ..Default::default()
        },
    );
    st.upsert_repo(
        &RepoMeta {
            key: vendorer.clone(),
            repo_id: "fixtures/vendorer".into(),
            clone_url: "https://127.0.0.1:18443/x.git".into(),
            default_branch: Some("refs/heads/main".into()),
            visibility: Visibility::Private,
            archived: false,
            disabled: false,
            fork_of: None,
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: None,
        },
        now,
    )
    .unwrap();
    for scope in [
        SnapshotScope::Repo {
            repo: vendorer.clone(),
        },
        SnapshotScope::User {
            account: lanternfish_scm::model::HostAccount {
                host: host.clone(),
                account: "7".into(),
            },
        },
    ] {
        let grants = match scope {
            SnapshotScope::Repo { .. } => vec![Grant {
                subject: Subject::Account("7".into()),
                unit: AclUnit::Repo {
                    repo: vendorer.clone(),
                },
                level: None,
                evidence_as_of: None,
            }],
            _ => vec![],
        };
        st.commit_perm_snapshot(
            &PermSnapshot {
                scope,
                as_of: now,
                granularity: Granularity::Repo,
                grants,
                visibility: None,
                complete: true,
                lossy: vec![],
                identity: IdentityId("sync".into()),
            },
            &ok,
            None,
            now,
        )
        .unwrap();
    }
    data
}

/// The stand, the token files, and a config for it with `serve_extra`
/// appended to `[serve]`; checked with `check-config`.
fn world(dir: &Path, serve_extra: &str) -> PathBuf {
    let data = stand(dir);
    let tokens = dir.join("tokens.json");
    common::private_file(
        &tokens,
        &json!({"tokens": [
            {"blake3": common::hash(ALICE), "principal": {"id": "alice", "display": "alice@example.test"}},
        ]})
        .to_string(),
    );
    let ops_token = dir.join("ops.token");
    common::private_file(&ops_token, &format!("{OPS}\n"));
    let config = dir.join("lanternfish.toml");
    std::fs::write(
        &config,
        format!(
            r#"
data_dir = "{data}"
roles = ["serve"]

[serve]
listen = "127.0.0.1:0"
{serve_extra}

[ops]
listen = "127.0.0.1:0"
token = "file:{ops}"

[auth]
mode = "static"
static_tokens = "{tokens}"

[[host]]
id = "gitea-e2e"
kind = "gitea"
base_url = "https://127.0.0.1:18443"

[[principal]]
id = "alice"
links = {{ gitea-e2e = {{ id = "7" }} }}
"#,
            data = data.display(),
            ops = ops_token.display(),
            tokens = tokens.display(),
        ),
    )
    .unwrap();
    common::private_data_dir(&config);
    let out = std::process::Command::new(common::bin())
        .args(["check-config", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The sync role's config apply (review M3: serve-only does not).
    common::apply_config_identity(&config);
    config
}

/// A started daemon: `(daemon, query address, ops address)`.
fn start(config: &Path) -> (common::Daemon, String, String) {
    let mut d = common::spawn(config, &[]);
    let q = d.wait_query(Duration::from_secs(120));
    let o = d.wait_ops(Duration::from_secs(120));
    (d, q, o)
}

fn readyz(ops: &str) -> Value {
    let (st, b) = common::request(ops, "GET", "/readyz", Some(OPS), b"");
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["ready"], true, "{v}");
    v
}

/// `/readyz` `rank.served` as `(open, strict)`.
fn served(ops: &str) -> (u64, u64) {
    let r = readyz(ops);
    let s = &r["rank"]["served"];
    (s["open"].as_u64().unwrap(), s["strict"].as_u64().unwrap())
}

fn search(q: &str, args: Value) -> (u16, Value) {
    common::tool(q, ALICE, "search_code", args)
}

#[test]
fn serve_rank_reaches_the_daemon_and_readyz() {
    let _g = common::serial();

    // Disabled: a ranked request is refused, nothing is counted, and
    // /readyz shows the setting.
    {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let config = world(dir.path(), "\n[serve.rank]\nenabled = false\n");
        let (_d, q, o) = start(&config);
        let r = readyz(&o);
        assert_eq!(
            r["rank"],
            json!({"enabled": false, "profile": "auto", "version": "r2",
                   "served": {"open": 0, "strict": 0}}),
            "{r}"
        );
        let (st, v) = search(&q, json!({"query": "NewHttpClient", "order": "rank"}));
        assert_eq!(v["error"]["code"], "invalid_argument", "{st} {v}");
        assert_ne!(st, 200, "{v}");
        let (st, v) = search(&q, json!({"query": "NewHttpClient"}));
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["order"], "canonical", "{v}");
        assert!(v.get("rank").is_none(), "{v}");
        assert_eq!(served(&o), (0, 0));
    }

    // Ranked by default under the `open` opt-in.
    {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let config = world(
            dir.path(),
            "\n[serve.rank]\ndefault_order = \"rank\"\nprofile = \"open\"\n\
             open_note = \"accepted for the daemon test\"\n",
        );
        let (mut d, q, o) = start(&config);
        let i = d
            .wait_event(0, Duration::from_secs(60), |v| {
                v["event"] == "rank_profile_open"
            })
            .unwrap_or_else(|| panic!("no rank_profile_open:\n{}", d.log.lock().unwrap()));
        let ev = d.events.lock().unwrap()[i].clone();
        assert_eq!(ev["level"], "warn", "{ev}");
        assert!(
            ev.to_string().contains("accepted for the daemon test"),
            "{ev}"
        );
        let r = readyz(&o);
        assert_eq!(
            r["rank"],
            json!({"enabled": true, "profile": "open", "version": "r2",
                   "served": {"open": 0, "strict": 0}}),
            "{r}"
        );

        // No `order`: the configured default, ranked, under `open`.
        let ranked = 3;
        for _ in 0..ranked {
            let (st, v) = search(&q, json!({"query": "NewHttpClient"}));
            assert_eq!(st, 200, "{v}");
            assert_eq!(v["order"], "rank", "{v}");
            assert_eq!(
                v["rank"],
                json!({"profile": "open", "version": "r2"}),
                "{v}"
            );
            assert!(
                v.to_string().contains("fixtures/vendorer"),
                "ranked rows expected: {v}"
            );
        }
        // Neither a canonical answer nor a refusal is counted.
        let (st, v) = search(&q, json!({"query": "NewHttpClient", "order": "canonical"}));
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["order"], "canonical", "{v}");
        assert!(v.get("rank").is_none(), "{v}");
        let (_, v) = search(
            &q,
            json!({"query": "NewHttpClient", "order": "rank", "mode": "repo_counts"}),
        );
        assert!(v["error"]["code"].is_string(), "{v}");
        assert_eq!(served(&o), (ranked, 0));
    }

    // Defaults (`auto`): alice cannot see the unbound fixture repos, so
    // her ranked answers are `strict`.
    {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let config = world(dir.path(), "");
        let (_d, q, o) = start(&config);
        let r = readyz(&o);
        assert_eq!(r["rank"]["enabled"], true, "{r}");
        assert_eq!(r["rank"]["profile"], "auto", "{r}");
        let (st, v) = search(&q, json!({"query": "NewHttpClient"}));
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["order"], "canonical", "{v}");
        let (st, v) = search(&q, json!({"query": "NewHttpClient", "order": "rank"}));
        assert_eq!(st, 200, "{v}");
        assert_eq!(
            v["rank"],
            json!({"profile": "strict", "version": "r2"}),
            "{v}"
        );
        assert_eq!(served(&o), (0, 1));
    }
}

/// `lf_tool_in_flight_refused_total` for `search_code` over `/v1/tools`.
fn refused_metric(ops: &str) -> u64 {
    const SERIES: &str = "lf_tool_in_flight_refused_total{tool=\"search_code\",\
                          transport=\"http\",class=\"interactive\"} ";
    let (st, b) = common::request(ops, "GET", "/metrics", Some(OPS), b"");
    assert_eq!(st, 200);
    let m = String::from_utf8(b).unwrap();
    // A series is rendered once non-zero.
    m.lines()
        .find_map(|l| l.strip_prefix(SERIES))
        .map_or(0, |n| n.parse().unwrap())
}

#[test]
fn serve_in_flight_cap_refuses_in_the_daemon() {
    let _g = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let config = world(
        dir.path(),
        "\n[serve.in_flight]\ninteractive = 1\nbatch = 1\n",
    );
    let (_d, q, o) = start(&config);
    assert_eq!(refused_metric(&o), 0);

    // Rounds of concurrent interactive calls of one principal, released
    // together; until one round has a refusal and an answer.
    const PER_ROUND: usize = 24;
    let body = json!({"query": "NewHttpClient", "mode": "files"}).to_string();
    let deadline = Instant::now() + Duration::from_secs(120);
    let (mut refused, mut answered) = (0u64, 0u64);
    let mut rounds = 0;
    while refused == 0 || answered == 0 {
        assert!(
            Instant::now() < deadline,
            "no refusal in {rounds} rounds of {PER_ROUND} concurrent calls"
        );
        rounds += 1;
        let go = Arc::new(Barrier::new(PER_ROUND));
        let calls: Vec<_> = (0..PER_ROUND)
            .map(|_| {
                let (q, body, go) = (q.clone(), body.clone(), go.clone());
                std::thread::spawn(move || {
                    go.wait();
                    common::request_full(
                        &q,
                        "POST",
                        "/v1/tools/search_code",
                        Some(ALICE),
                        &[],
                        body.as_bytes(),
                    )
                })
            })
            .collect();
        for c in calls {
            let (st, headers, b) = c.join().unwrap();
            let v: Value = serde_json::from_slice(&b).unwrap();
            match st {
                200 => {
                    assert!(v.to_string().contains("fixtures/vendorer"), "{v}");
                    answered += 1;
                }
                429 => {
                    let e = &v["error"];
                    assert_eq!(e["code"], "overloaded", "{v}");
                    assert_eq!(e["retry_after_ms"], 1000, "{v}");
                    assert!(
                        e["detail"]
                            .as_str()
                            .unwrap()
                            .contains("1 interactive calls running"),
                        "{v}"
                    );
                    assert!(
                        headers.iter().any(|(k, v)| k == "retry-after" && v == "1"),
                        "{headers:?}"
                    );
                    refused += 1;
                }
                s => panic!("unexpected status {s}: {v}"),
            }
        }
    }
    // The counter is recorded on the call's thread; it is read once the
    // responses are in, so it may trail them only briefly.
    common::eventually(
        Duration::from_secs(30),
        "lf_tool_in_flight_refused_total matches the refusals seen",
        || (refused_metric(&o) == refused).then_some(()),
    );
    // Every slot comes back: a call after the burst is admitted (a slot is
    // released when its call's thread ends, which may trail the response).
    common::eventually(
        Duration::from_secs(30),
        "a call admitted after the burst",
        || {
            let (st, _) = search(&q, json!({"query": "NewHttpClient", "mode": "files"}));
            (st == 200).then_some(())
        },
    );
}
