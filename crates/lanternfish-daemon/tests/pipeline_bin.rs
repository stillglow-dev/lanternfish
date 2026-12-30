//! The daemon binary end to end with every role in one process (design
//! `e2e.md` §8, §11 slice 2): plain-git remotes served by a localhost `git
//! daemon`, the sync role fetching over `git://` through the hardened
//! helpers, the index role publishing generations, and the serve role
//! answering through synced visibility. Then the kill loop: SIGKILL at
//! random points of the whole pipeline while a pusher races; after every
//! kill the generation on disk is a consistent old or new state, never
//! newer than the store, and a restart converges.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use common::{Daemon, GitDaemon, Remote, eventually, hash, private_file, spawn, tool};
use lanternfish_core::manifest::Manifest;
use lanternfish_index::snapshot;
use serde_json::{Value, json};

const ALICE: &str = "alice-token-3f9a10";
const BOB: &str = "bob-token-8c41de";

struct Stand {
    _git: GitDaemon,
    remotes: BTreeMap<String, Remote>,
    urls: BTreeMap<String, String>,
    data: std::path::PathBuf,
    config: std::path::PathBuf,
    tokens: std::path::PathBuf,
}

/// `names` private repos (alice is granted those in `granted`) plus one
/// public repo `pub`.
fn stand(root: &Path, names: &[&str]) -> Stand {
    let rroot = root.join("remotes");
    let mut remotes = BTreeMap::new();
    for n in names.iter().chain(["pub"].iter()) {
        let r = Remote::init(&rroot.join(format!("{n}.git")));
        let c = r.commit(None, &[("a.txt", &format!("lft_{n}_seed"))]);
        r.set_ref("refs/heads/main", &c);
        remotes.insert(n.to_string(), r);
    }
    let git = GitDaemon::start(&rroot);
    let urls = remotes
        .keys()
        .map(|n| (n.clone(), git.url(&format!("{n}.git"))))
        .collect();
    let tokens = root.join("tokens.json");
    private_file(
        &tokens,
        &json!({"tokens": [
            {"blake3": hash(ALICE), "principal": {"id": "alice", "display": "alice@example.test"}},
            {"blake3": hash(BOB), "principal": {"id": "bob", "display": "bob@example.test"}},
        ]})
        .to_string(),
    );
    Stand {
        _git: git,
        remotes,
        urls,
        data: root.join("data"),
        config: root.join("lanternfish.toml"),
        tokens,
    }
}

impl Stand {
    /// Write the config; alice is granted exactly `granted`.
    fn write_config(&self, granted: &[&str], compact_ratio: f64) {
        self.write_config_index(granted, compact_ratio, "");
    }

    /// [`Stand::write_config`] with `index_extra` lines in `[index]`.
    fn write_config_index(&self, granted: &[&str], compact_ratio: f64, index_extra: &str) {
        let mut t = format!(
            r#"
data_dir = "{data}"
roles = ["sync", "index", "serve"]

[serve]
listen = "127.0.0.1:0"
watch_current_s = 1

[ops]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{tokens}"

[perms]
repo_sweep_interval_s = 2
view_cache_ttl_s = 1

[sync]
min_interval_s = 0.2
max_interval_s = 0.4
tick_ms = 50
stale_lock_age_s = 2

[index]
debounce_ms = 100
max_delay_s = 1
resync_s = 2
disk_floor_gb = 0
compact = {{ overlay_doc_ratio = {compact_ratio}, min_interval_s = 0 }}
{index_extra}

[[host]]
id = "local"
kind = "plain_git"
display = "plain"
base_url = "git://127.0.0.1"
# The fixture remotes are a localhost `git daemon` (TM-G11 opt-in).
allow_insecure_git_protocol = true

[[principal]]
id = "alice"

[[principal]]
id = "bob"
"#,
            data = self.data.display(),
            tokens = self.tokens.display(),
        );
        for (n, u) in &self.urls {
            let vis = if n == "pub" { "public" } else { "private" };
            t.push_str(&format!(
                "\n[[host.repo]]\npath = \"{n}\"\nurl = \"{u}\"\nvisibility = \"{vis}\"\n"
            ));
        }
        for g in granted {
            t.push_str(&format!(
                "\n[[grant]]\nhost = \"local\"\nrepo = \"{}\"\nprincipals = [\"alice\"]\n",
                self.urls[*g]
            ));
        }
        std::fs::write(&self.config, t).unwrap();
    }
}

/// `(repo, ref)` pairs of the hits of an exhaustive search.
fn hits(addr: &str, who: &str, token: &str) -> BTreeSet<(String, String)> {
    let (st, v) = tool(
        addr,
        who,
        "search_code",
        json!({"query": token, "k": null, "mode": "files", "refs": ["refs/**"]}),
    );
    assert_eq!(st, 200, "{v}");
    let mut out = BTreeSet::new();
    collect(&v["results"], &mut out);
    out
}

fn collect(v: &Value, out: &mut BTreeSet<(String, String)>) {
    match v {
        Value::Array(a) => a.iter().for_each(|x| collect(x, out)),
        Value::Object(o) => {
            if let (Some(Value::String(r)), Some(Value::String(f))) = (o.get("repo"), o.get("ref"))
            {
                out.insert((r.clone(), f.clone()));
            }
            o.values().for_each(|x| collect(x, out));
        }
        _ => {}
    }
}

fn wait_hits(addr: &str, who: &str, token: &str, want: usize) {
    eventually(
        Duration::from_secs(60),
        &format!("{who} sees {want} hit(s) for {token}"),
        || (hits(addr, who, token).len() == want).then_some(()),
    );
}

fn start(s: &Stand) -> (Daemon, String) {
    let mut d = spawn(&s.config, &[]);
    let q = d.wait_query(Duration::from_secs(120));
    (d, q)
}

/// Push, branch, delete and force-push reach an agent through every role
/// of one daemon process; grants decide who sees what; public stays
/// public.
#[test]
fn sync_index_serve_end_to_end() {
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stand(dir.path(), &["alpha", "beta"]);
    s.write_config(&["alpha"], 0.05);
    let (d, q) = start(&s);

    // The first answer after a first start already holds the synced
    // content (the index role waited for the first sync round).
    assert_eq!(hits(&q, ALICE, "lft_alpha_seed").len(), 1);
    assert_eq!(hits(&q, BOB, "lft_pub_seed").len(), 1);
    assert_eq!(hits(&q, BOB, "lft_alpha_seed").len(), 0);
    assert_eq!(hits(&q, ALICE, "lft_beta_seed").len(), 0, "beta: no grant");
    wait_hits(&q, BOB, "lft_pub_seed", 1);
    // The envelope says where permissions come from.
    let (_, v) = tool(&q, ALICE, "search_code", json!({"query": "lft_alpha_seed"}));
    assert_eq!(v["perm_source"], "synced", "{v}");

    let alpha = &s.remotes["alpha"];
    let main = alpha.refs()["refs/heads/main"].clone();
    let c1 = alpha.commit(Some(&main), &[("a.txt", "lft_alpha_push1")]);
    alpha.set_ref("refs/heads/main", &c1);
    wait_hits(&q, ALICE, "lft_alpha_push1", 1);
    wait_hits(&q, ALICE, "lft_alpha_seed", 0);
    assert_eq!(hits(&q, BOB, "lft_alpha_push1").len(), 0);

    let f = alpha.commit(Some(&c1), &[("f.txt", "lft_alpha_feature")]);
    alpha.set_ref("refs/heads/feature", &f);
    wait_hits(&q, ALICE, "lft_alpha_feature", 1);
    alpha.delete_ref("refs/heads/feature");
    wait_hits(&q, ALICE, "lft_alpha_feature", 0);

    let forced = alpha.commit(None, &[("a.txt", "lft_alpha_forced")]);
    alpha.set_ref("refs/heads/main", &forced);
    wait_hits(&q, ALICE, "lft_alpha_forced", 1);
    wait_hits(&q, ALICE, "lft_alpha_push1", 0);

    // The operator listener reports the index and local sync roles.
    let ops = d.ops.lock().unwrap().clone();
    let (st, body) = common::request(&ops, "GET", "/readyz", None, b"");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(st, 200, "{v}");
    assert!(v["index"]["generation"].as_u64().unwrap() >= 2, "{v}");
    let git_version = lanternfish_daemon::preflight::check_git(
        &lanternfish_core::git::git_binary(),
        lanternfish_scm::secfile::Ids::current(),
    )
    .unwrap();
    assert_eq!(
        v["commit_graph"]["writes_completed"].as_u64().unwrap() > 0,
        git_version >= lanternfish_scm::fetch::MIN_GIT_BLOOM_V2,
        "{v}"
    );
    assert_eq!(v["commit_graph"]["writes_failed"], 0, "{v}");
    // F2 (perm-freshness): per host, the age of the last successful
    // permission sweep, its bound, and the sync role's heartbeat.
    let hosts = v["perms"]["hosts"].as_object().expect("perms.hosts");
    assert!(!hosts.is_empty(), "{v}");
    for (h, f) in hosts {
        let age = f["sweep_age_s"]
            .as_u64()
            .unwrap_or_else(|| panic!("{h}: {f}"));
        assert!(age < 60, "{h}: {f}");
        assert_eq!(f["max_staleness_s"], 86_400, "{h}: {f}");
        assert!(
            f["evidence_age_s"].as_u64().is_some_and(|a| a < 60),
            "{h}: {f}"
        );
        assert!(f["sync_heartbeat_age_s"].as_u64().unwrap() < 60, "{h}: {f}");
        assert_eq!(f["sweep_stale_warning"], false, "{h}: {f}");
    }
    let (_, m) = common::request(&ops, "GET", "/metrics", None, b"");
    let m = String::from_utf8(m).unwrap();
    assert!(m.contains("lf_index_runs_total"), "{m}");
    for h in hosts.keys() {
        for name in [
            "lf_perm_sweep_age_seconds",
            "lf_perm_max_staleness_seconds",
            "lf_sync_heartbeat_age_seconds",
        ] {
            assert!(
                m.contains(&format!("{name}{{host=\"{h}\"}} ")),
                "{name} {h}: {m}"
            );
        }
    }
    drop(d);
}

