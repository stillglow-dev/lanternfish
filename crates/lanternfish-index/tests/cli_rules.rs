//! Review M3 (content-rules lane): every `lanternfish` command that opens
//! or writes over an existing index uses the content rules recorded in
//! it, never a default; `compact` keeps them unless a flag says
//! otherwise; `index` builds under its flags over the daemon's default
//! (2 MiB, no globs).
//!
//! Before the fix every command but `index` used `SkipRules::LEGACY_D2`:
//! the readers refused a 2 MiB index, `update` refused it as "rules
//! changed", and `compact` silently rebuilt it under 1 MiB.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::{query, ref_at, repo_entry, tree_commit};
use lanternfish_core::{Manifest, SkipRules};
use lanternfish_index::Snapshot;

const MIB: usize = 1 << 20;

/// A text file of about `len` bytes whose first line is `token`.
fn text(token: &str, len: usize) -> Vec<u8> {
    let mut s = format!("{token}\n");
    while s.len() < len {
        s.push_str("filler filler filler filler filler filler filler\n");
    }
    s.into_bytes()
}

struct Fx {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    /// The first manifest and a second one (`small.txt` changed).
    pa: PathBuf,
    pb: PathBuf,
}

fn fixture() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_owned();
    let repo = root.join("r.git");
    let mid = text("MID_TOKEN", MIB + MIB / 2);
    let big = text("BIG_TOKEN", 3 * MIB);
    let asset = text("ASSET_TOKEN", MIB + MIB / 2);
    let files = |small: &'static [u8]| -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("small.txt", small.to_vec()),
            ("mid.txt", mid.clone()),
            ("big.txt", big.clone()),
            ("assets/asset.txt", asset.clone()),
            ("vendor/v.txt", b"VENDOR_TOKEN\n".to_vec()),
        ]
    };
    let mk = |refname: &str, fs: &[(&'static str, Vec<u8>)], path: &Path| {
        let borrowed: Vec<(&str, &[u8])> = fs.iter().map(|(p, d)| (*p, d.as_slice())).collect();
        let c = tree_commit(&repo, refname, &borrowed);
        let mut m = Manifest {
            format_version: 1,
            tier: "cli-rules".into(),
            repos: vec![repo_entry(
                "r/one",
                &repo,
                vec![ref_at("refs/heads/main", &c)],
            )],
        };
        m.sort();
        m.save(path).unwrap();
    };
    let pa = root.join("a.json");
    let pb = root.join("b.json");
    mk("refs/heads/a", &files(b"SMALL_TOKEN\n"), &pa);
    mk("refs/heads/b", &files(b"SMALL_TOKEN_TWO\n"), &pb);
    Fx {
        _tmp: tmp,
        root,
        pa,
        pb,
    }
}

