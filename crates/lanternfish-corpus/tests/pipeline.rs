//! End-to-end corpus pipeline over the deterministic fixtures: mirror
//! (through the hardened fetch path, with `file://` allowed only here),
//! manifest, and dedup report.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use lanternfish_core::git::GitRepo;
use lanternfish_core::{Manifest, fixtures};
use lanternfish_corpus::dedup::{self, RepoMeta};
use lanternfish_corpus::manifest::build_manifest;
use lanternfish_corpus::mirror::{MirrorOptions, MirrorState, read_marker};
use lanternfish_corpus::mirror_tier;
use lanternfish_corpus::tier::{RepoSpec, TierFile};

fn spec(name: &str, src: &Path, cluster: Option<&str>) -> RepoSpec {
    RepoSpec {
        repo_id: format!("fixtures/{name}"),
        host: "fixtures".into(),
        url: format!("file://{}", src.display()),
        lang: "go".into(),
        license: "Apache-2.0".into(),
        strata: vec![
            if cluster.is_some() {
                "fork-cluster"
            } else {
                "library"
            }
            .into(),
        ],
        cluster: cluster.map(str::to_string),
        default_branch: None,
        max_pack_bytes: None,
        max_blobs: None,
        note: None,
    }
}

fn fixture_tier(fx: &Manifest) -> TierFile {
    let mut repos: Vec<RepoSpec> = fx
        .repos
        .iter()
        .map(|r| {
            let name = r.repo_id.trim_start_matches("fixtures/");
            let cluster = name.starts_with("alpha").then_some("alpha");
            spec(name, &r.mirror_path, cluster)
        })
        .collect();
    repos.sort_by(|a, b| a.repo_id.cmp(&b.repo_id));
    TierFile {
        name: "fixtures".into(),
        max_refs: 8,
        all_refs: false,
        target_bytes: None,
        max_pack_bytes: 1 << 30,
        max_blobs: 1_000_000,
        repos,
    }
}

fn test_opts(root: &Path) -> MirrorOptions {
    MirrorOptions {
        extra_config: vec!["protocol.file.allow=always".into()],
        poll_interval: Duration::from_millis(20),
        ..MirrorOptions::new(root.join("mirrors"), root.join("logs"))
    }
}

