//! Nav measurement (docs/design/nav.md §6.6, slice 2): a tool, not a
//! gate (`--ignored`). Dev-machine numbers are **non-gating**. Run in release:
//!
//! ```text
//! cargo test --release -p lanternfish-index --test nav_measure -- --ignored --nocapture
//! ```
//!
//! It reports, as JSON on stdout:
//! - the fixture corpus and a source-tree corpus (this workspace's own
//!   files) built with nav off, nav in-process and nav through workers:
//!   wall time, `lanternfish.idx`, `content.bin` and `nav.lfnav` bytes;
//! - a 10-step update sequence over the source-tree corpus: per step the
//!   records parsed and reused, and the update time with nav on and off;
//! - every `(blob, grammar)`'s in-process parse time, and its margin under
//!   the 10 s backstop (acceptance: at least 10x for every blob).
//!
//! With `LANTERNFISH_NAV_MEASURE_INDEX=<index dir>` it also times every
//! `(blob, grammar)` of that index (T0, say) for the margin.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{ref_at, repo_entry, tree_commit};
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::{NAV_FILE, NavBuild, generation_pairs};
use lanternfish_nav::{NavLimits, ParseBackend, WorkerCommand, WorkerConfig, extract};

const BACKSTOP: Duration = Duration::from_secs(10);

fn worker() -> NavBuild {
    let mut cfg = WorkerConfig::new(WorkerCommand {
        program: PathBuf::from(env!("CARGO_BIN_EXE_lanternfish")),
        args: vec!["__nav-worker".into()],
    });
    cfg.test_hook = None;
    NavBuild::new(ParseBackend::Worker(cfg))
}

fn size(p: &Path) -> u64 {
    std::fs::metadata(p).map_or(0, |m| m.len())
}

fn timed_index(m: &Manifest, dir: &Path, nav: Option<NavBuild>) -> (f64, SpikeEngine) {
    let _ = std::fs::remove_dir_all(dir);
    let mut e = match nav {
        Some(n) => SpikeEngine::legacy_d2().with_nav(n),
        None => SpikeEngine::legacy_d2(),
    };
    let t = Instant::now();
    e.index(m, dir).unwrap();
    (t.elapsed().as_secs_f64(), e)
}

/// Best of three builds per mode, and the sizes.
fn corpus_report(name: &str, m: &Manifest, root: &Path) -> serde_json::Value {
    let best = |nav: Option<NavBuild>, sub: &str| {
        let dir = root.join(format!("{name}-{sub}"));
        let mut t = f64::MAX;
        for _ in 0..3 {
            t = t.min(timed_index(m, &dir, nav.clone()).0);
        }
        (t, dir)
    };
    let (t_off, d_off) = best(None, "off");
    let (t_in, d_in) = best(Some(NavBuild::in_process()), "inproc");
    let (t_w, d_w) = best(Some(worker()), "worker");
    let idx = size(&d_off.join("lanternfish.idx"));
    let content = size(&d_off.join("content.bin"));
    let nav = size(&d_w.join(NAV_FILE));
    assert_eq!(
        nav,
        size(&d_in.join(NAV_FILE)),
        "worker and in-process files differ in size"
    );
    assert_eq!(
        std::fs::read(d_w.join(NAV_FILE)).unwrap(),
        std::fs::read(d_in.join(NAV_FILE)).unwrap(),
        "worker and in-process files differ"
    );
    let stats = String::from_utf8(
        lanternfish_nav::file::NavFile::parse(std::fs::read(d_w.join(NAV_FILE)).unwrap())
            .unwrap()
            .stats()
            .to_vec(),
    )
    .unwrap();
    serde_json::json!({
        "corpus": name,
        "label": lanternfish_core::NON_GATING_LABEL,
        "index_bytes": idx,
        "content_bytes": content,
        "nav_bytes": nav,
        "nav_pct_of_content": 100.0 * nav as f64 / content.max(1) as f64,
        "nav_pct_of_index": 100.0 * nav as f64 / idx.max(1) as f64,
        "build_secs_nav_off": t_off,
        "build_secs_nav_in_process": t_in,
        "build_secs_nav_worker": t_w,
        "build_pct_added_worker": 100.0 * (t_w - t_off) / t_off,
        "nav_file_stats": serde_json::from_str::<serde_json::Value>(&stats).unwrap(),
    })
}

/// Per-(blob, grammar) in-process parse time over an open index.
fn margin_report(name: &str, e: &SpikeEngine) -> serde_json::Value {
    let g = e.snapshot().unwrap().as_generation();
    let limits = NavLimits::default();
    let mut times: Vec<(f64, usize, String)> = Vec::new();
    let mut bytes = 0u64;
    for (d, gr) in generation_pairs(g).unwrap() {
        let c = g.content(d).unwrap();
        let t = Instant::now();
        let ex = extract(gr, c, &limits);
        let secs = t.elapsed().as_secs_f64();
        std::hint::black_box(&ex);
        bytes += c.len() as u64;
        times.push((
            secs,
            c.len(),
            format!("{}:{}", gr.name(), g.blob_key(d).unwrap()),
        ));
    }
    times.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total: f64 = times.iter().map(|t| t.0).sum();
    let q = |p: f64| {
        times
            .get(((times.len().max(1) - 1) as f64 * p).round() as usize)
            .map_or(0.0, |t| t.0 * 1e3)
    };
    let worst = times.last().cloned().unwrap_or((0.0, 0, String::new()));
    serde_json::json!({
        "corpus": name,
        "label": lanternfish_core::NON_GATING_LABEL,
        "pairs": times.len(),
        "bytes": bytes,
        "parse_secs_total": total,
        "mb_per_sec_one_core": bytes as f64 / 1e6 / total.max(1e-9),
        "ms_p50": q(0.5),
        "ms_p99": q(0.99),
        "ms_max": worst.0 * 1e3,
        "max_blob_bytes": worst.1,
        "max_blob": worst.2,
        "margin_under_backstop_x": BACKSTOP.as_secs_f64() / worst.0.max(1e-9),
        "margin_ok_10x": worst.0 * 10.0 <= BACKSTOP.as_secs_f64(),
        "pairs_over_one_tenth_backstop": times
            .iter()
            .filter(|t| t.0 * 10.0 > BACKSTOP.as_secs_f64())
            .count(),
        "pairs_over_100ms": times.iter().filter(|t| t.0 > 0.1).count(),
        "slowest": times
            .iter()
            .rev()
            .take(5)
            .map(|t| serde_json::json!({"ms": t.0 * 1e3, "bytes": t.1, "blob": t.2}))
            .collect::<Vec<_>>(),
    })
}

