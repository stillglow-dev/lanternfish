//! Review M2 (lane index-robust D1), non-gating measurement: the cost of
//! per-document checksums on the server's `search_code` path, per
//! `content_verify` mode (D40), and of the scrub on foreground queries. Run in release:
//! `cargo test --release -p lanternfish-server --test doc_sums_cost -- --ignored --nocapture`.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lanternfish_core::HashAlgo;
use lanternfish_core::manifest::{RefEntry, RepoEntry};
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::search_code::{SearchCodeArgs, search_code};
use lanternfish_server::snapshot::{CurrentSource, IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::visibility::AllVisible;
use serde_json::json;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "user.name=m",
            "-c",
            "user.email=m@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A repo of `n` files of ~1.5 KiB of pseudo-random tokens.
fn corpus(dir: &Path, n: usize) -> Manifest {
    let wt = dir.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    git(&wt, &["init", "-q", "-b", "main"]);
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    for i in 0..n {
        let mut s = String::new();
        for l in 0..40 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            s.push_str(&format!(
                "line {l} token_{} word{} Value{}\n",
                x % 997,
                x % 61,
                x % 13
            ));
        }
        let d = wt.join(format!("d{}", i % 40));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(format!("f{i}.txt")), s).unwrap();
    }
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-q", "-m", "c"]);
    let commit = git(&wt, &["rev-parse", "HEAD"]);
    let tree = git(&wt, &["rev-parse", "HEAD^{tree}"]);
    let bare = dir.join("m.git");
    git(dir, &["clone", "-q", "--bare", "wt", "m.git"]);
    let mut m = Manifest {
        format_version: 1,
        tier: "cost".into(),
        repos: vec![RepoEntry {
            repo_id: "cost/one".into(),
            host: "synth.invalid".into(),
            clone_url: "https://synth.invalid/cost/one.git".into(),
            mirror_path: bare,
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs: vec![RefEntry {
                name: "refs/heads/main".into(),
                commit,
                root_tree: tree,
            }],
        }],
    };
    m.sort();
    m
}

fn core_over(spike: &Arc<SpikeSnapshot>) -> Core {
    let snap: Arc<dyn IndexSnapshot> = spike.clone();
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        Arc::new(StaticSource::new(snap)),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig {
            budgets: Budgets::default(),
            ..Default::default()
        },
    )
}

fn release() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    }
}

fn core_over_current(src: &Arc<CurrentSource>) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        src.clone(),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig::default(),
    )
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

const QUERIES: [(&str, &str); 3] = [
    ("literal", r#"{"query": "token_42 "}"#),
    (
        "case-insensitive",
        r#"{"query": "value7", "case_sensitive": false}"#,
    ),
    ("exhaustive", r#"{"query": "word3", "k": null}"#),
];

/// D40 measurement, on the server path (CurrentSource, as the daemon
/// serves): (a) `off`; (b) `first-read` cold, the first query after the
/// files are opened (a fresh source per sample; the page cache is warm, so
/// "cold" means unverified); (c) `first-read` warm, repeat queries on one
/// source; (e) warm with the scrub running continuously at the default
/// cap (32 MiB/s). 31 samples each, medians; the warm modes interleave
/// (a, c, e) per round so drift hits them alike.
fn measure_modes(idx: &Path) {
    use lanternfish_index::reader::ContentVerify;
    use lanternfish_index::scrub::{ScrubConfig, Scrubber};
    let open = |v| Arc::new(CurrentSource::open_with_verify(idx, None, None, v).unwrap());
    for (name, args) in QUERIES {
        let a: SearchCodeArgs = serde_json::from_str(args).unwrap();
        let run = |core: &Core| {
            let t = Instant::now();
            search_code(core, &Principal::user("m"), &a, CancelToken::new()).unwrap();
            t.elapsed()
        };
        let cold = median(
            (0..31)
                .map(|_| run(&core_over_current(&open(ContentVerify::FirstRead))))
                .collect(),
        );
        let off_src = open(ContentVerify::Off);
        let on_src = open(ContentVerify::FirstRead);
        let scrubbed_src = open(ContentVerify::FirstRead);
        let (off, on, scrubbed) = (
            core_over_current(&off_src),
            core_over_current(&on_src),
            core_over_current(&scrubbed_src),
        );
        let _scrub = Scrubber::spawn(
            ScrubConfig {
                interval: Duration::from_millis(1),
                ..ScrubConfig::default()
            },
            scrubbed_src.scrub_source(),
        )
        .unwrap();
        for c in [&off, &on, &scrubbed] {
            run(c);
        }
        let (mut a_off, mut a_on, mut a_scrub) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..31 {
            a_off.push(run(&off));
            a_on.push(run(&on));
            a_scrub.push(run(&scrubbed));
        }
        let t = on_src.scrub_source().verify_totals();
        eprintln!(
            "server search_code {name}: off {:?} | first-read cold {:?} | warm {:?} | warm + scrub \
             {:?} | verified {} docs, {} bytes, warm hashed nothing more ({} build) [{}]",
            median(a_off),
            cold,
            median(a_on),
            median(a_scrub),
            t.docs_verified,
            t.bytes_verified,
            release(),
            lanternfish_index::NON_GATING_LABEL
        );
    }
}

#[test]
#[ignore = "measurement (non-gating): run in release with --ignored --nocapture"]
fn server_search_overhead_non_gating() {
    let dir = tempfile::tempdir().unwrap();
    let m = corpus(dir.path(), 4000);
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    measure_modes(&idx);
}

/// Review M2 (gating): a query hashes only what it verifies. With `k: 1`
/// the verifier stops after the first group, so the bytes hashed are a
/// small part of the exhaustive run's; sizing the candidates
/// (`candidate_bytes`) reads no content (`content_len`).
#[test]
fn a_limited_query_hashes_only_what_it_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let m = corpus(dir.path(), 400);
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let spike = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
    let core = core_over(&spike);
    let hashed = |args: serde_json::Value| {
        let a: SearchCodeArgs = serde_json::from_value(args).unwrap();
        let h0 = spike.generation().base_index().hashed_bytes();
        search_code(&core, &Principal::user("m"), &a, CancelToken::new()).unwrap();
        spike.generation().base_index().hashed_bytes() - h0
    };
    // k: 1 first, on a fresh mapping (nothing verified yet); then the
    // exhaustive run on another fresh mapping.
    let one = hashed(json!({"query": "word3", "k": 1}));
    let spike2 = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
    let core2 = core_over(&spike2);
    let a: SearchCodeArgs = serde_json::from_value(json!({"query": "word3", "k": null})).unwrap();
    search_code(&core2, &Principal::user("m"), &a, CancelToken::new()).unwrap();
    let all = spike2.generation().base_index().hashed_bytes();
    assert!(
        all > 100_000,
        "the exhaustive run verifies many docs: {all}"
    );
    assert!(
        one * 10 < all,
        "k: 1 hashed {one} bytes, the exhaustive run {all}"
    );
}
