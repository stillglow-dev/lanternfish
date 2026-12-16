//! D42 content rules, differentially (docs/design/content-rules.md §3, §4):
//! at several content caps the engine and both oracles, given the same
//! rules, agree with a hand-computed expectation; every file whose content
//! is not indexed is disclosed with its reason; and an index or a reverse
//! index built under other rules is refused, never reused.

use std::path::Path;
use std::process::Stdio;

use lanternfish_core::git::{GitRepo, git_cmd, hardened_git};
use lanternfish_core::{
    Engine, Filters, HitSet, Manifest, Query, QueryClass, RepoEntry, SearchOpts, SkipReason,
    SkipRules, walk_manifest,
};
use lanternfish_index::SpikeEngine;
use lanternfish_oracle::{GrepOracle, RgOracle};

const MIB: usize = 1 << 20;

/// A text file of exactly `size` bytes whose first line is `marker` and
/// whose every line also holds `COMMON_MARKER`.
fn text(marker: &str, size: usize) -> Vec<u8> {
    let mut v = format!("{marker} COMMON_MARKER\n").into_bytes();
    let line = b"filler COMMON_MARKER filler filler filler filler filler filler\n";
    while v.len() + line.len() <= size {
        v.extend_from_slice(line);
    }
    v.resize(size, b'x');
    v
}

/// The files: (path, content). Sizes straddle every cap under test: for
/// each of 1, 1.5, 2 and 4 MiB a file one byte under, exactly at and one
/// byte over it (review LOW: cap-1 and the 1.5 and 4 MiB caps).
fn files() -> Vec<(String, Vec<u8>)> {
    let mut out = vec![
        ("under_1mib.txt".to_owned(), text("UNDER_1MIB", MIB - 1)),
        ("at_1mib.txt".to_owned(), text("AT_1MIB", MIB)),
        ("over_1mib.txt".to_owned(), text("OVER_1MIB", MIB + 1)),
        (
            "under_1_5mib.txt".to_owned(),
            text("UNDER_1_5MIB", MIB + MIB / 2 - 1),
        ),
        (
            "mid_1_5mib.txt".to_owned(),
            text("MID_1_5MIB", MIB + MIB / 2),
        ),
        (
            "over_1_5mib.txt".to_owned(),
            text("OVER_1_5MIB", MIB + MIB / 2 + 1),
        ),
        ("under_2mib.txt".to_owned(), text("UNDER_2MIB", 2 * MIB - 1)),
        ("at_2mib.txt".to_owned(), text("AT_2MIB", 2 * MIB)),
        ("over_2mib.txt".to_owned(), text("OVER_2MIB", 2 * MIB + 1)),
        ("big_3mib.txt".to_owned(), text("BIG_3MIB", 3 * MIB)),
        ("under_4mib.txt".to_owned(), text("UNDER_4MIB", 4 * MIB - 1)),
        ("at_4mib.txt".to_owned(), text("AT_4MIB", 4 * MIB)),
        ("over_4mib.txt".to_owned(), text("OVER_4MIB", 4 * MIB + 1)),
        ("small.txt".to_owned(), text("SMALL", 100)),
    ];
    // Binary at every cap: a NUL in the first 8 KiB.
    let mut bin = text("BINARY_1_2MIB", MIB + MIB / 5);
    bin[50] = 0;
    out.push(("binary.bin".to_owned(), bin));
    out
}

/// One bare repo with one commit on `refs/heads/main` holding `files`.
fn repo(dir: &Path, files: &[(String, Vec<u8>)]) -> Manifest {
    manifest(vec![repo_entry(dir, "rules/one", files)])
}

fn manifest(repos: Vec<RepoEntry>) -> Manifest {
    let m = Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "rules".into(),
        repos,
    };
    m.validate().unwrap();
    m
}