/// This workspace's own source files (Rust, plus the nav golden files of
/// every grammar), as `(path, bytes)`.
fn source_files() -> Vec<(String, Vec<u8>)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut out = Vec::new();
    let mut stack = vec![root.join("crates"), root.join("scripts")];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if lanternfish_nav::grammar_of(&p.to_string_lossy()).is_some()
                || p.extension().is_some_and(|x| x == "md" || x == "toml")
            {
                let rel = p
                    .strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.push((rel, std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

fn step_files(base: &[(String, Vec<u8>)], step: usize) -> Vec<(String, Vec<u8>)> {
    let mut v = base.to_vec();
    for s in 1..=step {
        // 3 edits, 1 add, 1 rename per step.
        for k in 0..3 {
            let i = (s * 37 + k * 101) % v.len();
            v[i].1
                .extend_from_slice(format!("\n// step {s} edit {k}\n").as_bytes());
        }
        let i = (s * 53) % v.len();
        let mut add = v[i].clone();
        add.0 = format!("added/step{s}/{}", add.0.rsplit('/').next().unwrap());
        add.1
            .extend_from_slice(format!("\n// added at step {s}\n").as_bytes());
        v.push(add);
        let j = (s * 71 + 7) % v.len();
        v[j].0 = format!("renamed/step{s}/{}", v[j].0.rsplit('/').next().unwrap());
    }
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v.dedup_by(|a, b| a.0 == b.0);
    v
}

#[test]
#[ignore = "measurement tool (non-gating): run in release with --ignored --nocapture"]
fn measure_nav() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let mut report = serde_json::Map::new();

    let fx = lanternfish_core::fixtures::build(&root.join("fx")).unwrap();
    report.insert("fixtures".into(), corpus_report("fixtures", &fx, root));

    let mirror = root.join("src.git");
    let base = source_files();
    let commits: Vec<(String, String)> = (0..=10)
        .map(|s| {
            let files = step_files(&base, s);
            let b: Vec<(&str, &[u8])> = files
                .iter()
                .map(|(p, d)| (p.as_str(), d.as_slice()))
                .collect();
            tree_commit(&mirror, &format!("refs/heads/step{s}"), &b)
        })
        .collect();
    let manifest_at = |s: usize| {
        let mut m = Manifest {
            format_version: 1,
            tier: "nav-measure".into(),
            repos: vec![repo_entry(
                "self/src",
                &mirror,
                vec![ref_at("refs/heads/main", &commits[s])],
            )],
        };
        m.sort();
        m
    };
    report.insert(
        "source_tree".into(),
        corpus_report("source_tree", &manifest_at(0), root),
    );

    // The 10-step update sequence, nav (workers) and no nav in lockstep.
    let (d_on, d_off) = (root.join("seq-on"), root.join("seq-off"));
    let (_, mut on) = timed_index(&manifest_at(0), &d_on, Some(worker()));
    let (_, mut off) = timed_index(&manifest_at(0), &d_off, None);
    let mut steps = Vec::new();
    let (mut parsed, mut reused) = (0u64, 0u64);
    for s in 1..=10 {
        let m = manifest_at(s);
        let t0 = Instant::now();
        let st = on.update(&m, &d_on).unwrap();
        let t_on = t0.elapsed().as_secs_f64();
        let t0 = Instant::now();
        off.update(&m, &d_off).unwrap();
        let t_off = t0.elapsed().as_secs_f64();
        let n = &st.extra["nav"];
        parsed += n["parsed"].as_u64().unwrap();
        reused += n["reused"].as_u64().unwrap();
        steps.push(serde_json::json!({
            "step": s,
            "records": n["records"],
            "parsed": n["parsed"],
            "reused": n["reused"],
            "base_doc_records": n["base_doc_records"],
            "nav_bytes": n["file_bytes"],
            "update_secs_nav": t_on,
            "update_secs_no_nav": t_off,
        }));
    }
    report.insert(
        "update_sequence".into(),
        serde_json::json!({
            "label": lanternfish_core::NON_GATING_LABEL,
            "steps": steps,
            "parsed_total": parsed,
            "reused_total": reused,
            "reuse_rate": reused as f64 / (parsed + reused).max(1) as f64,
        }),
    );

    let mut margins = vec![margin_report("source_tree", &on)];
    let (_, fxe) = timed_index(&fx, &root.join("fx-margin"), None);
    margins.push(margin_report("fixtures", &fxe));
    if let Ok(dir) = std::env::var("LANTERNFISH_NAV_MEASURE_INDEX") {
        let mut e = SpikeEngine::legacy_d2();
        e.open_current(Path::new(&dir)).unwrap();
        margins.push(margin_report(&dir, &e));
    }
    report.insert("margins".into(), serde_json::json!(margins));
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
}
