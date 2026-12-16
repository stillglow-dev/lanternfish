//! Zoekt adapter on the fixture corpus. Skipped when the pinned Zoekt
//! binaries are not installed (`scripts/build_zoekt.sh`).
//!
//! Every golden case must match exactly except the ones explained by
//! `zoekt::KNOWN_DEVIATIONS`; this test pins that list so a new mismatch
//! (an adapter bug) fails loudly.

use std::collections::BTreeMap;

use lanternfish_core::DataLayout;
use lanternfish_harness::runner::{self, RunConfig, Status};

#[test]
fn zoekt_matches_golden_except_documented_deviations() {
    if !lanternfish_harness::zoekt::zoekt_available() {
        eprintln!("skipping: zoekt binaries not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let data = DataLayout::new(dir.path());
    lanternfish_core::fixtures::build(&data.fixtures()).unwrap();
    let cfg = RunConfig::new(data, "fixtures").unwrap();
    let out = runner::run(&cfg, &["zoekt".to_string()]).unwrap();
    let r = &out.reports[0];
    assert!(r.index_error.is_none(), "{:?}", r.index_error);
    assert!(!r.known_deviations.is_empty());

    // id -> (expected false negatives, expected extras), exhaustive mode.
    let expected: BTreeMap<&str, (usize, usize)> = BTreeMap::from([
        ("G04", (0, 1)), // symlink target string indexed as content
        ("G05", (0, 1)), // non-UTF-8 path indexed
        ("G06", (1, 0)), // NUL after 8 KiB: Zoekt treats the file as binary
        ("G09", (0, 1)), // Unicode folding: U+212A KELVIN SIGN
        ("G10", (0, 1)), // Unicode folding: U+017F LONG S
        ("G18", (0, 1)), // non-UTF-8 path file content
        ("G24", (0, 1)), // Unicode folding: É ~ é
        ("G26", (0, 1)), // LFS pointer indexed as content
    ]);
    let mut actual = BTreeMap::new();
    for q in &r.queries {
        let e = q.exhaustive.as_ref().unwrap();
        assert_ne!(e.status, Status::Error, "{}: {:?}", q.id, e.detail);
        if e.status != Status::Pass {
            actual.insert(q.id.as_str(), (e.false_negatives, e.extra));
        }
        let t = q.topk.as_ref().unwrap();
        assert_eq!(
            t.status == Status::Pass,
            e.status == Status::Pass,
            "{}: top-k {:?} vs exhaustive {:?}",
            q.id,
            t.detail,
            e.detail
        );
    }
    assert_eq!(actual, expected);
}

/// Write a blob, a one-file tree and a commit into `git_dir`; return the
/// commit id.
fn commit_file(git_dir: &std::path::Path, path: &str, content: &[u8]) -> String {
    commit_files(git_dir, &[(path, content)])
}

/// Write one blob per file, a flat tree and a commit into `git_dir`; return
/// the commit id.
fn commit_files(git_dir: &std::path::Path, files: &[(&str, &[u8])]) -> String {
    use lanternfish_core::git::git_cmd;
    use std::io::Write;
    use std::process::Stdio;
    let run = |cmd: &mut std::process::Command, input: &[u8]| {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{cmd:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let mut entries = String::new();
    for (path, content) in files {
        let blob = run(
            git_cmd(git_dir).args(["hash-object", "-w", "--stdin"]),
            content,
        );
        entries.push_str(&format!("100644 blob {blob}\t{path}\n"));
    }
    let tree = run(git_cmd(git_dir).args(["mktree"]), entries.as_bytes());
    run(
        git_cmd(git_dir)
            .args(["commit-tree", &tree, "-m", "t"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid"),
        b"",
    )
}

/// Zoekt replaces the content of every file it skips with the one line
/// `NOT-INDEXED: <reason>`. Against the real binaries, the adapter must drop
/// exactly those placeholder files (counting them) in both parse paths, and
/// keep a real file whose lines merely start with the marker.
#[test]
fn zoekt_not_indexed_placeholders_are_dropped() {
    use lanternfish_core::git::{GitRepo, git_cmd, hardened_git};
    use lanternfish_core::{Engine, Filters, Manifest, Query, QueryClass, RepoEntry, SearchOpts};
    if !lanternfish_harness::zoekt::zoekt_available() {
        eprintln!("skipping: zoekt binaries not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("skips.git");
    let ok = hardened_git()
        .args(["init", "--bare", "-q", "-b", "main"])
        .arg(&git_dir)
        .status()
        .unwrap();
    assert!(ok.success());
    let c = commit_files(
        &git_dir,
        &[
            ("bin.dat", b"NOT-INDEXED\0binary\n"),
            (
                "real.txt",
                b"NOT-INDEXED: contains binary content\nNOT-INDEXED: x\n",
            ),
            ("tiny.txt", b"ab"),
        ],
    );
    let ok = git_cmd(&git_dir)
        .args(["update-ref", "refs/heads/main", &c])
        .status()
        .unwrap();
    assert!(ok.success());
    let m = Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "T0".into(),
        repos: vec![RepoEntry {
            repo_id: "example.invalid/skips".into(),
            host: "example.invalid".into(),
            clone_url: "https://example.invalid/skips.git".into(),
            mirror_path: git_dir.clone(),
            hash_algo: Default::default(),
            default_branch: "refs/heads/main".into(),
            refs: GitRepo::open(&git_dir).unwrap().list_refs().unwrap(),
        }],
    };
    m.validate().unwrap();
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let mut z = lanternfish_harness::zoekt::ZoektEngine::new();
    z.index(&m, &index_dir).unwrap();
    let q = Query {
        id: "q".into(),
        class: QueryClass::C1,
        pattern: "NOT-INDEXED: ".into(),
        is_regex: false,
        case_sensitive: true,
        filters: Filters::default(),
        k: None,
    };
    let lean = SearchOpts {
        exhaustive: true,
        ..SearchOpts::default()
    };
    for opts in [SearchOpts::exhaustive(), lean] {
        let r = z.search(&q, &opts).unwrap();
        assert!(r.complete);
        let got: Vec<(&str, u64)> = r
            .hits
            .iter()
            .map(|h| (h.path.as_str(), h.line_number))
            .collect();
        assert_eq!(got, [("real.txt", 1), ("real.txt", 2)], "{opts:?}");
        // bin.dat (binary) and tiny.txt (too few trigrams).
        assert_eq!(r.stats.extra["zoekt_not_indexed_files"], 2, "{opts:?}");
    }
}

/// T0 smoke test: two T0 mirrors use the reftable backend (refs differing
/// only in case), which go-git cannot open. The adapter must index them
/// through a files-backend copy, with both case-colliding refs intact.
#[test]
fn zoekt_indexes_a_reftable_mirror_with_case_colliding_refs() {
    use lanternfish_core::git::{GitRepo, git_cmd, hardened_git};
    use lanternfish_core::{Engine, Filters, Manifest, Query, QueryClass, RepoEntry, SearchOpts};
    if !lanternfish_harness::zoekt::zoekt_available() {
        eprintln!("skipping: zoekt binaries not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("reftable.git");
    let ok = hardened_git()
        .args([
            "init",
            "--bare",
            "-q",
            "--ref-format=reftable",
            "-b",
            "main",
        ])
        .arg(&git_dir)
        .status()
        .unwrap();
    assert!(ok.success());
    let lower = commit_file(&git_dir, "a.txt", b"needle_lower\n");
    let upper = commit_file(&git_dir, "a.txt", b"other\nneedle_upper\n");
    for (name, c) in [("refs/heads/main", &lower), ("refs/heads/Main", &upper)] {
        let ok = git_cmd(&git_dir)
            .args(["update-ref", name, c])
            .status()
            .unwrap();
        assert!(ok.success());
    }
    let refs = GitRepo::open(&git_dir).unwrap().list_refs().unwrap();
    assert_eq!(refs.len(), 2);
    let m = Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "T0".into(),
        repos: vec![RepoEntry {
            repo_id: "example.invalid/reftable".into(),
            host: "example.invalid".into(),
            clone_url: "https://example.invalid/reftable.git".into(),
            mirror_path: git_dir.clone(),
            hash_algo: Default::default(),
            default_branch: "refs/heads/main".into(),
            refs,
        }],
    };
    m.validate().unwrap();
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let mut z = lanternfish_harness::zoekt::ZoektEngine::new();
    let stats = z.index(&m, &index_dir).unwrap();
    assert_eq!(stats.repos, 1);
    assert_eq!(
        stats.extra["zoekt_reftable_converted"],
        serde_json::json!(["example.invalid/reftable"])
    );
    assert!(
        !index_dir.join("files-backend").exists(),
        "copy not cleaned up"
    );
    let q = Query {
        id: "q".into(),
        class: QueryClass::C1,
        pattern: "needle_".into(),
        is_regex: false,
        case_sensitive: true,
        filters: Filters::default(),
        k: None,
    };
    let r = z.search(&q, &SearchOpts::exhaustive()).unwrap();
    assert!(r.complete);
    let mut got: Vec<(String, u64)> = r
        .hits
        .iter()
        .map(|h| (h.ref_name.clone(), h.line_number))
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            ("refs/heads/Main".to_string(), 2),
            ("refs/heads/main".to_string(), 1)
        ]
    );
    // The mirror itself is untouched.
    let out = git_cmd(&git_dir)
        .args(["rev-parse", "--show-ref-format"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "reftable");
}