#[test]
fn mirror_manifest_and_dedup_over_fixtures() {
    let tmp = tempfile::tempdir().unwrap();
    let fx = fixtures::build(&tmp.path().join("fx")).unwrap();
    let tier = fixture_tier(&fx);
    let opts = test_opts(tmp.path());

    let recs = mirror_tier(&tier, &[], &opts, 4, |_| {}).unwrap();
    assert_eq!(recs.len(), 4);
    for r in &recs {
        assert_eq!(r.state, MirrorState::Mirrored, "{r:?}");
    }
    // HEAD follows the remote default branch, including vendorer's trunk.
    let vendorer = recs
        .iter()
        .find(|r| r.repo_id == "fixtures/vendorer")
        .unwrap();
    assert_eq!(vendorer.head.as_deref(), Some("refs/heads/trunk"));

    // Every head and tag arrived, peeled identically to the source.
    for src in &fx.repos {
        let spec = tier.repo(&src.repo_id).unwrap();
        let mirror = GitRepo::open(opts.final_path(spec).unwrap()).unwrap();
        assert_eq!(
            mirror.list_refs().unwrap(),
            GitRepo::open(&src.mirror_path)
                .unwrap()
                .list_refs()
                .unwrap(),
            "{}",
            src.repo_id
        );
        assert_eq!(mirror.head_ref().unwrap(), Some(src.default_branch.clone()));
        // Nothing outside heads and tags exists.
        let out = mirror
            .command()
            .args(["for-each-ref", "--format=%(refname)"])
            .output()
            .unwrap();
        for name in String::from_utf8(out.stdout).unwrap().lines() {
            assert!(
                name.starts_with("refs/heads/") || name.starts_with("refs/tags/"),
                "{name}"
            );
        }
        // No remote is configured.
        let out = mirror.command().args(["remote"]).output().unwrap();
        assert!(out.stdout.is_empty());
    }

    // Staging is cleaned up once every repo is in place.
    let staging = opts.root.join(".staging");
    assert!(!staging.exists() || std::fs::read_dir(&staging).unwrap().next().is_none());

    // Resumable: a second run does nothing.
    let again = mirror_tier(&tier, &[], &opts, 4, |_| {}).unwrap();
    assert!(
        again
            .iter()
            .all(|r| r.state == MirrorState::AlreadyMirrored)
    );

    // Manifest: default + release branches + version tags; feature-x dropped.
    let manifest_dir = tmp.path().join("manifests");
    std::fs::create_dir_all(&manifest_dir).unwrap();
    let built = build_manifest(&tier, &opts, &manifest_dir, 8).unwrap();
    assert!(built.excluded.is_empty());
    let alpha = built.manifest.repo("fixtures/alpha").unwrap();
    let names: Vec<_> = alpha.refs.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "refs/heads/main",
            "refs/heads/release-1.0",
            "refs/tags/v0.9",
            "refs/tags/v1.0"
        ]
    );
    let src_alpha = fx.repo("fixtures/alpha").unwrap();
    for r in &alpha.refs {
        assert!(src_alpha.refs.contains(r), "{r:?} differs from the source");
    }
    assert_eq!(
        built
            .manifest
            .repo("fixtures/vendorer")
            .unwrap()
            .default_branch,
        "refs/heads/trunk"
    );
    assert!(alpha.mirror_path.is_relative());

    // Deterministic, and round-trips through save/load.
    let again = build_manifest(&tier, &opts, &manifest_dir, 8).unwrap();
    assert_eq!(
        built.manifest.to_json_string().unwrap(),
        again.manifest.to_json_string().unwrap()
    );
    let path = manifest_dir.join("fixtures.json");
    built.manifest.save(&path).unwrap();
    let loaded = Manifest::load(&path).unwrap();
    for r in &loaded.repos {
        GitRepo::open(&r.mirror_path).unwrap();
    }
    // max_refs caps the selection.
    let one = build_manifest(&tier, &opts, &manifest_dir, 1).unwrap();
    assert!(one.manifest.repos.iter().all(|r| r.refs.len() == 1));

    // The dedup report runs on the manifest we just built.
    let report = dedup::compute(&loaded, &BTreeMap::new(), false).unwrap();
    assert_eq!(report.totals.repos, 4);
    assert!(report.mirror_bytes_total > 0);
    assert!(report.repos.iter().all(|r| r.refs_available.is_some()));
}

#[test]
fn dedup_report_matches_fixture_totals() {
    let tmp = tempfile::tempdir().unwrap();
    let fx = fixtures::build(&tmp.path().join("fx")).unwrap();
    let meta: BTreeMap<String, RepoMeta> = fx
        .repos
        .iter()
        .map(|r| {
            let cluster = r
                .repo_id
                .starts_with("fixtures/alpha")
                .then(|| "alpha".to_string());
            (
                r.repo_id.clone(),
                RepoMeta {
                    lang: "go".into(),
                    cluster,
                },
            )
        })
        .collect();
    let report = dedup::compute(&fx, &meta, true).unwrap();
    let t = &report.totals;
    assert_eq!(t.repos, 4);
    assert_eq!(t.refs, 10);
    assert_eq!(t.occurrences, 62);
    assert_eq!(t.indexable_unique_blobs, 22);
    let skipped: BTreeMap<&str, u64> = report
        .skipped
        .iter()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    assert_eq!(
        skipped,
        BTreeMap::from([
            ("binary", 1),
            ("lfs_pointer", 1),
            ("non_utf8_path", 1),
            ("submodule", 1),
            ("symlink", 2),
            ("too_large", 1),
        ])
    );
    // Refs share blobs within a repo, so within-repo dedup is > 1.
    assert!(t.within_repo_ratio > 1.0);
    assert!(t.repo_unique_bytes > t.unique_blob_bytes);
    // alpha-fork shares alpha's blobs (fork); vendorer vendors http_client.go.
    assert!(t.cross_repo_savings.fork > 0);
    assert!(t.cross_repo_savings.vendored > 0);
    assert_eq!(
        t.cross_repo_savings.total(),
        t.repo_unique_bytes - t.unique_blob_bytes
    );
    assert!(t.indexable_unique_bytes <= t.unique_blob_bytes);
    assert!(report.catalog.unique_tree_oids > 0);
    assert_eq!(report.catalog.ref_path_entries, 62);
    let md = report.to_markdown("now");
    assert!(md.contains("| fixtures/vendorer | go |"));
}