/// A served `(repo, ref, commit)` from the generation on disk, after a
/// kill: the manifest copy checks out, the occurrences equal its walk.
fn served_after_kill(index: &Path) -> Option<Manifest> {
    let rec = snapshot::read_record(index).unwrap()?;
    let m = snapshot::read_manifest_copy(index, &rec)
        .unwrap()
        .expect("manifest copy");
    let snap = lanternfish_index::Snapshot::open(index, Some(&rec.manifest_fingerprint))
        .expect("CURRENT opens after a kill");
    snap.verify_content()
        .expect("content verifies after a kill");
    let got = snap.occurrences().unwrap();
    let mut want = Vec::new();
    // The index's own recorded rules (the daemon's default, D42).
    let rules = snap.as_generation().content_rules().clone();
    lanternfish_core::walk_manifest(&m, &rules, |it| {
        if it.verdict.is_indexed() {
            want.push((
                it.occ.repo_id.clone(),
                it.occ.ref_name.clone(),
                it.occ.path.clone(),
                it.occ.blob.to_string(),
            ));
        }
        Ok(())
    })
    .unwrap();
    want.sort();
    assert_eq!(got, want, "occurrences equal the walk of the manifest copy");
    Some(m)
}

/// The kill loop (design §3.5, E7): ≥ 20 SIGKILLs (`LANTERNFISH_E2E_KILLS`)
/// of the whole daemon at seeded random points while a pusher advances,
/// branches, deletes and force-pushes, and alice's grant is toggled across
/// restarts. Half the kills are timed off the index role's phase events
/// (so they land inside `update` and `compact`, widened by the index
/// crate's test pause), the rest at random times. When none of these runs
/// published a compaction, one more is killed after it did. After every
/// kill:
/// - `CURRENT` opens, its manifest copy checks out and its occurrences
///   equal a walk of it (a consistent generation, never a torn one);
/// - every served commit is one the pusher wrote to that ref, never newer
///   than the store's tip for it;
/// - a restart serves, and a principal without a grant sees nothing.
///
/// At the end, unkilled: the store equals the remotes, the served
/// generation equals the store, and searches see the newest content.
#[test]
fn kill_9_anywhere_serves_old_or_new() {
    use rand::{Rng, SeedableRng};
    let _serial = common::serial();
    let kills: usize = std::env::var("LANTERNFISH_E2E_KILLS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(24);
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let names = ["alpha", "beta", "gamma"];
    let s = stand(dir.path(), &names);
    s.write_config(&["alpha", "beta", "gamma"], 0.3);
    let index = s.data.join("index");
    let store_path = lanternfish_scm::store::default_path(&s.data);
    let env = [("LANTERNFISH_TEST_UPDATE_PAUSE_MS", "40".to_string())];

    // history[repo][ref] = commits in push order (sequence numbers).
    let mut seq: BTreeMap<String, u64> = BTreeMap::new();
    let mut n = 0u64;
    for r in s.remotes.values() {
        n += 1;
        seq.insert(r.refs()["refs/heads/main"].clone(), n);
    }
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(20261201);
    let push = |rng: &mut rand_chacha::ChaCha8Rng, seq: &mut BTreeMap<String, u64>, n: &mut u64| {
        let name = names[rng.random_range(0..names.len())];
        let r = &s.remotes[name];
        let refs = r.refs();
        let main = refs["refs/heads/main"].clone();
        *n += 1;
        let tok = format!("lft_{name}_{n}");
        let (refname, c) = match rng.random_range(0..10) {
            0..=4 => (
                "refs/heads/main".to_string(),
                r.commit(Some(&main), &[("a.txt", &tok), ("n.txt", &format!("{n}"))]),
            ),
            5 | 6 => (
                format!("refs/heads/b{}", rng.random_range(0..3)),
                r.commit(Some(&main), &[("b.txt", &tok)]),
            ),
            7 => {
                if let Some(b) = refs.keys().find(|k| k.starts_with("refs/heads/b")) {
                    r.delete_ref(b);
                }
                return;
            }
            _ => (
                "refs/heads/main".to_string(),
                r.commit(None, &[("forced.txt", &tok)]),
            ),
        };
        r.set_ref(&refname, &c);
        seq.insert(c, *n);
    };

    let (mut landed_in_write, mut granted) = (0usize, true);
    let (mut inside_write, mut inside_compact, mut compactions) = (0usize, 0usize, 0usize);
    let (mut before_index, mut kept_old, mut moved_new) = (0usize, 0usize, 0usize);
    // On a slow machine every one of these kills can come before a
    // compaction is published. Then one more round pushes until it sees one
    // published, for three minutes at most, and kills after it.
    for k in 0..=kills {
        let extra = k == kills;
        if extra && compactions >= 1 {
            break;
        }
        // Toggle alice's grant on some restarts: a restart never widens.
        if k % 5 == 4 {
            granted = !granted;
            if granted {
                s.write_config(&names, 0.3);
            } else {
                s.write_config(&[], 0.3);
            }
        }
        // Its own process group: the kill takes its gits too.
        let mut d = common::spawn_grouped(&s.config, &env);
        if !granted && k % 5 == 4 {
            // The revocation holds from the first answer after a restart.
            let q = d.wait_query(Duration::from_secs(60));
            let seen = hits(&q, ALICE, "lft_");
            assert!(
                seen.iter().all(|(r, _)| r == "plain/pub"),
                "kill {k}: revoked alice sees {seen:?}"
            );
        }
        for _ in 0..rng.random_range(1..4) {
            push(&mut rng, &mut seq, &mut n);
        }
        let gen_before = snapshot::read_record(&index)
            .ok()
            .flatten()
            .map(|r| r.generation);
        match k % 4 {
            _ if extra => {
                for _ in 0..60 {
                    let hit = d.wait_event(0, Duration::from_secs(3), |v| {
                        v["event"] == "generation_published" && v["kind"] == "compacted"
                    });
                    if hit.is_some() {
                        break;
                    }
                    push(&mut rng, &mut seq, &mut n);
                }
            }
            0 | 2 => {
                // Off a phase event of the index role, plus jitter.
                let hit = d.wait_event(0, Duration::from_secs(20), |v| {
                    v["event"] == "index_phase" && v["phase"] != "build"
                });
                if hit.is_some() {
                    std::thread::sleep(Duration::from_millis(rng.random_range(0..160)));
                    landed_in_write += 1;
                }
            }
            1 => {
                // Early: startup, inventory, the first reconciles and
                // fetches, the permission sweep (the index role's startup
                // pass runs concurrently).
                std::thread::sleep(Duration::from_millis(rng.random_range(0..250)));
            }
            _ => {
                std::thread::sleep(Duration::from_millis(rng.random_range(50..1500)));
                push(&mut rng, &mut seq, &mut n);
            }
        }
        d.kill9_group();
        {
            // Where the kill landed: inside a write when the last phase
            // event has no publish after it.
            let ev = d.events.lock().unwrap();
            let last_phase = ev.iter().rposition(|v| v["event"] == "index_phase");
            if let Some(i) = last_phase {
                let published = ev[i..].iter().any(|v| v["event"] == "generation_published");
                if !published {
                    inside_write += 1;
                    if ev[i]["phase"] == "compact" {
                        inside_compact += 1;
                    }
                }
            }
            if !ev.iter().any(|v| v["event"] == "index_phase") {
                before_index += 1;
            }
            compactions += ev
                .iter()
                .filter(|v| v["event"] == "generation_published" && v["kind"] == "compacted")
                .count();
        }

        let gen_after = snapshot::read_record(&index)
            .ok()
            .flatten()
            .map(|r| r.generation);
        if gen_after == gen_before {
            kept_old += 1;
        } else {
            moved_new += 1;
        }

        // A consistent generation on disk, never newer than the store.
        if let Some(m) = served_after_kill(&index) {
            let store = lanternfish_scm::store::Store::open(&store_path).unwrap();
            let view = store.index_view().unwrap();
            let tips: BTreeMap<(String, String), String> = view
                .iter()
                .flat_map(|(r, t)| {
                    t.values().map(move |tip| {
                        (
                            (r.repo_id.clone(), tip.name.clone()),
                            tip.peeled.as_ref().unwrap_or(&tip.oid).as_str().to_string(),
                        )
                    })
                })
                .collect();
            for r in &m.repos {
                for f in &r.refs {
                    let served = *seq
                        .get(&f.commit)
                        .unwrap_or_else(|| panic!("kill {k}: {} served unknown commit", r.repo_id));
                    if let Some(tip) = tips.get(&(r.repo_id.clone(), f.name.clone())) {
                        let stored = seq[tip];
                        assert!(
                            served <= stored,
                            "kill {k}: {} {} served #{served} newer than the store's #{stored}",
                            r.repo_id,
                            f.name
                        );
                    }
                }
            }
        }
    }
    assert!(
        landed_in_write >= kills / 4,
        "only {landed_in_write} kills were timed inside index writes"
    );

    // Quiescence, unkilled, with every grant.
    s.write_config(&names, 0.3);
    let mut d = common::spawn_grouped(&s.config, &[]);
    let q = d.wait_query(Duration::from_secs(120));
    eventually(
        Duration::from_secs(120),
        "served equals the remotes",
        || {
            let rec = snapshot::read_record(&index).ok()??;
            let m = snapshot::read_manifest_copy(&index, &rec).ok()??;
            let served: BTreeSet<(String, String, String)> = m
                .repos
                .iter()
                .flat_map(|r| {
                    r.refs
                        .iter()
                        .map(|f| (r.repo_id.clone(), f.name.clone(), f.commit.clone()))
                })
                .collect();
            let want: BTreeSet<(String, String, String)> = names
                .iter()
                .flat_map(|nm| {
                    s.remotes[*nm]
                        .refs()
                        .into_iter()
                        .map(move |(rf, c)| (format!("plain/{nm}"), rf, c))
                })
                .chain(std::iter::once((
                    "plain/pub".to_string(),
                    "refs/heads/main".to_string(),
                    s.remotes["pub"].refs()["refs/heads/main"].clone(),
                )))
                .collect();
            (served == want).then_some(())
        },
    );
    // The index reads the stored tips directly, so "served equals the
    // remotes" can hold before the sync loop's next dispatch pass marks
    // the last reconcile's events delivered (R76). The backlog is
    // eventually empty; wait for that rather than sampling it once.
    let store = lanternfish_scm::store::Store::open(&store_path).unwrap();
    eventually(Duration::from_secs(60), "outbox drained", || {
        (store.outbox_backlog().unwrap() == 0).then_some(())
    });
    let seen = eventually(Duration::from_secs(30), "alice sees every repo", || {
        let seen = hits(&q, ALICE, "lft_");
        names
            .iter()
            .all(|nm| seen.iter().any(|(r, _)| *r == format!("plain/{nm}")))
            .then_some(seen)
    });
    assert!(seen.iter().any(|(r, _)| r == "plain/pub"));
    assert!(hits(&q, BOB, "lft_").iter().all(|(r, _)| r == "plain/pub"));
    d.kill9_group();
    eprintln!(
        "{} kills: {landed_in_write} timed off index writes, {inside_write} inside a write \
         ({inside_compact} inside a compaction), {before_index} before any index write; \
         {kept_old} left the old generation, {moved_new} a new one; {compactions} compactions \
         published",
        kept_old + moved_new
    );
    assert!(
        kept_old >= 1 && moved_new >= 1,
        "kills must leave both old and new states"
    );
    assert!(inside_write >= 3, "kills must land inside index writes");
    assert!(compactions >= 1, "compactions must run between kills");
}

/// Write format version 3 (a retired layout, which the index refuses with
/// its "rebuild the index" error) into every index file under `dir`, with
/// the header CRC fixed up as an intact retired index has it (R67 M1: a
/// version whose CRC fails is not taken for a foreign index).
fn corrupt_format(dir: &Path) -> usize {
    let mut n = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|f| f == "lanternfish.idx") {
                lanternfish_index::tamper::set_version(&p, |_| 3, true).unwrap();
                n += 1;
            }
        }
    }
    n
}