/// `lanternfish <cmd...> --manifest M --index-dir D <extra...>`.
fn cli(cmd: &[&str], extra: &[&str], manifest: &Path, dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lanternfish"))
        .args(cmd)
        .arg("--manifest")
        .arg(manifest)
        .arg("--index-dir")
        .arg(dir)
        .args(extra)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn ok(what: &str, out: &Output) -> String {
    assert!(
        out.status.success(),
        "{what}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The rules recorded in `dir`, and its content-indexed paths.
fn state(dir: &Path) -> (SkipRules, Vec<String>) {
    let s = Snapshot::open(dir, None).unwrap();
    let mut paths: Vec<String> = s
        .occurrences()
        .unwrap()
        .into_iter()
        .map(|(_, _, p, _)| p)
        .collect();
    paths.sort();
    paths.dedup();
    (s.as_generation().content_rules().clone(), paths)
}

fn rules(cap: u64, always: &[&str], never: &[&str]) -> SkipRules {
    SkipRules::with_max_content_bytes(cap)
        .unwrap()
        .with_globs(
            always.iter().map(|s| s.to_string()).collect(),
            never.iter().map(|s| s.to_string()).collect(),
        )
        .unwrap()
}

#[test]
fn every_command_uses_the_index_s_recorded_rules() {
    let fx = fixture();
    let dir = fx.root.join("index");
    let two = rules(2 * MIB as u64, &[], &[]);

    // `index`: the daemon's default, 2 MiB, no globs.
    ok("index", &cli(&["index"], &[], &fx.pa, &dir));
    let (r, paths) = state(&dir);
    assert_eq!(r, two);
    assert_eq!(
        paths,
        ["assets/asset.txt", "mid.txt", "small.txt", "vendor/v.txt"],
        "1.5 MiB has content under 2 MiB; 3 MiB is path-only"
    );

    // The readers open it under its own rules.
    let out = ok(
        "search",
        &cli(&["search"], &["--pattern", "MID_TOKEN"], &fx.pa, &dir),
    );
    assert!(out.contains("mid.txt"), "{out}");
    ok("verify", &cli(&["verify"], &[], &fx.pa, &dir));
    let qf = fx.root.join("q.jsonl");
    let qs = [
        query("mid", "MID_TOKEN", false, true, None),
        query("big", "BIG_TOKEN", false, true, None),
        query("small", "SMALL_TOKEN", false, true, None),
    ];
    std::fs::write(
        &qf,
        qs.iter()
            .map(|q| serde_json::to_string(q).unwrap() + "\n")
            .collect::<String>(),
    )
    .unwrap();
    let qs_arg = qf.to_str().unwrap();
    // `check` walks under the index's rules: under LEGACY_D2 it would
    // disagree on mid.txt.
    ok(
        "check",
        &cli(&["check"], &["--queries", qs_arg], &fx.pa, &dir),
    );
    ok(
        "catalog check",
        &cli(&["catalog", "check"], &[], &fx.pa, &dir),
    );
    ok(
        "catalog stats",
        &cli(&["catalog", "stats"], &[], &fx.pa, &dir),
    );
    ok("nav info", &cli(&["nav", "info"], &[], &fx.pa, &dir));
    let bg = fx.root.join("bigrams.json");
    ok(
        "bigrams",
        &cli(&["bigrams"], &["--out", bg.to_str().unwrap()], &fx.pa, &dir),
    );

    // `update` keeps them (its `--check` walks under them).
    ok("update", &cli(&["update"], &["--check"], &fx.pb, &dir));
    let (r, paths) = state(&dir);
    assert_eq!(r, two);
    assert_eq!(
        paths,
        ["assets/asset.txt", "mid.txt", "small.txt", "vendor/v.txt"]
    );

    // `compact` without flags keeps them.
    ok("compact", &cli(&["compact"], &[], &fx.pb, &dir));
    assert_eq!(state(&dir), (two.clone(), paths.clone()));

    // `compact` with flags replaces only what they name.
    ok(
        "compact 1 MiB + never",
        &cli(
            &["compact"],
            &[
                "--max-content-bytes",
                "1048576",
                "--never-index-content",
                "vendor/**",
            ],
            &fx.pb,
            &dir,
        ),
    );
    let (r, paths) = state(&dir);
    assert_eq!(r, rules(MIB as u64, &[], &["vendor/**"]));
    assert_eq!(paths, ["small.txt"]);
    ok("compact again", &cli(&["compact"], &[], &fx.pb, &dir));
    assert_eq!(state(&dir).0, rules(MIB as u64, &[], &["vendor/**"]));
    ok(
        "compact --no-content-globs",
        &cli(&["compact"], &["--no-content-globs"], &fx.pb, &dir),
    );
    let (r, paths) = state(&dir);
    assert_eq!(r, rules(MIB as u64, &[], &[]));
    assert_eq!(paths, ["small.txt", "vendor/v.txt"]);

    // `index` over the existing generation: its flags over the default,
    // never the old index's rules. Under a 1 MiB cap the always glob lifts
    // assets/ (to the always-ceiling); mid.txt is path-only.
    ok(
        "index always",
        &cli(
            &["index"],
            &[
                "--max-content-bytes",
                "1048576",
                "--always-index-content",
                "assets/**",
            ],
            &fx.pb,
            &dir,
        ),
    );
    let (r, paths) = state(&dir);
    assert_eq!(r, rules(MIB as u64, &["assets/**"], &[]));
    assert_eq!(
        paths,
        ["assets/asset.txt", "small.txt", "vendor/v.txt"],
        "the always glob lifts assets/ to the always ceiling"
    );
    let out = ok(
        "search asset",
        &cli(&["search"], &["--pattern", "ASSET_TOKEN"], &fx.pb, &dir),
    );
    assert!(out.contains("assets/asset.txt"), "{out}");
}

#[test]
fn content_rule_flags_are_validated() {
    let fx = fixture();
    let over = (lanternfish_core::HARD_MAX_CONTENT_BYTES + 1).to_string();
    for (args, what) in [
        (vec!["--max-content-bytes", "0"], "zero cap"),
        (
            vec!["--max-content-bytes", over.as_str()],
            "cap over the hard maximum",
        ),
        (vec!["--never-index-content", "src/{a"], "an invalid glob"),
    ] {
        let dir = fx.root.join(format!("bad-{}", what.replace(' ', "-")));
        let out = cli(&["index"], &args, &fx.pa, &dir);
        assert!(!out.status.success(), "{what} accepted");
        assert!(
            !dir.join(lanternfish_index::snapshot::CURRENT_FILE).exists(),
            "{what}: nothing is built"
        );
    }
    // A conflicting pair is refused by the parser.
    let dir = fx.root.join("conflict");
    let out = cli(
        &["index"],
        &["--no-content-globs", "--never-index-content", "x/**"],
        &fx.pa,
        &dir,
    );
    assert!(!out.status.success());
}