/// A bare repo `id` under `dir` with one commit holding `files`.
fn repo_entry(dir: &Path, id: &str, files: &[(String, Vec<u8>)]) -> RepoEntry {
    let git_dir = dir.join(format!("{}.git", id.replace('/', "_")));
    let ok = hardened_git()
        .args(["init", "--bare", "-q", "-b", "main"])
        .arg(&git_dir)
        .status()
        .unwrap();
    assert!(ok.success());
    let scratch = dir.join(format!("scratch-{}", id.replace('/', "_")));
    std::fs::create_dir_all(&scratch).unwrap();
    // Nested paths: build the tree through a scratch index.
    let index = scratch.join("index");
    let mut sorted: Vec<_> = files.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    for (i, (path, content)) in sorted.iter().enumerate() {
        let f = scratch.join(format!("f{i}"));
        std::fs::write(&f, content).unwrap();
        let out = git_cmd(&git_dir)
            .args(["hash-object", "-w", "--no-filters"])
            .arg(&f)
            .output()
            .unwrap();
        assert!(out.status.success());
        let oid = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        let ok = git_cmd(&git_dir)
            .env("GIT_INDEX_FILE", &index)
            .args(["update-index", "--add", "--cacheinfo"])
            .arg(format!("100644,{oid},{path}"))
            .status()
            .unwrap();
        assert!(ok.success(), "{path}");
    }
    let out = git_cmd(&git_dir)
        .env("GIT_INDEX_FILE", &index)
        .arg("write-tree")
        .stdout(Stdio::piped())
        .output()
        .unwrap();
    assert!(out.status.success());
    let tree_oid = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    let out = git_cmd(&git_dir)
        .args(["commit-tree", &tree_oid, "-m", "rules"])
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .output()
        .unwrap();
    assert!(out.status.success());
    let commit = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    let ok = git_cmd(&git_dir)
        .args(["update-ref", "refs/heads/main", &commit])
        .status()
        .unwrap();
    assert!(ok.success());
    let refs = GitRepo::open(&git_dir).unwrap().list_refs().unwrap();
    RepoEntry {
        repo_id: id.into(),
        host: "rules.invalid".into(),
        clone_url: format!("https://rules.invalid/{id}.git"),
        mirror_path: git_dir,
        hash_algo: Default::default(),
        default_branch: "refs/heads/main".into(),
        refs,
    }
}

fn query(id: &str, pattern: &str) -> Query {
    let q = Query {
        id: id.into(),
        class: QueryClass::C1,
        pattern: pattern.into(),
        is_regex: false,
        case_sensitive: true,
        filters: Filters::default(),
        k: None,
    };
    q.validate().unwrap();
    q
}

fn run(e: &dyn Engine, q: &Query) -> HitSet {
    let r = e
        .search(q, &SearchOpts::exhaustive())
        .unwrap_or_else(|err| panic!("{} {}: {err:#}", e.name(), q.id));
    assert!(r.complete, "{} {}", e.name(), q.id);
    r.hits.into_iter().collect()
}

/// Paths whose content `cap` indexes, by hand: text files of at most
/// `cap` bytes (the binary file never).
fn expected_paths(cap: usize) -> Vec<String> {
    let mut v: Vec<String> = files()
        .into_iter()
        .filter(|(p, c)| !p.ends_with(".bin") && c.len() <= cap)
        .map(|(p, _)| p)
        .collect();
    v.sort();
    v
}

fn paths_of(h: &HitSet) -> Vec<String> {
    let mut v: Vec<String> = h.iter().map(|h| h.path.clone()).collect();
    v.sort();
    v.dedup();
    v
}

/// The caps exercised: those within the content ceiling
/// (`HARD_MAX_CONTENT_BYTES`; 4 MiB joins when the ceiling is lifted).
fn caps() -> Vec<usize> {
    [MIB, MIB + MIB / 2, 2 * MIB, 4 * MIB]
        .into_iter()
        .filter(|&c| c as u64 <= lanternfish_core::HARD_MAX_CONTENT_BYTES)
        .collect()
}