#[test]
fn caps_quarantine_and_hardening() {
    let tmp = tempfile::tempdir().unwrap();
    let fx = fixtures::build(&tmp.path().join("fx")).unwrap();
    let mut tier = fixture_tier(&fx);
    tier.repos.retain(|r| r.repo_id == "fixtures/edge");
    let edge = tier.repos[0].clone();

    // The blob cap quarantines after the fetch.
    tier.max_blobs = 1;
    let opts = test_opts(&tmp.path().join("a"));
    let recs = mirror_tier(&tier, &[], &opts, 1, |_| {}).unwrap();
    assert!(
        matches!(&recs[0].state, MirrorState::Quarantined { reason } if reason.contains("blob count")),
        "{:?}",
        recs[0]
    );
    assert!(!opts.final_path(&edge).unwrap().exists());
    assert!(
        read_marker(&opts.quarantine_path(&edge).unwrap())
            .unwrap()
            .is_some()
    );
    let again = mirror_tier(&tier, &[], &opts, 1, |_| {}).unwrap();
    assert!(matches!(
        again[0].state,
        MirrorState::AlreadyQuarantined { .. }
    ));
    // A quarantined repo is excluded from the manifest, never partial.
    let built = build_manifest(&tier, &opts, tmp.path(), 8).unwrap();
    assert!(built.manifest.repos.is_empty());
    assert_eq!(built.excluded.len(), 1);

    // The pack cap quarantines (during or right after the transfer).
    tier.max_blobs = 1_000_000;
    tier.max_pack_bytes = 1;
    let opts = test_opts(&tmp.path().join("b"));
    let recs = mirror_tier(&tier, &[], &opts, 1, |_| {}).unwrap();
    assert!(
        matches!(&recs[0].state, MirrorState::Quarantined { reason } if reason.contains("object bytes")),
        "{:?}",
        recs[0]
    );

    // Without the test-only override, the hardened config refuses file://.
    tier.max_pack_bytes = 1 << 30;
    let opts = MirrorOptions::new(tmp.path().join("c/mirrors"), tmp.path().join("c/logs"));
    let recs = mirror_tier(&tier, &[], &opts, 1, |_| {}).unwrap();
    assert!(
        matches!(&recs[0].state, MirrorState::Failed { .. }),
        "{:?}",
        recs[0]
    );
}