fn moved_aside(data: &Path) -> Vec<String> {
    std::fs::read_dir(data)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("index.old-"))
        .collect()
}

/// R67, design decision on kept directories (option b), on the running
/// daemon:
/// - with no room for a second copy, a rebuild whose old directory would be
///   kept moves nothing, logs the refusal with its remedy at error, and
///   answers `not_ready` meanwhile;
/// - two kept rebuilds in a row leave one kept directory, the newer one,
///   and the second says at error which it replaced (the daemon's own
///   directory names);
/// - an operator's own `index.old-x` survives all of it.
#[test]
fn kept_rebuilds_keep_one_directory_and_a_full_disk_says_so() {
    use lanternfish_index::refusal::RebuildReason;
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stand(dir.path(), &["alpha"]);
    s.write_config(&["alpha"], 0.05);
    {
        let (_d, q) = start(&s);
        wait_hits(&q, ALICE, "lft_alpha_seed", 1);
    }
    let index = s.data.join("index");
    let operators = s.data.join("index.old-x");
    std::fs::create_dir_all(&operators).unwrap();
    std::fs::write(operators.join("CURRENT"), "kept by hand").unwrap();
    let names = || {
        let mut v = moved_aside(&s.data);
        v.sort();
        v
    };

    // No room for the second copy: nothing moved, the remedy logged at
    // error, `not_ready` meanwhile.
    lanternfish_index::tamper::future_release(&index, RebuildReason::UnverifiedFormatVersion)
        .unwrap();
    let mut d = spawn(
        &s.config,
        &[(
            lanternfish_daemon::indexer::TEST_FREE_BYTES_ENV,
            "1".to_string(),
        )],
    );
    let q = d.wait_bound(Duration::from_secs(60));
    let ops = d.wait_ops(Duration::from_secs(10));
    let i = d
        .wait_event(0, Duration::from_secs(60), |v| {
            v["event"] == "index_rebuild_refused" && v["level"] == "error"
        })
        .unwrap_or_else(|| panic!("no refusal: {}", d.log.lock().unwrap()));
    let refused = d.events.lock().unwrap()[i].clone();
    let err = refused["error"].as_str().unwrap();
    assert!(
        err.contains("second copy") && err.contains("free space"),
        "the remedy: {err}"
    );
    eventually(Duration::from_secs(30), "not_ready: rebuilding", || {
        let (st, b) = common::request(&ops, "GET", "/readyz", None, b"");
        let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
        (st == 503 && v["serve"]["not_ready"] == "rebuilding").then_some(())
    });
    let (st, v) = tool(&q, ALICE, "search_code", json!({"query": "lft_alpha_seed"}));
    assert_eq!((st, &v["error"]["code"]), (503, &json!("not_ready")), "{v}");
    assert!(index.is_dir());
    assert_eq!(names(), ["index.old-x"]);
    drop(d);

    // Two kept rebuilds: one kept directory, the newer one.
    let mut kept = Vec::new();
    for round in 0..2 {
        if round > 0 {
            lanternfish_index::tamper::future_release(
                &index,
                RebuildReason::UnverifiedFormatVersion,
            )
            .unwrap();
        }
        let (mut d, q) = start(&s);
        let i = d
            .wait_event(0, Duration::from_secs(60), |v| {
                v["event"] == "index_rebuild_kept_old" && v["level"] == "error"
            })
            .unwrap_or_else(|| panic!("round {round}: {}", d.log.lock().unwrap()));
        let path = d.events.lock().unwrap()[i]["path"]
            .as_str()
            .unwrap()
            .to_owned();
        let name = Path::new(&path)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        wait_hits(&q, ALICE, "lft_alpha_seed", 1);
        let replaced: Vec<Value> = d
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["event"] == "index_kept_old_replaced")
            .cloned()
            .collect();
        if round == 0 {
            assert!(replaced.is_empty(), "{replaced:?}");
        } else {
            assert_eq!(replaced.len(), 1, "{replaced:?}");
            assert_eq!(replaced[0]["level"], "error");
            assert_eq!(replaced[0]["removed"], kept[0]);
            assert_eq!(replaced[0]["kept"], name);
        }
        // Past the publish and its cleanup: the kept one stays.
        std::thread::sleep(Duration::from_millis(500));
        drop(d);
        kept.push(name);
    }
    assert_ne!(kept[0], kept[1]);
    let mut want = vec!["index.old-x".to_string(), kept[1].clone()];
    want.sort();
    assert_eq!(names(), want);
    assert!(operators.join("CURRENT").is_file());
}

/// TM-G14 (`deploy.md` §7.3, security-gaps §7): an index of another
/// format (an upgrade) does not take the daemon down. With `fail` the
/// process ends with the index's message; with `rebuild` (the default) a
/// serve-only process answers a uniform `not_ready` (REST and MCP, after
/// authentication), never exits and never answers from the old index,
/// while the index role moves the old index aside and builds a fresh one;
/// then the answers equal a fresh build's and the old directory is gone.
#[test]
fn format_mismatch_rebuilds_and_answers_not_ready_meanwhile() {
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stand(dir.path(), &["alpha", "beta"]);
    s.write_config(&["alpha"], 0.05);
    let (fresh_alice, fresh_bob) = {
        let (d, q) = start(&s);
        wait_hits(&q, ALICE, "lft_alpha_seed", 1);
        let r = (hits(&q, ALICE, "lft_"), hits(&q, BOB, "lft_"));
        drop(d);
        r
    };
    assert_eq!(fresh_alice.len(), 2, "{fresh_alice:?}");
    assert_eq!(fresh_bob.len(), 1, "{fresh_bob:?}");

    let index = s.data.join("index");
    assert!(corrupt_format(&index) > 0);
    let text = std::fs::read_to_string(&s.config).unwrap();
    let with = |roles: &str, policy: &str, name: &str| {
        let p = dir.path().join(name);
        std::fs::write(
            &p,
            text.replace("roles = [\"sync\", \"index\", \"serve\"]", roles)
                .replace(
                    "disk_floor_gb = 0",
                    &format!("disk_floor_gb = 0\non_format_mismatch = \"{policy}\""),
                ),
        )
        .unwrap();
        p
    };

    // `fail`: the process ends with the contract message; nothing moved.
    let fail = with(
        "roles = [\"sync\", \"index\", \"serve\"]",
        "fail",
        "fail.toml",
    );
    let mut d = spawn(&fail, &[]);
    let status = eventually(Duration::from_secs(60), "exit under fail", || {
        d.child.try_wait().unwrap()
    });
    assert!(!status.success());
    std::thread::sleep(Duration::from_millis(200));
    let log = d.log.lock().unwrap().clone();
    assert!(log.contains("rebuild the index"), "{log}");
    assert!(log.contains("on_format_mismatch"), "{log}");
    assert!(moved_aside(&s.data).is_empty());
    drop(d);

    // `rebuild`, serve-only: bound, not ready, uniform after auth.
    let serve_cfg = with("roles = [\"serve\"]", "rebuild", "serve.toml");
    let mut serve = spawn(&serve_cfg, &[]);
    let q = serve.wait_bound(Duration::from_secs(60));
    let ops = serve.wait_ops(Duration::from_secs(10));
    eventually(Duration::from_secs(30), "not_ready: rebuilding", || {
        let (st, b) = common::request(&ops, "GET", "/readyz", None, b"");
        let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
        (st == 503 && v["serve"]["not_ready"] == "rebuilding" && v["ready"] == false).then_some(())
    });
    let want = json!({"error": {"code": "not_ready", "detail": "index is being built", "hint": "retry later"}});
    for (who, name, args) in [
        (ALICE, "search_code", json!({"query": "lft_alpha_seed"})),
        (BOB, "search_code", json!({"query": "lft_alpha_seed"})),
        (ALICE, "list_refs", json!({"repo": "alpha"})),
        (ALICE, "list_refs", json!({"repo": "no-such-repo"})),
    ] {
        let (st, v) = tool(&q, who, name, args);
        assert_eq!((st, &v), (503, &want));
    }
    let (st, _) = tool(&q, "garbage", "search_code", json!({"query": "x"}));
    assert_eq!(st, 401, "authentication comes first");
    let (st, b) = common::request(&q, "GET", "/healthz", None, b"");
    assert_eq!((st, b.as_slice()), (503, b"not_ready".as_slice()));
    let (st, b) = common::request(&ops, "GET", "/healthz", None, b"");
    assert_eq!(
        (st, b.as_slice()),
        (200, b"ok".as_slice()),
        "liveness stays ok"
    );
    // MCP: initialize and tools/list answer; a tool call is the tool error.
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}});
    let (st, v) = common::mcp(&q, Some(ALICE), &init);
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["result"]["serverInfo"]["name"], "lanternfish", "{v}");
    let list = json!({"jsonrpc":"2.0","id":2,"method":"tools/list"});
    let (st, tools_not_ready) = common::mcp(&q, Some(ALICE), &list);
    assert_eq!(st, 200, "{tools_not_ready}");
    assert!(
        !tools_not_ready["result"]["tools"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let call = json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"search_code","arguments":{"query":"lft_alpha_seed"}}});
    let (st, v) = common::mcp(&q, Some(ALICE), &call);
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["result"]["isError"], true, "{v}");
    assert_eq!(v["result"]["structuredContent"], want, "{v}");
    let (st, _) = common::mcp(&q, Some("garbage"), &call);
    assert_eq!(st, 401);
    // It waits; it does not exit.
    std::thread::sleep(Duration::from_secs(1));
    assert!(serve.child.try_wait().unwrap().is_none(), "serve exited");
    assert!(
        serve
            .events
            .lock()
            .unwrap()
            .iter()
            .all(|v| v["event"] != "listening" || v["listener"] != "query"),
        "served before a generation was rebuilt"
    );

    // The index role (another process) rebuilds; serve switches over.
    let idx_cfg = with("roles = [\"sync\", \"index\"]", "rebuild", "index.toml");
    let mut ix = spawn(&idx_cfg, &[]);
    assert!(
        serve
            .wait_event(0, Duration::from_secs(120), |v| {
                v["event"] == "listening" && v["listener"] == "query"
            })
            .is_some(),
        "serve: {}\nindex: {}",
        serve.log.lock().unwrap(),
        ix.log.lock().unwrap()
    );
    assert_eq!(hits(&q, ALICE, "lft_"), fresh_alice);
    assert_eq!(hits(&q, BOB, "lft_"), fresh_bob);
    let (st, tools_serving) = common::mcp(&q, Some(ALICE), &list);
    assert_eq!(st, 200);
    assert_eq!(tools_serving["result"], tools_not_ready["result"]);
    eventually(Duration::from_secs(30), "ready after rebuild", || {
        let (st, _) = common::request(&ops, "GET", "/readyz", None, b"");
        (st == 200).then_some(())
    });
    // F2: the serve-only process sees the other process's sync role, by
    // its sweeps and its heartbeat (written to the store).
    let (_, b) = common::request(&ops, "GET", "/readyz", None, b"");
    let v: Value = serde_json::from_slice(&b).unwrap();
    let hosts = v["perms"]["hosts"].as_object().expect("perms.hosts");
    assert!(!hosts.is_empty(), "{v}");
    for f in hosts.values() {
        assert!(
            f["sync_heartbeat_age_s"].as_u64().is_some_and(|a| a < 120),
            "{v}"
        );
        assert!(f["sweep_age_s"].as_u64().is_some_and(|a| a < 120), "{v}");
    }
    eventually(Duration::from_secs(30), "old index removed", || {
        moved_aside(&s.data).is_empty().then_some(())
    });
    for e in [
        "index_format_mismatch",
        "index_moved_aside",
        "index_rebuilt",
    ] {
        assert!(
            ix.wait_event(0, Duration::from_secs(10), |v| v["event"] == e)
                .is_some(),
            "{e}: {}",
            ix.log.lock().unwrap()
        );
    }
    drop(ix);
    drop(serve);
}