/// The engine, rg and grep, each given the same rules, return the same
/// hits at every cap, and those hits are exactly the hand-computed ones.
/// Under LEGACY_D2 only `at_1mib` and `small` are searchable; at 2 MiB
/// `at_2mib` is and `over_2mib` is not.
#[test]
fn engine_and_oracles_agree_at_every_cap() {
    let dir = tempfile::tempdir().unwrap();
    let m = repo(dir.path(), &files());
    let markers = [
        "COMMON_MARKER",
        "UNDER_1MIB",
        "AT_1MIB",
        "OVER_1MIB",
        "UNDER_1_5MIB",
        "MID_1_5MIB",
        "OVER_1_5MIB",
        "UNDER_2MIB",
        "AT_2MIB",
        "OVER_2MIB",
        "BIG_3MIB",
        "UNDER_4MIB",
        "AT_4MIB",
        "OVER_4MIB",
        "SMALL",
        "BINARY_1_2MIB",
    ];
    for cap in caps() {
        let rules = SkipRules::with_max_content_bytes(cap as u64).unwrap();
        let root = dir.path().join(format!("cap-{cap}"));
        let mut engine = SpikeEngine::legacy_d2().with_rules(rules.clone());
        let mut rg = RgOracle::legacy_d2().with_rules(rules.clone());
        let mut grep = GrepOracle::legacy_d2().with_rules(rules.clone());
        for (e, name) in [
            (&mut engine as &mut dyn Engine, "lanternfish"),
            (&mut rg, "rg"),
            (&mut grep, "grep"),
        ] {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            e.index(&m, &d).unwrap();
        }
        let want = expected_paths(cap);
        let common = run(&engine, &query("common", "COMMON_MARKER"));
        assert_eq!(paths_of(&common), want, "cap {cap}");
        for marker in markers {
            let q = query(marker, marker);
            let got = run(&engine, &q);
            assert_eq!(got, run(&rg, &q), "cap {cap} {marker}: engine vs rg");
            assert_eq!(got, run(&grep, &q), "cap {cap} {marker}: engine vs grep");
        }
    }
    assert_eq!(
        expected_paths(SkipRules::LEGACY_D2.max_file_size as usize),
        ["at_1mib.txt", "small.txt", "under_1mib.txt"]
    );
    assert_eq!(
        expected_paths(MIB + MIB / 2),
        [
            "at_1mib.txt",
            "mid_1_5mib.txt",
            "over_1mib.txt",
            "small.txt",
            "under_1_5mib.txt",
            "under_1mib.txt"
        ]
    );
    assert_eq!(
        expected_paths(2 * MIB),
        [
            "at_1mib.txt",
            "at_2mib.txt",
            "mid_1_5mib.txt",
            "over_1_5mib.txt",
            "over_1mib.txt",
            "small.txt",
            "under_1_5mib.txt",
            "under_1mib.txt",
            "under_2mib.txt"
        ]
    );
    assert_eq!(
        expected_paths(4 * MIB),
        [
            "at_1mib.txt",
            "at_2mib.txt",
            "at_4mib.txt",
            "big_3mib.txt",
            "mid_1_5mib.txt",
            "over_1_5mib.txt",
            "over_1mib.txt",
            "over_2mib.txt",
            "small.txt",
            "under_1_5mib.txt",
            "under_1mib.txt",
            "under_2mib.txt",
            "under_4mib.txt"
        ]
    );
}

/// Every file whose content is not indexed is visited with a reason: too
/// large exactly when over the cap, binary for the NUL file, at every cap.
#[test]
fn every_skip_is_disclosed_with_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let fs = files();
    let m = repo(dir.path(), &fs);
    for cap in caps() {
        let rules = SkipRules::with_max_content_bytes(cap as u64).unwrap();
        let mut seen = Vec::new();
        walk_manifest(&m, &rules, |item| {
            seen.push((item.occ.path.clone(), item.verdict.reason()));
            Ok(())
        })
        .unwrap();
        seen.sort();
        assert_eq!(seen.len(), fs.len(), "cap {cap}: every file is visited");
        for (path, reason) in seen {
            let size = fs.iter().find(|(p, _)| *p == path).unwrap().1.len();
            let want = if path.ends_with(".bin") && size <= cap {
                Some(SkipReason::Binary)
            } else if size > cap {
                Some(SkipReason::TooLarge)
            } else {
                None
            };
            assert_eq!(reason, want, "cap {cap} {path}");
        }
    }
}