/// Run hardened git in `dir` with input, returning trimmed stdout.
fn git_in(dir: &Path, args: &[&str], input: &str) -> String {
    use std::io::Write;
    let mut child = lanternfish_core::git::git_cmd(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A reftable source repo (so it can hold case-colliding refs on any
/// filesystem) with one commit and `refs` pointing at it.
fn case_source(dir: &Path, refs: &[&str]) {
    let ok = lanternfish_core::git::hardened_git()
        .args(["init", "--bare", "--quiet", "--ref-format=reftable"])
        .arg(dir)
        .status()
        .unwrap();
    assert!(ok.success());
    let blob = git_in(dir, &["hash-object", "-w", "--stdin"], "hello\n");
    let tree = git_in(dir, &["mktree"], &format!("100644 blob {blob}\tREADME\n"));
    let commit = git_in(dir, &["commit-tree", &tree, "-m", "init"], "");
    for r in refs {
        git_in(dir, &["update-ref", r, &commit], "");
    }
    git_in(dir, &["symbolic-ref", "HEAD", "refs/heads/main"], "");
}

#[test]
fn refs_differing_only_in_case_are_kept() {
    // Full names that collide, and directory prefixes that collide.
    for refs in [
        &["refs/heads/main", "refs/heads/Topic", "refs/heads/topic"][..],
        &[
            "refs/heads/main",
            "refs/tags/rel/Doc/1.0",
            "refs/tags/rel/doc/2.0",
        ][..],
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src.git");
        case_source(&src, refs);
        let tier = TierFile {
            name: "case".into(),
            max_refs: 8,
            all_refs: false,
            target_bytes: None,
            max_pack_bytes: 1 << 30,
            max_blobs: 1_000_000,
            repos: vec![spec("case", &src, None)],
        };
        let opts = test_opts(tmp.path());
        let recs = mirror_tier(&tier, &[], &opts, 1, |_| {}).unwrap();
        assert_eq!(recs[0].state, MirrorState::Mirrored, "{:?}", recs[0]);
        // Chosen up front from the advertisement, on any filesystem.
        assert_eq!(recs[0].ref_format.as_deref(), Some("reftable"));
        let mirror = GitRepo::open(opts.final_path(&tier.repos[0]).unwrap()).unwrap();
        let mut names: Vec<_> = mirror
            .list_refs()
            .unwrap()
            .into_iter()
            .map(|r| r.name)
            .collect();
        names.sort();
        let mut want: Vec<_> = refs.iter().map(|r| r.to_string()).collect();
        want.sort();
        assert_eq!(names, want);
        // A refresh keeps them and stays finished.
        let opts = MirrorOptions {
            refresh: true,
            ..opts
        };
        let recs = mirror_tier(&tier, &[], &opts, 1, |_| {}).unwrap();
        assert_eq!(recs[0].state, MirrorState::Mirrored, "{:?}", recs[0]);
    }
}

/// The ref-cap columns: with a cap at or above every repo's ref count they
/// equal the uncapped ones; with cap 1 they equal the report of the same
/// manifest truncated to each repo's first ref.
#[test]
fn ref_cap_columns_match_a_truncated_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let fx = fixtures::build(&tmp.path().join("fx")).unwrap();
    let meta = BTreeMap::new();
    let full = dedup::compute(&fx, &meta, false).unwrap();
    assert_eq!(full.ref_cap.cap, dedup::REF_CAP as u64);
    assert_eq!(full.ref_cap.refs_beyond_cap, 0);
    assert_eq!(
        full.ref_cap.repo_unique_bytes,
        full.totals.repo_unique_bytes
    );
    assert_eq!(full.ref_cap.per_ref_bytes, full.totals.per_ref_bytes);
    assert_eq!(full.ref_cap.beyond_cap_unique_bytes, 0);

    let capped = dedup::compute_with_cap(&fx, &meta, false, 1).unwrap();
    // Cap 1 keeps only the default branch.
    let mut first = fx.clone();
    for r in &mut first.repos {
        let d = r.default_branch.clone();
        r.refs.retain(|x| x.name == d);
        assert_eq!(r.refs.len(), 1);
    }
    let trunc = dedup::compute(&first, &meta, false).unwrap();
    let rc = &capped.ref_cap;
    assert_eq!(
        rc.refs_beyond_cap,
        fx.ref_count() as u64 - fx.repos.len() as u64
    );
    assert!(rc.refs_beyond_cap > 0);
    assert_eq!(rc.per_ref_bytes, trunc.totals.per_ref_bytes);
    assert_eq!(rc.repo_unique_bytes, trunc.totals.repo_unique_bytes);
    assert_eq!(
        rc.repo_unique_indexable_bytes,
        trunc.totals.repo_unique_indexable_bytes
    );
    assert_eq!(
        rc.beyond_cap_unique_bytes,
        capped.totals.repo_unique_bytes - trunc.totals.repo_unique_bytes
    );
    assert_eq!(
        rc.beyond_cap_per_ref_bytes,
        capped.totals.per_ref_bytes - trunc.totals.per_ref_bytes
    );
    for (row, t) in capped.repos.iter().zip(&trunc.repos) {
        assert_eq!(row.unique_bytes_capped, t.unique_bytes, "{}", row.repo_id);
        assert_eq!(row.refs_beyond_cap, row.refs_selected - 1);
    }
    let md = capped.to_markdown("now");
    assert!(md.contains("## Within-repo dedup at the 1-ref cap"), "{md}");
}