/// A repository over a limit of the index: the log names it, the status
/// counts it, and a caller who can read it is told that it is held, with no
/// advice to retry. Another caller is told nothing. The next start, with
/// the limit out of the way, indexes it.
#[test]
fn a_repo_over_a_limit_of_the_index_is_said_to_its_readers_only() {
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stand(dir.path(), &["alpha", "beta"]);
    s.write_config(&["alpha"], 0.05);
    let slow = [(
        lanternfish_index::limits::TEST_BUILD_TIME_ENV,
        "plain/alpha=900".to_string(),
    )];
    let mut d = spawn(&s.config, &slow);
    let q = d.wait_query(Duration::from_secs(120));
    let ops = d.wait_ops(Duration::from_secs(10));
    for (event, field, want) in [
        ("repo_build_time", "retry_in_s", json!(3600)),
        ("repo_isolated", "cause", json!("build_time")),
    ] {
        let found = d.wait_event(0, Duration::from_secs(30), |v| {
            v["event"] == event && v["repo"] == "plain/alpha" && v[field] == want
        });
        assert!(found.is_some(), "{event}: {}", d.log.lock().unwrap());
    }
    let (_, b) = common::request(&ops, "GET", "/readyz", None, b"");
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["index"]["withheld_repos"], 1, "{v}");
    assert_eq!(v["index"]["isolated_by_cause"], json!({"build_time": 1}));
    assert_eq!(v["index"]["compactions_over_limit"], 0);
    assert!(!String::from_utf8(b).unwrap().contains("alpha"));

    let ask = |who: &str, args: Value| tool(&q, who, "search_code", args).1;
    let all = json!({"query": "lft_"});
    let named = |repo: &str| json!({"query": "lft_", "scope": {"repos": [repo]}});
    eventually(Duration::from_secs(30), "alpha is held", || {
        let v = ask(ALICE, all.clone());
        let held = v["skipped"].as_array()?.iter().any(|x| {
            let hint = x["suggested"]["hint"].as_str().unwrap_or_default();
            x["reason"] == "repo_held"
                && x["scope"]["repo"] == "plain/alpha"
                && hint.contains("limit on what one repository may cost the index")
                && !hint.contains("retry")
        });
        held.then_some(())
    });
    for args in [all.clone(), named("plain/alpha")] {
        let v = ask(ALICE, args);
        assert_eq!(v["complete"], false, "{v}");
        assert!(!v.to_string().contains("ref_not_indexed"), "{v}");
    }
    // Bob reads neither: alpha is as absent as a repository that is not.
    let v = ask(BOB, all);
    assert!(!v.to_string().contains("alpha"), "{v}");
    assert!(!v.to_string().contains("repo_held"), "{v}");
    let (hidden, absent) = (
        ask(BOB, named("plain/alpha")),
        ask(BOB, named("plain/nosuch")),
    );
    let as_absent = norm(&hidden, "plain/alpha", "plain/nosuch");
    assert_eq!(as_absent, norm(&absent, "plain/alpha", "plain/nosuch"));
    drop(d);

    // From here on a served ref is said to be behind at once.
    let config = std::fs::read_to_string(&s.config).unwrap();
    let bound = "watch_current_s = 1\nindex_lag_bound_s = 0\n";
    let config = config.replace("watch_current_s = 1\n", bound);
    assert!(config.contains(bound));
    std::fs::write(&s.config, config).unwrap();
    let (mut d, q) = start(&s);
    wait_hits(&q, ALICE, "lft_alpha_seed", 1);
    let ask = |who: &str| tool(&q, who, "search_code", json!({"query": "lft_"})).1;
    eventually(Duration::from_secs(30), "nothing is held", || {
        (!ask(ALICE).to_string().contains("repo_held")).then_some(())
    });

    // Served, and its next tip is over a limit: nothing is published, and
    // it is said all the same. What is served still answers.
    let r = &s.remotes["alpha"];
    let main = r.refs()["refs/heads/main"].clone();
    r.set_ref("refs/heads/main", &r.commit_too_large_to_list(Some(&main)));
    let found = d.wait_event(0, Duration::from_secs(60), |v| {
        v["event"] == "repo_isolated"
            && v["repo"] == "plain/alpha"
            && v["cause"] == "git_limit"
            && v["held"] == true
    });
    assert!(found.is_some(), "{}", d.log.lock().unwrap());
    let v = eventually(Duration::from_secs(30), "alpha is held", || {
        let v = ask(ALICE);
        let skipped = v["skipped"].as_array()?;
        let held = skipped.iter().any(|x| x["reason"] == "repo_held");
        held.then_some(v)
    });
    let skipped = v["skipped"].to_string();
    assert!(skipped.contains("serves its last indexed content"), "{v}");
    assert!(skipped.contains("ref_stale"), "{v}");
    assert!(!skipped.contains("retry"), "{v}");
    wait_hits(&q, ALICE, "lft_alpha_seed", 1);
    let v = ask(BOB);
    assert!(!v.to_string().contains("alpha"), "{v}");
    assert!(!v.to_string().contains("repo_held"), "{v}");
    drop(d);
}

/// `v` with the per-call fields (`snapshot`, `generation`, `perm_as_of`)
/// blanked and every `from` string replaced by `to`, as JSON text.
fn norm(v: &Value, from: &str, to: &str) -> String {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        for k in ["snapshot", "generation", "perm_as_of"] {
            if o.contains_key(k) {
                o.insert(k.into(), Value::Null);
            }
        }
    }
    v.to_string().replace(from, to)
}

fn not_indexed(v: &Value, repo: &str, rf: Option<&str>) -> bool {
    v["skipped"].as_array().is_some_and(|s| {
        s.iter().any(|x| {
            x["reason"] == "ref_not_indexed"
                && x["scope"]["repo"] == repo
                && rf.map_or(x["scope"]["ref"].is_null(), |r| x["scope"]["ref"] == r)
        })
    })
}