/// An index built under one cap never opens as another: a fresh engine
/// (LEGACY_D2) refuses a 2 MiB index, an engine given the 2 MiB rules
/// opens it, and the rg oracle refuses a reverse index built under other
/// rules.
#[test]
fn an_index_built_under_other_rules_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let m = repo(dir.path(), &files());
    let two = SkipRules::with_max_content_bytes(2 * MIB as u64).unwrap();

    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2()
        .with_rules(two.clone())
        .index(&m, &idx)
        .unwrap();
    let err = SpikeEngine::legacy_d2().open(&m, &idx).unwrap_err();
    assert!(format!("{err:#}").contains("skip rules"), "{err:#}");
    let mut same = SpikeEngine::legacy_d2().with_rules(two.clone());
    same.open(&m, &idx).unwrap();
    let q = query("at2", "AT_2MIB");
    assert_eq!(run(&same, &q).len(), 1);

    let rev = dir.path().join("rev");
    std::fs::create_dir_all(&rev).unwrap();
    RgOracle::legacy_d2()
        .with_rules(two.clone())
        .index(&m, &rev)
        .unwrap();
    let err = RgOracle::legacy_d2().open(&m, &rev).unwrap_err();
    assert!(format!("{err:#}").contains("other skip rules"), "{err:#}");
    RgOracle::legacy_d2()
        .with_rules(two)
        .open(&m, &rev)
        .unwrap();
}

/// An incremental update never lays an overlay under one set of rules on
/// a base built under another: it fails with `RulesChanged`, and a
/// compaction (a full rebuild) under the new rules succeeds.
#[test]
fn an_update_never_mixes_rules() {
    let dir = tempfile::tempdir().unwrap();
    let m = repo(dir.path(), &files());
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let two = SkipRules::with_max_content_bytes(2 * MIB as u64).unwrap();
    let err = lanternfish_index::update::update(&idx, &m, &two, None).unwrap_err();
    assert!(
        err.chain()
            .any(|c| c.is::<lanternfish_index::update::RulesChanged>()),
        "{err:#}"
    );
    lanternfish_index::update::update(&idx, &m, &SkipRules::LEGACY_D2, None)
        .unwrap()
        .unwrap();
    lanternfish_index::update::compact(&idx, &m, &two, None).unwrap();
    let mut e = SpikeEngine::legacy_d2().with_rules(two);
    e.open(&m, &idx).unwrap();
    assert_eq!(run(&e, &query("at2", "AT_2MIB")).len(), 1);
    assert_eq!(run(&e, &query("over2", "OVER_2MIB")).len(), 0);
}

/// What a pre-D42 binary (`main` before this lane) computes as its wanted
/// provenance: `BUILDER_VERSION|fold=1|skip_rules=<LEGACY_D2 fingerprint>`.
/// Its `check_meta` refuses any index whose `meta.build` differs from this
/// string; that comparison, not the `content_rules` field (which an old
/// `Meta` ignores), is what makes an old binary fail closed.
const PRE_D42_PROVENANCE: &str = "lanternfish-index-2|fold=1|skip_rules=\
     d6e29726d1780111bdbfe267eb345762280c0757a10eb643e171fdb2b0c01d00";

/// The fields of the pre-D42 `Meta`, in order: a LEGACY_D2 build must
/// serialise exactly these and nothing else.
const PRE_D42_META_FIELDS: [&str; 7] = [
    "manifest_fingerprint",
    "build",
    "tier",
    "repos",
    "refs",
    "paths",
    "blobs",
];

