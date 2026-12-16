//! End-to-end CLI test in a temporary data root:
//! materialize → run rg → run grep → compare (agree, engine FN, CRITICAL).

use std::path::Path;
use std::process::Command;

use lanternfish_core::query::write_queries_jsonl;
use lanternfish_core::{DataLayout, Hit, HitSet, fixtures};
use lanternfish_oracle::TruthKind;
use lanternfish_oracle::truth::{GroupLines, TruthReader};

/// A compact truth entry as a [`HitSet`].
fn read_truth(dir: &Path, id: &str) -> HitSet {
    let mut set = HitSet::new();
    for g in TruthReader::open(&dir.join(format!("{id}.truth.zst"))).unwrap() {
        let (g, lines) = g.unwrap();
        let GroupLines::Lines(lines) = lines else {
            panic!("{id}: no lines");
        };
        for line_number in lines {
            set.insert(Hit {
                repo: g.repo.clone(),
                ref_name: g.ref_name.clone(),
                path: g.path.clone(),
                line_number,
                line_text: None,
            });
        }
    }
    set
}

fn cli(data: &Path, args: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_lanternfish-oracle"))
        .args(args)
        .arg("--data")
        .arg(data)
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status.code().unwrap_or(-1), text)
}

#[test]
fn materialize_run_compare() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path();
    let layout = DataLayout::new(data);
    fixtures::build(&layout.fixtures()).unwrap();
    let golden = fixtures::golden().unwrap();
    let queries: Vec<_> = golden.iter().map(|c| c.query.clone()).collect();
    let qpath = layout.queries("golden", "dev");
    std::fs::create_dir_all(qpath.parent().unwrap()).unwrap();
    write_queries_jsonl(&qpath, &queries).unwrap();

    let (code, out) = cli(data, &["materialize", "--tier", "fixtures"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("22 unique blobs"), "{out}");
    assert!(out.contains("non-gating (macOS dev box)"), "{out}");
    assert!(layout.blobs().join("occurrences/fixtures.jsonl").exists());
    // Re-materializing writes nothing new.
    let (code, out) = cli(data, &["materialize", "--tier", "fixtures"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("0 written, 22 already stored"), "{out}");

    for engine in ["rg", "grep"] {
        let (code, out) = cli(
            data,
            &[
                "run", "--tier", "fixtures", "--engine", engine, "--set", "golden",
            ],
        );
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("non-gating (macOS dev box)"), "{out}");
    }
    // The truth entries are the golden expectations, stored compactly.
    let truth = |e: &str| layout.truth_dir("fixtures", "golden", e);
    for case in &golden {
        let set = read_truth(&truth("rg"), &case.query.id);
        assert_eq!(set, case.expected_set(), "{}", case.query.id);
        let meta = lanternfish_oracle::truth::read_meta(
            &truth("rg").join(format!("{}.meta.json", case.query.id)),
        )
        .unwrap();
        assert_eq!(meta.hits as usize, case.expected.len());
        assert_eq!(meta.kind, TruthKind::Lines);
        assert_eq!(meta.provenance.oracle, "rg");
    }
    // A second run reuses every entry (the cache key still matches).
    let (code, out) = cli(
        data,
        &[
            "run", "--tier", "fixtures", "--engine", "rg", "--set", "golden",
        ],
    );
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("(28 cached, 0 oversized"), "{out}");

    let compare = |extra: &[&str]| {
        let mut args = vec![
            "compare", "--tier", "fixtures", "--set", "golden", "--a", "rg", "--b", "grep",
        ];
        args.extend_from_slice(extra);
        cli(data, &args)
    };
    let (code, out) = compare(&[]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("28 agree"), "{out}");

    // An "engine" (hit files, as `lanternfish search --out-dir` writes) that is
    // rg with one hit dropped: a false negative.
    let fake = truth("fake");
    std::fs::create_dir_all(&fake).unwrap();
    for case in &golden {
        read_truth(&truth("rg"), &case.query.id)
            .write_jsonl(fake.join(format!("{}.jsonl", case.query.id)))
            .unwrap();
    }
    let g13 = fake.join("G13.jsonl");
    let mut set = HitSet::read_jsonl(&g13).unwrap();
    let first = set.keys().next().unwrap().clone();
    set = set.iter().filter(|h| h.key() != first).collect();
    set.write_jsonl(&g13).unwrap();
    let report = data.join("report.json");
    let (code, out) = compare(&["--engine", "fake", "--report", report.to_str().unwrap()]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("ENGINE-FAILURE\tG13"), "{out}");
    assert!(out.contains("(1 false negatives)"), "{out}");
    assert!(std::fs::read_to_string(&report).unwrap().contains("G13"));

    // Oracle disagreement is CRITICAL (exit 2), whatever the engine did.
    std::fs::remove_file(truth("grep").join("G13.meta.json")).unwrap();
    std::fs::copy(&g13, truth("grep").join("G13.jsonl")).unwrap();
    let (code, out) = compare(&[]);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("CRITICAL\tG13"), "{out}");

    // Oversized truth: counts and digests only. rg and grep still agree by
    // digest; a wrong engine is a failure without line examples.
    for engine in ["rg", "grep"] {
        let (code, out) = cli(
            data,
            &[
                "run",
                "--tier",
                "fixtures",
                "--engine",
                engine,
                "--set",
                "golden",
                "--max-truth-hits",
                "3",
                "--out",
                truth(&format!("{engine}-small")).to_str().unwrap(),
            ],
        );
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("oversized: counts and digests only"), "{out}");
    }
    let meta =
        lanternfish_oracle::truth::read_meta(&truth("rg-small").join("G13.meta.json")).unwrap();
    assert_eq!(meta.kind, TruthKind::GroupDigests);
    let small = |extra: &[&str]| {
        let mut args = vec![
            "compare",
            "--tier",
            "fixtures",
            "--set",
            "golden",
            "--a",
            "rg-small",
            "--b",
            "grep-small",
        ];
        args.extend_from_slice(extra);
        cli(data, &args)
    };
    let (code, out) = small(&[]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("28 agree"), "{out}");
    let (code, out) = small(&["--engine", "fake"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("ENGINE-FAILURE\tG13"), "{out}");
    assert!(out.contains("engine digest differs (oversized"), "{out}");

    // The disk guard stops `run` before any work, with the flag named.
    let (code, out) = cli(
        data,
        &[
            "run",
            "--tier",
            "fixtures",
            "--engine",
            "rg",
            "--set",
            "golden",
            "--refresh",
            "--min-free-gb",
            "1000000000",
        ],
    );
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("--min-free-gb"), "{out}");
    let (code, out) = cli(
        data,
        &[
            "run",
            "--tier",
            "fixtures",
            "--engine",
            "rg",
            "--set",
            "golden",
            "--refresh",
            "--max-truth-cache-gb",
            "0.000001",
        ],
    );
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("--max-truth-cache-gb"), "{out}");

    // `run` refuses to proceed without a reverse index.
    let empty = tempfile::tempdir().unwrap();
    fixtures::build(&DataLayout::new(empty.path()).fixtures()).unwrap();
    let (code, out) = cli(
        empty.path(),
        &[
            "run",
            "--tier",
            "fixtures",
            "--engine",
            "rg",
            "--queries",
            qpath.to_str().unwrap(),
            "--out",
            empty.path().join("o").to_str().unwrap(),
        ],
    );
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("materialize"), "{out}");
}