/// TM-G10 (security-gaps §5.5): between the sync role's commit and the
/// publish, a visible new ref and a visible new repo answer
/// `ref_not_indexed` (`complete: false`, `index_lag_s > 0`, 422 on
/// `/api/search`), never an empty or partial answer presented as complete;
/// after the publish the normal answer with `index_lag_s = 0`. The publish
/// is held by running the roles split: `sync` + `serve` first, `index`
/// later. Hidden refs and repos stay byte-identical to absent ones and do
/// not move the lag.
#[test]
fn index_lag_and_ref_not_indexed_are_disclosed() {
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stand(dir.path(), &["alpha", "beta", "gamma"]);
    s.write_config(&["alpha", "gamma"], 0.05);
    let full = std::fs::read_to_string(&s.config).unwrap();
    let gamma_block = format!(
        "\n[[host.repo]]\npath = \"gamma\"\nurl = \"{}\"\nvisibility = \"private\"\n",
        s.urls["gamma"]
    );
    assert!(full.contains(&gamma_block));
    let with = |roles: &str, gamma: bool, name: &str| {
        let p = dir.path().join(name);
        let mut t = full.replace("roles = [\"sync\", \"index\", \"serve\"]", roles);
        if !gamma {
            t = t.replace(&gamma_block, "");
        }
        std::fs::write(&p, t).unwrap();
        p
    };

    // 1. A first generation without gamma.
    let first = with(
        "roles = [\"sync\", \"index\", \"serve\"]",
        false,
        "first.toml",
    );
    let alpha_id = {
        let mut d = spawn(&first, &[]);
        let q = d.wait_query(Duration::from_secs(120));
        wait_hits(&q, ALICE, "lft_alpha_seed", 1);
        let id = hits(&q, ALICE, "lft_alpha_seed")
            .into_iter()
            .next()
            .unwrap()
            .0;
        drop(d);
        id
    };
    let beta_id = alpha_id.replace("alpha", "beta");
    let gamma_id = alpha_id.replace("alpha", "gamma");

    // 2. New refs on the host; sync and serve only, so nothing publishes.
    for n in ["alpha", "beta"] {
        let r = &s.remotes[n];
        let main = r.refs()["refs/heads/main"].clone();
        let c = r.commit(Some(&main), &[("n.txt", &format!("lft_{n}_new"))]);
        r.set_ref("refs/heads/new", &c);
    }
    // O4: this serve role defaults `/api/search` to disclosed partial
    // results (`[serve.api_search]` through `run::http_config`); a
    // request may still ask for the strict answer.
    let held = with("roles = [\"sync\", \"serve\"]", true, "held.toml");
    let mut t = std::fs::read_to_string(&held).unwrap();
    t.push_str("\n[serve.api_search]\non_incomplete = \"disclose\"\n");
    std::fs::write(&held, t).unwrap();
    let mut d = spawn(&held, &[]);
    let q = d.wait_query(Duration::from_secs(120));
    let api = |path: &str, body: Value| {
        let (st, b) = common::request(&q, "POST", path, Some(ALICE), body.to_string().as_bytes());
        (st, serde_json::from_slice::<Value>(&b).unwrap())
    };
    let named = |who: &str, repo: &str, rf: &str| {
        tool(
            &q,
            who,
            "search_code",
            json!({"query": "lft_", "scope": {"repos": [repo]}, "refs": [rf], "k": null}),
        )
    };
    let v = eventually(Duration::from_secs(60), "ref_not_indexed for alpha", || {
        let (st, v) = named(ALICE, &alpha_id, "refs/heads/new");
        (st == 200 && not_indexed(&v, &alpha_id, Some("refs/heads/new"))).then_some(v)
    });
    assert_eq!(v["complete"], false, "{v}");
    assert!(v["index_lag_s"].as_u64().unwrap() >= 1, "{v}");
    assert!(v["results"].as_array().unwrap().is_empty(), "{v}");
    // A bare name and a glob select it too; the served main still answers.
    let (_, v) = named(ALICE, &alpha_id, "new");
    assert!(not_indexed(&v, &alpha_id, Some("refs/heads/new")), "{v}");
    let (_, v) = named(ALICE, &alpha_id, "refs/heads/*");
    assert!(not_indexed(&v, &alpha_id, Some("refs/heads/new")), "{v}");
    assert_eq!(v["complete"], false, "{v}");
    assert!(!v["results"].as_array().unwrap().is_empty(), "{v}");
    // A single-ref tool answers the error code.
    let (st, v) = tool(
        &q,
        ALICE,
        "read_file",
        json!({"repo": alpha_id, "ref": "refs/heads/new", "path": "n.txt"}),
    );
    assert_eq!(
        (st, &v["error"]["code"]),
        (400, &json!("ref_not_indexed")),
        "{v}"
    );
    let (st, v) = tool(&q, ALICE, "list_refs", json!({"repo": alpha_id}));
    assert_eq!(st, 200, "{v}");
    assert!(not_indexed(&v, &alpha_id, Some("refs/heads/new")), "{v}");
    assert_eq!(v["complete"], false, "{v}");
    // A new visible repo (once its permissions are swept) under the
    // default scope, and by name.
    let v = eventually(Duration::from_secs(60), "ref_not_indexed for gamma", || {
        let (_, v) = tool(&q, ALICE, "search_code", json!({"query": "lft_"}));
        not_indexed(&v, &gamma_id, None).then_some(v)
    });
    assert_eq!(v["complete"], false, "{v}");
    let (st, v) = tool(&q, ALICE, "list_refs", json!({"repo": gamma_id}));
    assert_eq!(
        (st, &v["error"]["code"]),
        (400, &json!("ref_not_indexed")),
        "{v}"
    );
    // The Zoekt-shaped endpoint never answers a short list in error mode
    // (asked for explicitly: this deployment defaults to disclose).
    let strict = json!({"Q": "lft_alpha_seed", "Opts": {"Lanternfish": {"Partial": "error"}}});
    let (st, body) = api("/api/search", strict.clone());
    assert_eq!(st, 422, "{body}");
    assert!(
        body["Lanternfish"]["index_lag_s"].as_u64().unwrap() >= 1,
        "{body}"
    );
    // O4, disclose mode (the configured default, and asked by
    // `?partial=`): a 200 with the results that exist, `complete: false`,
    // the not-indexed ref and repo named, one skipped shard per repo.
    let plain = json!({"Q": "lft_alpha_seed", "Opts": {}});
    for (path, body) in [
        ("/api/search", plain.clone()),
        ("/api/search?partial=disclose", plain.clone()),
    ] {
        let (st, v) = api(path, body);
        assert_eq!(st, 200, "{path}: {v}");
        let lf = &v["Lanternfish"];
        assert_eq!(lf["complete"], false, "{path}: {v}");
        assert!(not_indexed(lf, &alpha_id, Some("refs/heads/new")), "{v}");
        assert!(not_indexed(lf, &gamma_id, None), "{v}");
        assert_eq!(v["Result"]["ShardsSkipped"], 2, "{path}: {v}");
        assert_eq!(v["Result"]["FilesSkipped"], 0, "{path}: {v}");
        assert!(lf["index_lag_s"].as_u64().unwrap() >= 1, "{v}");
        assert!(
            v.to_string().contains(&alpha_id) && v["Result"]["FileCount"].as_u64() >= Some(1),
            "{path}: the served main still answers: {v}"
        );
    }

    // Hidden: bob (no grant on alpha) and alice on beta (no grant) get
    // byte for byte what a ref that never existed gets, lag included.
    for (who, repo) in [(BOB, &alpha_id), (ALICE, &beta_id)] {
        let (st_new, new) = named(who, repo, "refs/heads/new");
        let (st_never, never) = named(who, repo, "refs/heads/never");
        assert_eq!(st_new, st_never);
        assert_eq!(
            norm(&new, "refs/heads/new", "X"),
            norm(&never, "refs/heads/never", "X"),
            "{who} {repo}"
        );
        assert_eq!(new["index_lag_s"], 0, "{new}");
        for args in [
            json!({"repo": repo, "ref": "refs/heads/new", "path": "n.txt"}),
            json!({"repo": repo, "ref": "refs/heads/never", "path": "n.txt"}),
        ] {
            let (st, v) = tool(&q, who, "read_file", args);
            assert_eq!(st, 400);
            assert_eq!(v["error"]["code"], "unknown_repo", "{v}");
        }
    }
    let (_, bob_all) = tool(&q, BOB, "search_code", json!({"query": "lft_"}));
    assert_eq!(bob_all["index_lag_s"], 0, "{bob_all}");
    assert!(
        !bob_all.to_string().contains("ref_not_indexed"),
        "{bob_all}"
    );
    let (_, bob_gamma) = tool(&q, BOB, "list_refs", json!({"repo": gamma_id}));
    let (_, bob_none) = tool(
        &q,
        BOB,
        "list_refs",
        json!({"repo": gamma_id.replace("gamma", "nope")}),
    );
    assert_eq!(norm(&bob_gamma, "gamma", "X"), norm(&bob_none, "nope", "X"));

    // 3. The index role publishes: the normal answer, caught up.
    let index_only = with("roles = [\"index\"]", true, "index.toml");
    let ix = spawn(&index_only, &[]);
    let v = eventually(Duration::from_secs(120), "alpha new served", || {
        let (st, v) = named(ALICE, &alpha_id, "refs/heads/new");
        (st == 200 && !v["results"].as_array().unwrap().is_empty()).then_some(v)
    });
    let v = if v["index_lag_s"] == 0 {
        v
    } else {
        eventually(Duration::from_secs(60), "caught up", || {
            let (_, v) = named(ALICE, &alpha_id, "refs/heads/new");
            (v["index_lag_s"] == 0).then_some(v)
        })
    };
    assert_eq!(v["complete"], true, "{v}");
    assert!(!v.to_string().contains("ref_not_indexed"), "{v}");
    let v = eventually(Duration::from_secs(60), "gamma served", || {
        let (_, v) = tool(
            &q,
            ALICE,
            "search_code",
            json!({"query": "lft_", "k": null}),
        );
        (v["complete"] == true && v["index_lag_s"] == 0).then_some(v)
    });
    assert!(v.to_string().contains(&gamma_id), "{v}");
    // Caught up: 200 in both modes; disclose says complete, nothing
    // skipped.
    let (st, v) = api("/api/search", strict);
    assert_eq!(st, 200, "{v}");
    assert!(v.get("Lanternfish").is_none(), "{v}");
    for path in ["/api/search", "/api/search?partial=disclose"] {
        let (st, v) = api(path, plain.clone());
        assert_eq!(st, 200, "{path}: {v}");
        assert_eq!(v["Lanternfish"]["complete"], true, "{path}: {v}");
        assert_eq!(v["Lanternfish"]["skipped"], json!([]), "{path}: {v}");
        assert_eq!(v["Result"]["ShardsSkipped"], 0, "{path}: {v}");
    }
    drop(ix);
    drop(d);
}