/// The old-binary question, both ways, on real builds (design §14):
/// built under LEGACY_D2 the index's meta has the pre-D42 fields only (no
/// `content_rules`) and the pre-D42 provenance, so an old binary opening
/// it passes the same check as before (key set and provenance are
/// compared, not bytes); built under any other rules its
/// provenance differs, so an old binary's `meta.build != want` check
/// refuses it. (No old binary is run: its check is the string comparison
/// quoted above.)
#[test]
fn an_old_binary_sees_legacy_builds_unchanged_and_refuses_others() {
    let dir = tempfile::tempdir().unwrap();
    let m = repo(dir.path(), &files());
    let two = SkipRules::with_max_content_bytes(2 * MIB as u64).unwrap();
    let one_and_half = SkipRules::with_max_content_bytes((MIB + MIB / 2) as u64).unwrap();
    for (name, rules) in [
        ("legacy", SkipRules::LEGACY_D2),
        ("two", two),
        ("one_and_half", one_and_half),
    ] {
        let idx = dir.path().join(name);
        std::fs::create_dir_all(&idx).unwrap();
        let mut e = SpikeEngine::legacy_d2().with_rules(rules.clone());
        e.index(&m, &idx).unwrap();
        e.open(&m, &idx).unwrap();
        let meta = e.snapshot().unwrap().base().meta();
        let json = serde_json::to_value(meta).unwrap();
        let keys: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let old_binary_opens = meta.build == PRE_D42_PROVENANCE;
        if rules == SkipRules::LEGACY_D2 {
            assert!(meta.content_rules.is_none(), "{name}: field written");
            let mut want = PRE_D42_META_FIELDS.to_vec();
            let mut got = keys.clone();
            want.sort_unstable();
            got.sort_unstable();
            assert_eq!(got, want, "{name}: meta shape differs from pre-D42");
            assert!(old_binary_opens, "{name}: {}", meta.build);
        } else {
            assert_eq!(meta.content_rules, Some(rules.spec()), "{name}");
            assert!(keys.contains(&"content_rules"), "{name}");
            assert!(!old_binary_opens, "{name}: an old binary would open it");
        }
    }
}

// ---------------------------------------------------------------- globs (Stage 2)

/// Files for the glob tests: one small blob at two paths (`src/dup.txt`,
/// `vendor/dup.txt`), one 1.5 MiB blob at two paths (`src/mid.txt`,
/// `big/mid.txt`), a 3 MiB file (over the 2 MiB default, under the
/// ceiling: only an always glob indexes it), a file one byte over the
/// ceiling, a binary under an always glob, and files under both an always
/// and a never glob.
fn glob_files() -> Vec<(String, Vec<u8>)> {
    assert_eq!(
        lanternfish_core::HARD_MAX_CONTENT_BYTES,
        16 << 20,
        "the content ceiling is 16 MiB (D46)"
    );
    let ceiling = lanternfish_core::HARD_MAX_CONTENT_BYTES as usize;
    let dup = text("DUP_MARKER", 200);
    let mid = text("MIDBLOB_MARKER", MIB + MIB / 2);
    let mut bin = text("BIGBIN_MARKER", 300);
    bin[40] = 0;
    vec![
        ("src/dup.txt".into(), dup.clone()),
        ("vendor/dup.txt".into(), dup),
        ("src/mid.txt".into(), mid.clone()),
        ("big/mid.txt".into(), mid),
        ("big/three.txt".into(), text("BIGTHREE_MARKER", 3 * MIB)),
        ("big/over.txt".into(), text("BIGOVER_MARKER", ceiling + 1)),
        ("big/bin.bin".into(), bin),
        ("vendor/lib.js".into(), text("VENDORLIB_MARKER", 150)),
        ("both/x.txt".into(), text("BOTH_MARKER", 120)),
        ("src/a.txt".into(), text("SRCA_MARKER", 100)),
        // Identical subtrees (one git tree) at an allowed and an excluded
        // dir: the catalog must key their nodes by placement.
        ("src/lib/util.js".into(), text("UTIL_MARKER", 90)),
        ("vendor/lib/util.js".into(), text("UTIL_MARKER", 90)),
    ]
}

const GLOB_MARKERS: [&str; 10] = [
    "UTIL_MARKER",
    "DUP_MARKER",
    "MIDBLOB_MARKER",
    "BIGOVER_MARKER",
    "BIGTHREE_MARKER",
    "BIGBIN_MARKER",
    "VENDORLIB_MARKER",
    "BOTH_MARKER",
    "SRCA_MARKER",
    "COMMON_MARKER",
];

/// A glob rule set under test: its lists, the paths whose content it
/// indexes (by hand) and its `never` lists as a hand predicate.
struct GlobCase {
    name: &'static str,
    always: &'static [&'static str],
    never: &'static [&'static str],
    indexed: &'static [&'static str],
    excluded: fn(&str) -> bool,
}

impl GlobCase {
    fn rules(&self) -> SkipRules {
        SkipRules::LEGACY_D2
            .with_globs(
                self.always.iter().map(|s| s.to_string()).collect(),
                self.never.iter().map(|s| s.to_string()).collect(),
            )
            .unwrap()
    }
}

/// Cap 1 MiB everywhere; `big/over.txt` is one byte over the always-ceiling.
fn glob_cases() -> Vec<GlobCase> {
    vec![
        GlobCase {
            name: "none",
            always: &[],
            never: &[],
            indexed: &[
                "both/x.txt",
                "src/a.txt",
                "src/dup.txt",
                "src/lib/util.js",
                "vendor/dup.txt",
                "vendor/lib.js",
                "vendor/lib/util.js",
            ],
            excluded: |_| false,
        },
        GlobCase {
            name: "never-vendor",
            always: &[],
            never: &["vendor/**"],
            indexed: &["both/x.txt", "src/a.txt", "src/dup.txt", "src/lib/util.js"],
            excluded: |p| p.starts_with("vendor/"),
        },
        GlobCase {
            name: "always-big",
            always: &["big/**"],
            never: &[],
            indexed: &[
                "big/mid.txt",
                "big/three.txt",
                "both/x.txt",
                "src/a.txt",
                "src/dup.txt",
                "src/lib/util.js",
                "vendor/dup.txt",
                "vendor/lib.js",
                "vendor/lib/util.js",
            ],
            excluded: |_| false,
        },
        GlobCase {
            name: "never-beats-always",
            always: &["big/**", "both/**"],
            never: &["vendor/**", "both/**"],
            indexed: &[
                "big/mid.txt",
                "big/three.txt",
                "src/a.txt",
                "src/dup.txt",
                "src/lib/util.js",
            ],
            excluded: |p| p.starts_with("vendor/") || p.starts_with("both/"),
        },
        GlobCase {
            name: "never-txt",
            always: &[],
            never: &["**/*.txt"],
            indexed: &["src/lib/util.js", "vendor/lib.js", "vendor/lib/util.js"],
            excluded: |p| p.ends_with(".txt"),
        },
        GlobCase {
            name: "always-everything",
            always: &["**"],
            never: &[],
            indexed: &[
                "big/mid.txt",
                "big/three.txt",
                "both/x.txt",
                "src/a.txt",
                "src/dup.txt",
                "src/lib/util.js",
                "src/mid.txt",
                "vendor/dup.txt",
                "vendor/lib.js",
                "vendor/lib/util.js",
            ],
            excluded: |_| false,
        },
    ]
}

/// D42.3 differentially: for every glob set the engine, rg and grep,
/// given the same rules, return the same hits for every marker, and the
/// files with content hits are exactly the hand-computed ones. A blob at
/// two paths answers only at the occurrence its own rules index.
#[test]
fn engine_and_oracles_agree_under_every_glob_set() {
    let dir = tempfile::tempdir().unwrap();
    let m = repo(dir.path(), &glob_files());
    for case in glob_cases() {
        let rules = case.rules();
        let root = dir.path().join(case.name);
        let mut engine = SpikeEngine::legacy_d2().with_rules(rules.clone());
        let mut rg = RgOracle::legacy_d2().with_rules(rules.clone());
        let mut grep = GrepOracle::legacy_d2().with_rules(rules.clone());
        for (e, name) in [
            (&mut engine as &mut dyn Engine, "lanternfish"),
            (&mut rg, "rg"),
            (&mut grep, "grep"),
        ] {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            e.index(&m, &d).unwrap();
        }
        let common = run(&engine, &query("common", "COMMON_MARKER"));
        assert_eq!(paths_of(&common), case.indexed, "{}", case.name);
        for marker in GLOB_MARKERS {
            let q = query(marker, marker);
            let got = run(&engine, &q);
            assert_eq!(got, run(&rg, &q), "{} {marker}: engine vs rg", case.name);
            assert_eq!(
                got,
                run(&grep, &q),
                "{} {marker}: engine vs grep",
                case.name
            );
        }
    }
}