/// `[index.nav] enabled` through the binary (nav design §5, §7.6, §18.5):
/// a serve-only process lists the `lf_nav_*` tools while not ready, the
/// same tools/list as once serving; the index role (another process)
/// builds nav with this binary's `__nav-worker`; the served answer is
/// syntactic for the grantee and empty for a principal without a grant.
#[test]
fn nav_end_to_end() {
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stand(dir.path(), &["alpha"]);
    let alpha = &s.remotes["alpha"];
    let main = alpha.refs()["refs/heads/main"].clone();
    let c = alpha.commit(
        Some(&main),
        &[
            ("a.txt", "lft_alpha_seed"),
            ("x.go", "package x\n\nfunc lftNavAlpha() {}\n"),
        ],
    );
    alpha.set_ref("refs/heads/main", &c);
    s.write_config(&["alpha"], 0.05);
    let text = std::fs::read_to_string(&s.config).unwrap() + "\n[index.nav]\nenabled = true\n";
    let with = |roles: &str, name: &str| {
        let p = dir.path().join(name);
        std::fs::write(
            &p,
            text.replace("roles = [\"sync\", \"index\", \"serve\"]", roles),
        )
        .unwrap();
        p
    };

    let mut serve = spawn(&with("roles = [\"serve\"]", "serve.toml"), &[]);
    let q = serve.wait_bound(Duration::from_secs(60));
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}});
    let (st, v) = common::mcp(&q, Some(ALICE), &init);
    assert_eq!(st, 200, "{v}");
    let list = json!({"jsonrpc":"2.0","id":2,"method":"tools/list"});
    let (st, not_ready) = common::mcp(&q, Some(ALICE), &list);
    assert_eq!(st, 200, "{not_ready}");
    let names = |v: &Value| -> Vec<String> {
        v["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    };
    for n in ["lf_nav_definitions", "lf_nav_references"] {
        assert!(names(&not_ready).iter().any(|x| x == n), "{not_ready}");
    }

    let ix = spawn(&with("roles = [\"sync\", \"index\"]", "index.toml"), &[]);
    assert!(
        serve
            .wait_event(0, Duration::from_secs(120), |v| {
                v["event"] == "listening" && v["listener"] == "query"
            })
            .is_some(),
        "serve: {}\nindex: {}",
        serve.log.lock().unwrap(),
        ix.log.lock().unwrap()
    );
    let (_, serving) = common::mcp(&q, Some(ALICE), &list);
    assert_eq!(serving["result"], not_ready["result"]);
    let defs = |who: &str| {
        let (st, v) = tool(
            &q,
            who,
            "lf_nav_definitions",
            json!({"symbol": "lftNavAlpha", "refs": ["refs/**"], "response_format": "detailed"}),
        );
        assert_eq!(st, 200, "{v}");
        v
    };
    let v = eventually(Duration::from_secs(60), "alice: nav definition", || {
        let v = defs(ALICE);
        (v["results"]["results"]
            .as_array()
            .is_some_and(|r| r.len() == 1))
        .then_some(v)
    });
    assert_eq!(v["results"]["nav"], "available", "{v}");
    let row = &v["results"]["results"][0];
    assert_eq!(
        (&row["tier"], &row["role"], &row["path"]),
        (&json!("syntactic"), &json!("definition"), &json!("x.go")),
        "{v}"
    );
    let b = defs(BOB);
    assert_eq!(b["results"]["results"], json!([]), "{b}");
    assert!(
        !serve.log.lock().unwrap().contains("nav_unavailable"),
        "served without nav"
    );
    drop(ix);
    drop(serve);
}

/// Review M3 (perm-freshness): only a process with the sync role applies
/// the config's operator links and explicit grants. The operator removes
/// alice's grant and a sync-role process applies that; a serve-only
/// replica then restarts on the OLD config (no sync process running). It
/// must not write the grant back: alice still sees nothing of alpha.
#[test]
fn a_serve_only_replica_with_an_old_config_restores_no_grant() {
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stand(dir.path(), &["alpha"]);
    s.write_config(&["alpha"], 0.05);
    let old = std::fs::read_to_string(&s.config).unwrap();
    {
        let (d, q) = start(&s);
        wait_hits(&q, ALICE, "lft_alpha_seed", 1);
        drop(d);
    }
    s.write_config(&[], 0.05);
    {
        let (d, q) = start(&s);
        wait_hits(&q, ALICE, "lft_alpha_seed", 0);
        drop(d);
    }
    let stale = dir.path().join("serve-old.toml");
    std::fs::write(
        &stale,
        old.replace(
            "roles = [\"sync\", \"index\", \"serve\"]",
            "roles = [\"serve\"]",
        ),
    )
    .unwrap();
    let mut serve = spawn(&stale, &[]);
    let q = serve.wait_query(Duration::from_secs(120));
    for _ in 0..6 {
        assert!(
            hits(&q, ALICE, "lft_alpha_seed").is_empty(),
            "a serve-only replica with an old config restored a removed grant"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(
        hits(&q, BOB, "lft_pub_seed").len(),
        1,
        "public still served"
    );
    drop(serve);
}

/// Review LOW 5 (lane index-robust): the run loop hands the serve role's
/// checksum failures to the index role. A base doc corrupted on disk after
/// the build fails its first read over the API; the next index round
/// compacts with reason `corrupt_content` and the doc is served again.
#[test]
fn a_corrupt_doc_found_by_a_read_triggers_a_repair_compaction() {
    use std::io::{Seek, SeekFrom, Write};
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stand(dir.path(), &["alpha"]);
    s.write_config(&["alpha"], 0.05);
    let (mut d, q) = start(&s);
    // Flip a byte of `pub`'s seed (never read yet) in the base content.
    let index = s.data.join("index");
    let rec = snapshot::read_record(&index).unwrap().unwrap();
    let path = index
        .join(&rec.base.dir)
        .join(lanternfish_index::format::CONTENT_FILE);
    let bytes = std::fs::read(&path).unwrap();
    let needle = b"lft_pub_seed";
    let at = bytes
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("seed in the base content")
        + 4;
    let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.seek(SeekFrom::Start(at as u64)).unwrap();
    f.write_all(&[bytes[at] ^ 0x20]).unwrap();
    f.sync_all().unwrap();
    drop(f);
    let (st, v) = tool(
        &q,
        BOB,
        "search_code",
        json!({"query": "lft_pub_seed", "k": null, "mode": "files"}),
    );
    assert_eq!(st, 500, "a corrupt doc is never served: {v}");
    assert_eq!(v["error"]["code"], "internal", "{v}");
    assert!(
        d.wait_event(0, Duration::from_secs(60), |v| {
            v["event"] == "generation_published" && v["reason"] == "corrupt_content"
        })
        .is_some(),
        "no repair compaction: {}",
        d.log.lock().unwrap()
    );
    // The serve role picks up the repaired generation at its next CURRENT
    // check (`watch_current_s`), so the publish event can come first: until
    // then the old generation still refuses the doc. Each answer meanwhile
    // must be that honest failure (500 `internal`) or the repaired
    // answer, never a 200 that misses the doc (the flake under load was
    // `wait_hits` treating the honest 500 as fatal).
    eventually(
        Duration::from_secs(60),
        "the repaired generation serves the doc",
        || {
            let (st, v) = tool(
                &q,
                BOB,
                "search_code",
                json!({"query": "lft_pub_seed", "k": null, "mode": "files", "refs": ["refs/**"]}),
            );
            if st == 500 {
                assert_eq!(v["error"]["code"], "internal", "{v}");
                return None;
            }
            assert_eq!(st, 200, "{v}");
            let mut got = BTreeSet::new();
            collect(&v["results"], &mut got);
            assert_eq!(got.len(), 1, "a 200 that misses the repaired doc: {v}");
            Some(())
        },
    );
}

/// `/readyz` `content_rules` and the `/metrics` text of a running daemon.
fn content_rules_ops(d: &Daemon) -> (Value, String) {
    let ops = d.ops.lock().unwrap().clone();
    let (st, b) = common::request(&ops, "GET", "/readyz", None, b"");
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert!(st == 200 || st == 503, "{st} {v}");
    let (_, m) = common::request(&ops, "GET", "/metrics", None, b"");
    (v["content_rules"].clone(), String::from_utf8(m).unwrap())
}

/// D42 upgrade through the daemon's own operator source (review M5: no
/// test double), with every role in one process. A 1 MiB index; the
/// config moves to the 2 MiB default:
///
/// - without disk headroom for a second base (the free-space seam) the
///   rebuild is deferred and `/readyz` says why (review M2), while pushes
///   still arrive under the served 1 MiB rules;
/// - with headroom, one rebuild; the 1.5 MiB file then answers by content;
/// - a serve-only node reports the served rules only: it does not know its
///   writer's configuration (review LOW), so no `configured`, no pending
///   flag and no configured gauges.
#[test]
fn content_rules_upgrade_is_reported_by_the_daemon() {
    const MIB: usize = 1 << 20;
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stand(dir.path(), &["alpha"]);
    let alpha = &s.remotes["alpha"];
    let mut big = String::from("lft_alpha_big\n");
    while big.len() < MIB + MIB / 2 {
        big.push_str("filler filler filler filler filler filler filler\n");
    }
    let main = alpha.refs()["refs/heads/main"].clone();
    let c1 = alpha.commit(
        Some(&main),
        &[("a.txt", "lft_alpha_seed"), ("big.txt", &big)],
    );
    alpha.set_ref("refs/heads/main", &c1);

    // The 1 MiB index.
    s.write_config_index(&["alpha"], 0.05, "max_content_bytes = 1048576");
    let (d, q) = start(&s);
    wait_hits(&q, ALICE, "lft_alpha_seed", 1);
    assert!(hits(&q, ALICE, "lft_alpha_big").is_empty());
    let (cr, m) = content_rules_ops(&d);
    assert_eq!(cr["served"]["max_content_bytes"], 1 << 20, "{cr}");
    assert_eq!(cr["configured"]["max_content_bytes"], 1 << 20, "{cr}");
    assert_eq!(cr["rebuild_pending"], false, "{cr}");
    assert_eq!(cr["rebuild_deferred"], Value::Null, "{cr}");
    assert!(m.contains("lf_content_rules_rebuild_pending 0\n"), "{m}");
    drop(d);

    // The 2 MiB default, on a disk with no headroom for a second base.
    s.write_config(&["alpha"], 0.05);
    let mut d = spawn(
        &s.config,
        &[(
            lanternfish_daemon::indexer::TEST_FREE_BYTES_ENV,
            "1".to_string(),
        )],
    );
    let q = d.wait_query(Duration::from_secs(120));
    let cr = eventually(Duration::from_secs(60), "rebuild deferred", || {
        let (cr, _) = content_rules_ops(&d);
        (cr["rebuild_deferred"] == "disk_headroom").then_some(cr)
    });
    assert_eq!(cr["served"]["max_content_bytes"], 1 << 20, "{cr}");
    assert_eq!(cr["configured"]["max_content_bytes"], 2 << 20, "{cr}");
    assert_eq!(cr["rebuild_pending"], true, "{cr}");
    assert_eq!(
        cr["note"], "rules rebuild deferred: not enough disk",
        "{cr}"
    );
    let (_, m) = content_rules_ops(&d);
    assert!(m.contains("lf_content_rules_rebuild_pending 1\n"), "{m}");
    assert!(m.contains("lf_content_rules_rebuild_deferred 1\n"), "{m}");
    assert!(m.contains("lf_content_max_bytes_served 1048576\n"), "{m}");
    assert!(
        m.contains("lf_content_max_bytes_configured 2097152\n"),
        "{m}"
    );
    assert!(
        d.events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e["event"] == "content_rules_rebuild_deferred"),
        "{}",
        d.log.lock().unwrap()
    );
    // Updates go on under the served rules.
    let c2 = alpha.commit(
        Some(&c1),
        &[("a.txt", "lft_alpha_while_deferred"), ("big.txt", &big)],
    );
    alpha.set_ref("refs/heads/main", &c2);
    wait_hits(&q, ALICE, "lft_alpha_while_deferred", 1);
    assert!(hits(&q, ALICE, "lft_alpha_big").is_empty());
    let (cr, _) = content_rules_ops(&d);
    assert_eq!(cr["served"]["max_content_bytes"], 1 << 20, "{cr}");
    drop(d);

    // Review L1: headroom, but a reader holds the publish lock shared (as
    // one resolving `CURRENT` does) for longer than a run's tries. The
    // rebuild publishes nothing and is `lock_busy`: not a failure (no
    // `index_failed`, `lf_index_failures_total` stays 0), counted in
    // `lf_index_lock_busy_total`, retried after a fixed delay; once the
    // reader lets go, the same daemon rebuilds.
    let reader = lanternfish_index::locks::publish_lock(
        &s.data.join("index"),
        lanternfish_core::LeaseMode::Shared,
        "test reader resolving CURRENT",
    )
    .unwrap();
    let (d, q) = start(&s);
    let cr = eventually(Duration::from_secs(90), "rebuild lock_busy", || {
        let (cr, _) = content_rules_ops(&d);
        (cr["rebuild_deferred"] == "lock_busy").then_some(cr)
    });
    assert_eq!(cr["served"]["max_content_bytes"], 1 << 20, "{cr}");
    assert_eq!(
        cr["note"], "rules rebuild deferred: index lock busy, retrying next run",
        "{cr}"
    );
    eventually(Duration::from_secs(60), "a second busy run", || {
        let (_, m) = content_rules_ops(&d);
        (!m.contains("lf_index_lock_busy_total 0\n") && !m.contains("lf_index_lock_busy_total 1\n"))
            .then_some(())
    });
    let (_, m) = content_rules_ops(&d);
    assert!(m.contains("lf_index_failures_total 0\n"), "{m}");
    {
        let ev = d.events.lock().unwrap();
        assert!(
            ev.iter().any(|e| e["event"] == "index_lock_busy"),
            "{}",
            d.log.lock().unwrap()
        );
        assert!(
            !ev.iter().any(|e| e["event"] == "index_failed"),
            "{}",
            d.log.lock().unwrap()
        );
    }
    assert!(hits(&q, ALICE, "lft_alpha_big").is_empty());
    drop(reader);

    // Headroom and a free lock: one rebuild under the configured rules,
    // by the same daemon.
    wait_hits(&q, ALICE, "lft_alpha_big", 1);
    let cr = eventually(Duration::from_secs(60), "rebuild settled", || {
        let (cr, _) = content_rules_ops(&d);
        (cr["rebuild_pending"] == false).then_some(cr)
    });
    assert_eq!(cr["served"]["max_content_bytes"], 2 << 20, "{cr}");
    assert_eq!(cr["rebuild_deferred"], Value::Null, "{cr}");
    assert_eq!(cr["note"], Value::Null, "{cr}");
    assert!(
        d.events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e["event"] == "content_rules_rebuild"),
        "{}",
        d.log.lock().unwrap()
    );
    drop(d);

    // A serve-only node configured with yet another cap claims nothing
    // about its writer.
    let serve_cfg = dir.path().join("serve-only.toml");
    let text = std::fs::read_to_string(&s.config).unwrap();
    std::fs::write(
        &serve_cfg,
        text.replace(
            "roles = [\"sync\", \"index\", \"serve\"]",
            "roles = [\"serve\"]",
        )
        .replace("[index]\n", "[index]\nmax_content_bytes = 1048576\n"),
    )
    .unwrap();
    let mut serve = spawn(&serve_cfg, &[]);
    let q = serve.wait_query(Duration::from_secs(120));
    wait_hits(&q, ALICE, "lft_alpha_big", 1);
    let (cr, m) = content_rules_ops(&serve);
    assert_eq!(cr["served"]["max_content_bytes"], 2 << 20, "{cr}");
    assert_eq!(cr["configured"], Value::Null, "{cr}");
    assert_eq!(cr["rebuild_pending"], Value::Null, "{cr}");
    assert!(m.contains("lf_content_max_bytes_served 2097152\n"), "{m}");
    assert!(!m.contains("lf_content_rules_rebuild_pending"), "{m}");
    assert!(!m.contains("lf_content_max_bytes_configured"), "{m}");
    drop(serve);
}

/// R67 (`status/rollback.md`): an index a newer release or builder wrote,
/// in a shape the pre-R67 matcher missed (a `BUILDER_VERSION` bump, a new
/// value in `CURRENT`), is rebuilt by the daemon process itself: it keeps
/// running, logs the mismatch with its reason, moves the old index aside,
/// serves the same answers again and deletes the moved-aside directory.
/// Under `fail` the process ends with the "rebuild the index" text.
#[test]
fn a_newer_release_index_is_rebuilt_by_the_running_daemon() {
    use lanternfish_index::refusal::{Artifact, RebuildReason};
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stand(dir.path(), &["alpha"]);
    s.write_config(&["alpha"], 0.05);
    let fresh = {
        let (d, q) = start(&s);
        wait_hits(&q, ALICE, "lft_alpha_seed", 1);
        let r = hits(&q, ALICE, "lft_");
        drop(d);
        r
    };
    assert!(!fresh.is_empty());
    let index = s.data.join("index");
    let text = std::fs::read_to_string(&s.config).unwrap();
    let fail = dir.path().join("fail.toml");
    std::fs::write(
        &fail,
        text.replace(
            "disk_floor_gb = 0",
            "disk_floor_gb = 0\non_format_mismatch = \"fail\"",
        ),
    )
    .unwrap();
    for reason in [
        RebuildReason::Builder,
        RebuildReason::Decoding(Artifact::Current),
        RebuildReason::UnverifiedFormatVersion,
    ] {
        lanternfish_index::tamper::future_release(&index, reason).unwrap();

        let mut d = spawn(&fail, &[]);
        let status = eventually(Duration::from_secs(60), "exit under fail", || {
            d.child.try_wait().unwrap()
        });
        assert!(!status.success(), "{reason:?}");
        std::thread::sleep(Duration::from_millis(200));
        let log = d.log.lock().unwrap().clone();
        assert!(log.contains("rebuild the index"), "{reason:?}: {log}");
        assert!(moved_aside(&s.data).is_empty());
        drop(d);

        let (mut d, q) = start(&s);
        assert!(
            d.wait_event(0, Duration::from_secs(60), |v| {
                v["event"] == "index_format_mismatch" && v["reason"] == reason.as_str()
            })
            .is_some(),
            "{reason:?}: {}",
            d.log.lock().unwrap()
        );
        wait_hits(&q, ALICE, "lft_alpha_seed", 1);
        assert_eq!(hits(&q, ALICE, "lft_"), fresh, "{reason:?}");
        assert!(d.child.try_wait().unwrap().is_none(), "{reason:?}: exited");
        if reason.keeps_old() {
            // Kept for the operator, said at error; never removed.
            assert!(
                d.wait_event(0, Duration::from_secs(30), |v| {
                    v["event"] == "index_rebuild_kept_old"
                        && v["level"] == "error"
                        && v["reason"] == reason.as_str()
                })
                .is_some(),
                "{reason:?}: {}",
                d.log.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(500));
            let kept = moved_aside(&s.data);
            assert_eq!(kept.len(), 1, "{reason:?}: {kept:?}");
            drop(d);
            for p in kept {
                std::fs::remove_dir_all(s.data.join(p)).unwrap();
            }
            continue;
        }
        eventually(Duration::from_secs(30), "old index removed", || {
            moved_aside(&s.data).is_empty().then_some(())
        });
        drop(d);
    }
}

/// R158: a disk-floor episode on a first start ends at the first index run
/// after space is freed. Freeing space does not wake the index role; that
/// run comes after the failure backoff of the last skip. Within it,
/// `/readyz` drops the `disk_floor` reason everywhere it showed
/// (`index.index_failing_reason`, `index.index_failing_s`,
/// `serve.not_ready`), and one `disk_floor_cleared` info line says so with
/// the episode's numbers.
#[test]
fn a_freed_disk_floor_clears_readiness_and_says_so() {
    const GIB: u64 = 1 << 30;
    let _serial = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stand(dir.path(), &["alpha"]);
    s.write_config(&["alpha"], 0.05);
    let toml = std::fs::read_to_string(&s.config).unwrap();
    std::fs::write(
        &s.config,
        toml.replace("disk_floor_gb = 0", "disk_floor_gb = 1"),
    )
    .unwrap();
    // Below the 1 GiB floor, read again at every measurement.
    let free = dir.path().join("free_bytes");
    std::fs::write(&free, "1").unwrap();
    let mut d = spawn(
        &s.config,
        &[(
            lanternfish_daemon::indexer::TEST_FREE_BYTES_FILE_ENV,
            free.display().to_string(),
        )],
    );
    let _ = d.wait_bound(Duration::from_secs(60));
    let ops = d.wait_ops(Duration::from_secs(10));
    let readyz = || {
        let (st, b) = common::request(&ops, "GET", "/readyz", None, b"");
        (
            st,
            serde_json::from_slice::<Value>(&b).unwrap_or(Value::Null),
        )
    };

    // Skipped for the floor: every reason shows it.
    d.wait_event(0, Duration::from_secs(60), |v| {
        v["event"] == "disk_floor" && v["level"] == "error"
    })
    .unwrap_or_else(|| panic!("no disk_floor skip: {}", d.log.lock().unwrap()));
    let (st, v) = eventually(Duration::from_secs(10), "readyz shows disk_floor", || {
        let (st, v) = readyz();
        (v["index"]["index_failing_reason"] == "disk_floor").then_some((st, v))
    });
    assert_eq!(st, 503, "{v}");
    assert_eq!(v["serve"]["not_ready"], "disk_floor", "{v}");
    assert!(v["index"]["index_failing_s"].is_u64(), "{v}");

    // Free space. The next run (after the backoff of the last skip)
    // builds and clears the episode.
    let freed = std::time::Instant::now();
    std::fs::write(&free, (1u64 << 40).to_string()).unwrap();
    let (st, v) = eventually(Duration::from_secs(400), "readyz clears disk_floor", || {
        let (st, v) = readyz();
        (v["index"]["index_failing_reason"].is_null()
            && v["index"]["index_failing_s"].is_null()
            && v["serve"]["not_ready"].is_null())
        .then_some((st, v))
    });
    let took = freed.elapsed();
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["ready"], true, "{v}");
    let i = d
        .wait_event(0, Duration::from_secs(5), |v| {
            v["event"] == "disk_floor_cleared"
        })
        .unwrap_or_else(|| panic!("no disk_floor_cleared: {}", d.log.lock().unwrap()));
    let (cleared, skips_logged) = {
        let ev = d.events.lock().unwrap();
        let skips = ev[..i]
            .iter()
            .filter(|v| v["event"] == "disk_floor")
            .count() as u64;
        (ev[i].clone(), skips)
    };
    // Within one backoff of the last skip (plus slack for a loaded host).
    let skips = u32::try_from(skips_logged).unwrap();
    let bound = lanternfish_daemon::indexer::backoff(skips) + Duration::from_secs(15);
    assert!(
        took <= bound,
        "cleared {took:?} after freeing, bound {bound:?}"
    );
    assert_eq!(cleared["level"], "info", "{cleared}");
    assert_eq!(cleared["role"], "index", "{cleared}");
    assert_eq!(cleared["free_bytes"], 1u64 << 40, "{cleared}");
    assert_eq!(cleared["floor_bytes"], GIB, "{cleared}");
    assert_eq!(cleared["skips"], skips_logged, "{cleared}");
    assert_eq!(cleared["outcome"], "published", "{cleared}");
    assert!(cleared["blocked_s"].is_u64(), "{cleared}");

    // Once per episode: the runs after the clear find nothing changed and
    // log nothing more. A second episode (space short again, and a push so
    // that a run has something to build) logs its own clear, with its own
    // skips.
    let alpha = &s.remotes["alpha"];
    let main = alpha.refs()["refs/heads/main"].clone();
    let q = d.wait_bound(Duration::from_secs(5));
    wait_hits(&q, ALICE, "lft_alpha_seed", 1);
    std::fs::write(&free, "1").unwrap();
    let c1 = alpha.commit(Some(&main), &[("a.txt", "lft_alpha_floor2")]);
    alpha.set_ref("refs/heads/main", &c1);
    let first_skip = d
        .wait_event(i + 1, Duration::from_secs(60), |v| {
            v["event"] == "disk_floor"
        })
        .unwrap_or_else(|| panic!("no second disk_floor skip: {}", d.log.lock().unwrap()));
    eventually(
        Duration::from_secs(10),
        "readyz shows disk_floor again",
        || (readyz().1["index"]["index_failing_reason"] == "disk_floor").then_some(()),
    );
    std::fs::write(&free, (1u64 << 40).to_string()).unwrap();
    let j = d
        .wait_event(first_skip, Duration::from_secs(400), |v| {
            v["event"] == "disk_floor_cleared"
        })
        .unwrap_or_else(|| panic!("no second disk_floor_cleared: {}", d.log.lock().unwrap()));
    wait_hits(&q, ALICE, "lft_alpha_floor2", 1);
    // Runs after the second clear find nothing changed: give them time to
    // log a duplicate, were there one.
    std::thread::sleep(Duration::from_secs(5));
    let ev = d.events.lock().unwrap().clone();
    let clears: Vec<usize> = ev
        .iter()
        .enumerate()
        .filter(|(_, v)| v["event"] == "disk_floor_cleared")
        .map(|(k, _)| k)
        .collect();
    assert_eq!(clears, vec![i, j], "exactly one clear per episode");
    let second_skips = ev[i..j]
        .iter()
        .filter(|v| v["event"] == "disk_floor")
        .count() as u64;
    assert!(second_skips >= 1);
    assert_eq!(ev[j]["skips"], second_skips, "{}", ev[j]);
    assert_eq!(ev[j]["outcome"], "published", "{}", ev[j]);
}

/// The operator's counters of `[scip]` are of the whole index, hidden
/// repositories included, so no answer to a client has them. Every tool that is
/// listed is called, and whatever else the query listener has. The word alone is
/// looked for: nothing in this stand has it otherwise. The server's sources must
/// not name them either.
#[test]
fn scip_counts_are_not_in_any_client_answer() {
    let _serial = common::serial();
    const OPS: &str = "ops-token-scip-0123456789abcdef0123";
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stand(dir.path(), &["alpha", "beta"]);
    s.write_config(&["alpha"], 0.05);
    let (store, token) = (dir.path().join("indexes"), dir.path().join("ops.token"));
    private_file(&token, OPS);
    // Of the repository that nobody may see. It is no index, and is refused.
    let commit = s.remotes["beta"].refs()["refs/heads/main"].clone();
    let filed = store.join("plain%2Fbeta").join(&commit);
    std::fs::create_dir_all(&filed).unwrap();
    std::fs::write(store.join(".lanternfish-store"), b"").unwrap();
    std::fs::write(filed.join("x.scip"), b"no index").unwrap();
    let sum = ring::digest::digest(&ring::digest::SHA256, b"no index");
    let sum: String = sum.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let index = json!({"name": "x.scip", "bytes": 8, "sha256": sum, "root": ""});
    let manifest = json!({"format": 1, "repo": "plain/beta", "commit": commit, "indexes": [index]});
    std::fs::write(filed.join("index.json"), manifest.to_string()).unwrap();
    let text = std::fs::read_to_string(&s.config).unwrap();
    let text = text.replace(
        "[ops]\n",
        &format!("[ops]\ntoken = \"file:{}\"\n", token.display()),
    );
    let more = format!(
        "\n[index.nav]\nenabled = true\n[history]\nenabled = true\n[scip]\nstore = \"{}\"\n",
        store.display()
    );
    std::fs::write(&s.config, text + &more).unwrap();
    let (d, q) = start(&s);
    let ops = d.ops.lock().unwrap().clone();
    eventually(
        Duration::from_secs(60),
        "a count of a hidden commit",
        || {
            let (_, m) = common::request(&ops, "GET", "/metrics", Some(OPS), b"");
            let m = String::from_utf8(m).unwrap();
            m.contains("lf_scip_commits{state=\"refused\"} 1\n")
                .then_some(())
        },
    );

    let clean = |what: &str, body: &str| {
        assert!(!body.to_lowercase().contains("scip"), "{what}: {body}");
    };
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "t", "version": "0"}}});
    clean(
        "initialize",
        &common::mcp(&q, Some(ALICE), &init).1.to_string(),
    );
    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    let (_, listed) = common::mcp(&q, Some(ALICE), &list);
    clean("tools/list", &listed.to_string());
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert!(tools.len() > 10, "{listed}");
    let main = "refs/heads/main";
    let mut answered = 0;
    for name in tools.iter().map(|t| t["name"].as_str().unwrap()) {
        let args = match name {
            "search_code" | "explain_query" => json!({"query": "lft_alpha_seed"}),
            "glob" => json!({"pattern": "**"}),
            "list_repos" => json!({}),
            "lf_nav_definitions" | "lf_nav_references" => json!({"symbol": "seed"}),
            "compare_revisions" => json!({"repo": "plain/alpha", "base": main, "head": main}),
            _ => json!({"repo": "plain/alpha", "ref": main, "path": "a.txt"}),
        };
        for repo in ["plain/alpha", "plain/beta"] {
            let args = args.to_string().replace("plain/alpha", repo);
            let args: Value = serde_json::from_str(&args).unwrap();
            let (status, v) = tool(&q, ALICE, name, args.clone());
            answered += usize::from(status == 200);
            clean(name, &v.to_string());
            let call = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": name, "arguments": args}});
            clean(name, &common::mcp(&q, Some(ALICE), &call).1.to_string());
        }
    }
    assert!(answered > 8, "{answered}");
    let paths = [
        "/healthz",
        "/readyz",
        "/metrics",
        "/v1/identity",
        "/v1/whoami",
        "/",
    ];
    for path in paths {
        for who in [None, Some(ALICE)] {
            let (_, body) = common::request(&q, "GET", path, who, b"");
            clean(path, &String::from_utf8_lossy(&body));
        }
    }
    drop(d);

    fn sources(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            match path.is_dir() {
                true => sources(&path, out),
                false => out.push(path),
            }
        }
    }
    let mut files = Vec::new();
    let server = Path::new(env!("CARGO_MANIFEST_DIR")).join("../lanternfish-server/src");
    sources(&server, &mut files);
    assert!(files.len() > 20);
    for file in files {
        let text = std::fs::read(&file).unwrap();
        let text = String::from_utf8_lossy(&text);
        for name in ["lf_scip", "scip_status", "ScipStatus", "CommitState"] {
            assert!(!text.contains(name), "{}: {name}", file.display());
        }
    }
}