/// Every file whose content a glob set does not index is visited with
/// its reason: `excluded` where a never glob matches (whatever its size
/// or content), else binary, else too large.
#[test]
fn every_glob_skip_is_disclosed_with_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let fs = glob_files();
    let m = repo(dir.path(), &fs);
    for case in glob_cases() {
        let mut seen = Vec::new();
        walk_manifest(&m, &case.rules(), |item| {
            seen.push((item.occ.path.clone(), item.verdict.reason()));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen.len(), fs.len(), "{}: every file is visited", case.name);
        for (path, reason) in seen {
            let want = if case.indexed.contains(&path.as_str()) {
                None
            } else if (case.excluded)(&path) {
                Some(SkipReason::Excluded)
            } else if path.ends_with(".bin") {
                Some(SkipReason::Binary)
            } else {
                Some(SkipReason::TooLarge)
            };
            assert_eq!(reason, want, "{} {path}", case.name);
        }
    }
}

/// An index or reverse index built under one glob set never opens under
/// another (the same cap with other globs, or the same globs reordered).
#[test]
fn an_index_built_under_other_globs_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let m = repo(dir.path(), &glob_files());
    let cases = glob_cases();
    let built = cases[3].rules();
    let reordered = SkipRules::LEGACY_D2
        .with_globs(
            vec!["both/**".into(), "big/**".into()],
            vec!["vendor/**".into(), "both/**".into()],
        )
        .unwrap();
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2()
        .with_rules(built.clone())
        .index(&m, &idx)
        .unwrap();
    let rev = dir.path().join("rev");
    std::fs::create_dir_all(&rev).unwrap();
    RgOracle::legacy_d2()
        .with_rules(built.clone())
        .index(&m, &rev)
        .unwrap();
    for other in [SkipRules::LEGACY_D2, cases[1].rules(), reordered] {
        let err = SpikeEngine::legacy_d2()
            .with_rules(other.clone())
            .open(&m, &idx)
            .unwrap_err();
        assert!(format!("{err:#}").contains("skip rules"), "{err:#}");
        let err = RgOracle::legacy_d2()
            .with_rules(other)
            .open(&m, &rev)
            .unwrap_err();
        assert!(format!("{err:#}").contains("other skip rules"), "{err:#}");
    }
    SpikeEngine::legacy_d2()
        .with_rules(built.clone())
        .open(&m, &idx)
        .unwrap();
    RgOracle::legacy_d2()
        .with_rules(built)
        .open(&m, &rev)
        .unwrap();
}

/// Indexed occurrences `(repo, ref, path, blob)` by the walk.
fn walk_indexed(m: &Manifest, rules: &SkipRules) -> Vec<(String, String, String, String)> {
    let mut v = Vec::new();
    walk_manifest(m, rules, |it| {
        if it.verdict.is_indexed() {
            v.push((
                it.occ.repo_id.clone(),
                it.occ.ref_name.clone(),
                it.occ.path.clone(),
                it.occ.blob.to_string(),
            ));
        }
        Ok(())
    })
    .unwrap();
    v.sort();
    v
}

/// An incremental update under globs equals a fresh build and the walk,
/// occurrence by occurrence, when one blob is indexed at one path and
/// path-only at another: first seen at its indexed path (`big/`), first
/// seen at its path-only one (`a_first/`), and already a base doc (from
/// `rules/one`'s `big/mid.txt`) reached at a path-only path. A per-blob
/// verdict would index `src/mid.txt` (a false positive) or miss
/// `big/again.txt` (a false negative).
#[test]
fn an_update_under_globs_is_per_occurrence() {
    let dir = tempfile::tempdir().unwrap();
    let cases = glob_cases();
    let rules = cases[2].rules(); // always big/**
    let mid = text("MIDBLOB_MARKER", MIB + MIB / 2);
    let mid2 = text("MID_TWO_MARKER", MIB + MIB / 4);
    let one = repo_entry(
        dir.path(),
        "rules/one",
        &[
            ("big/mid.txt".into(), mid.clone()),
            ("src/a.txt".into(), text("SRCA_MARKER", 100)),
        ],
    );
    let two = repo_entry(
        dir.path(),
        "rules/two",
        &[
            ("a_first/mid2.txt".into(), mid2.clone()),
            ("big/again.txt".into(), mid2.clone()),
            ("big/mid2.txt".into(), mid2),
            ("src/mid.txt".into(), mid.clone()),
            ("zz/mid.txt".into(), mid),
        ],
    );
    let m1 = manifest(vec![one.clone()]);
    let m2 = manifest(vec![one, two]);
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2()
        .with_rules(rules.clone())
        .index(&m1, &idx)
        .unwrap();
    lanternfish_index::update::update(&idx, &m2, &rules, None)
        .unwrap()
        .expect("an update, not a rebuild");
    let updated = lanternfish_index::Snapshot::open(&idx, None)
        .unwrap()
        .occurrences()
        .unwrap();
    let fresh_dir = dir.path().join("fresh");
    std::fs::create_dir_all(&fresh_dir).unwrap();
    let mut fresh = SpikeEngine::legacy_d2().with_rules(rules.clone());
    fresh.index(&m2, &fresh_dir).unwrap();
    let want = walk_indexed(&m2, &rules);
    let paths: Vec<(&str, &str)> = want
        .iter()
        .map(|(r, _, p, _)| (r.as_str(), p.as_str()))
        .collect();
    assert_eq!(
        paths,
        [
            ("rules/one", "big/mid.txt"),
            ("rules/one", "src/a.txt"),
            ("rules/two", "big/again.txt"),
            ("rules/two", "big/mid2.txt"),
        ]
    );
    assert_eq!(updated, want, "update vs walk");
    assert_eq!(
        fresh.snapshot().unwrap().occurrences().unwrap(),
        want,
        "fresh build vs walk"
    );
    // And the update answers queries exactly as a fresh build does.
    let mut e = SpikeEngine::legacy_d2().with_rules(rules);
    e.open(&m2, &idx).unwrap();
    for marker in ["MIDBLOB_MARKER", "MID_TWO_MARKER", "COMMON_MARKER"] {
        let q = query(marker, marker);
        assert_eq!(run(&e, &q), run(&fresh, &q), "{marker}");
    }
}

/// A blob over every cap the rules allow: the update's bounded read
/// drains it and returns only its size (the reader stays in step: the
/// next blob reads correctly), and after the update it is path-only even
/// under an always glob.
#[test]
fn a_blob_over_the_largest_cap_is_drained_and_path_only() {
    let dir = tempfile::tempdir().unwrap();
    let rules = SkipRules::LEGACY_D2
        .with_globs(vec!["**".into()], vec![])
        .unwrap();
    let one = repo_entry(
        dir.path(),
        "rules/one",
        &[("src/a.txt".into(), text("SRCA_MARKER", 100))],
    );
    let two = repo_entry(
        dir.path(),
        "rules/two",
        &[
            ("huge.txt".into(), text("HUGE_MARKER", 20 * MIB)),
            ("ok.txt".into(), text("OK_MARKER", 10)),
        ],
    );
    // The bounded read itself.
    let git = GitRepo::open(&two.mirror_path).unwrap();
    let mut reader = git.blob_reader().unwrap();
    let blob_at = |path: &str| {
        let r = &two.refs[0];
        git.ls_tree(&r.root_tree)
            .unwrap()
            .into_iter()
            .find(|e| e.path == path.as_bytes())
            .unwrap()
            .oid
    };
    let (huge, ok) = (blob_at("huge.txt"), blob_at("ok.txt"));
    assert_eq!(
        reader
            .read_bounded(&huge, rules.max_effective_cap())
            .unwrap(),
        Some(lanternfish_core::Bounded::TooLarge(20 * MIB as u64))
    );
    assert_eq!(
        reader.read_bounded(&ok, rules.max_effective_cap()).unwrap(),
        Some(lanternfish_core::Bounded::Content(text("OK_MARKER", 10)))
    );
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2()
        .with_rules(rules.clone())
        .index(&manifest(vec![one.clone()]), &idx)
        .unwrap();
    let m2 = manifest(vec![one, two]);
    lanternfish_index::update::update(&idx, &m2, &rules, None)
        .unwrap()
        .expect("an update");
    let occ = lanternfish_index::Snapshot::open(&idx, None)
        .unwrap()
        .occurrences()
        .unwrap();
    assert_eq!(occ, walk_indexed(&m2, &rules));
    assert!(occ.iter().all(|(_, _, p, _)| p != "huge.txt"));
}
