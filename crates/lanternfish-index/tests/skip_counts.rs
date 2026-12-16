//! R114 stage B (`docs/design/skip-durable.md` §4.1): per-ref counts of
//! left-out occurrences, by wire reason name, recorded at build and kept
//! exact across updates.
//!
//! - A build records, for every ref, exactly the manifest walk's tally.
//! - After every update the generation's counts equal a fresh build's,
//!   under content globs (one blob lifted at `big/` and too large at
//!   `src/`, an excluded path), with removed, changed and added skipped
//!   files, and for a ref derived from the default branch.
//! - An old-side blob missing from the mirror recounts that ref from its
//!   own listing; the counts stay exact.
//! - All or nothing: an overlay over a base without counts has none, even
//!   on refs listed in full; so has one over a base where one ref lacks
//!   them.

mod common;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

use common::{ref_at, repo_entry, tree_commit, tree_commit_raw};
use lanternfish_core::git::git_cmd;
use lanternfish_core::{Engine, Manifest, SkipReason, SkipRules, fixtures, walk_manifest};
use lanternfish_index::{Snapshot, SpikeEngine, tamper};
use serde_json::Value;

/// The wire name of a reason (the server's `skipped[]` vocabulary).
fn wire(r: SkipReason) -> &'static str {
    match r {
        SkipReason::TooLarge => "file_too_large",
        SkipReason::Excluded => "excluded_by_config",
        other => other.as_str(),
    }
}

/// Every live ref's recorded counts as JSON (`null`: none recorded).
fn counts_of(dir: &Path) -> BTreeMap<(String, String), Value> {
    let snap = Snapshot::open(dir, None).unwrap();
    let mut out = BTreeMap::new();
    match snap.overlay_data() {
        Some(data) => {
            for r in &data.refs {
                let v = serde_json::to_value(r).unwrap();
                out.insert((r.repo.clone(), r.name.clone()), v["skipped"].clone());
            }
        }
        None => {
            let meta = snap.base().meta();
            for r in &meta.refs {
                let v = serde_json::to_value(r).unwrap();
                out.insert(
                    (meta.repos[r.repo as usize].clone(), r.name.clone()),
                    v["skipped"].clone(),
                );
            }
        }
    }
    out
}

/// The walk's tally per ref, as the recorded JSON would hold it.
fn walk_counts(m: &Manifest, rules: &SkipRules) -> BTreeMap<(String, String), Value> {
    let mut out: BTreeMap<(String, String), BTreeMap<String, u64>> = BTreeMap::new();
    for repo in &m.repos {
        for rf in &repo.refs {
            out.insert((repo.repo_id.clone(), rf.name.clone()), BTreeMap::new());
        }
    }
    walk_manifest(m, rules, |item| {
        if let Some(r) = item.verdict.reason() {
            *out.get_mut(&(item.occ.repo_id.clone(), item.occ.ref_name.clone()))
                .unwrap()
                .entry(wire(r).to_owned())
                .or_default() += 1;
        }
        Ok(())
    })
    .unwrap();
    out.into_iter()
        .map(|(k, v)| (k, serde_json::to_value(v).unwrap()))
        .collect()
}

fn assert_all_recorded(c: &BTreeMap<(String, String), Value>, what: &str) {
    for (k, v) in c {
        assert!(v.is_object(), "{what}: {k:?} has no counts: {v}");
    }
}

#[test]
fn ref_counts_recorded_at_build_match_the_walk() {
    let dir = tempfile::tempdir().unwrap();
    let m = fixtures::build(&dir.path().join("fixtures")).unwrap();
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let got = counts_of(&idx);
    assert_all_recorded(&got, "build");
    let want = walk_counts(&m, &SkipRules::LEGACY_D2);
    assert_eq!(got, want);
    // The fixtures hold every reason a walk gives, so this is not vacuous.
    let all: std::collections::BTreeSet<&str> = want
        .values()
        .flat_map(|v| v.as_object().unwrap().keys().map(String::as_str))
        .collect();
    for r in [
        "file_too_large",
        "binary",
        "lfs_pointer",
        "symlink",
        "submodule",
        "non_utf8_path",
    ] {
        assert!(all.contains(r), "the fixtures give {r}: {all:?}");
    }
}

const BIG: usize = 3 << 20;

fn big(tag: &str) -> Vec<u8> {
    let mut v = format!("{tag}\n").into_bytes();
    v.resize(BIG, b'a');
    v
}

const LFS: &[u8] = b"version https://git-lfs.github.com/spec/v1\noid sha256:00\nsize 9\n";

/// The rules of the glob test: 2 MiB, `big/**` lifted, `gen/**` excluded.
fn glob_rules() -> SkipRules {
    SkipRules::with_max_content_bytes(2 << 20)
        .unwrap()
        .with_globs(vec!["big/**".into()], vec!["gen/**".into()])
        .unwrap()
}

fn manifest(dir: &Path, refs: Vec<lanternfish_core::RefEntry>) -> Manifest {
    let mut m = Manifest {
        format_version: 1,
        tier: "T0".into(),
        repos: vec![repo_entry("synth/counts", dir, refs)],
    };
    m.sort();
    m.validate().unwrap();
    m
}

#[test]
fn ref_counts_after_updates_equal_a_fresh_build_under_globs() {
    let tmp = tempfile::tempdir().unwrap();
    let git = tmp.path().join("counts.git");
    let shared = big("SHARED");
    let c1 = tree_commit(
        &git,
        "refs/heads/main",
        &[
            ("big/a.txt", &shared),
            ("src/a.txt", &shared),
            ("gen/g.txt", b"generated\n"),
            ("bin.dat", b"x\0y\n"),
            ("del.bin", b"d\0\n"),
            ("lfs.txt", LFS),
            ("keep.txt", b"keep\n"),
        ],
    );
    let c2 = tree_commit(
        &git,
        "refs/heads/main",
        &[
            ("big/a.txt", &shared),
            ("src/a.txt", b"small now\n"),
            ("gen/g.txt", b"generated\n"),
            ("gen/h.txt", b"more generated\n"),
            ("bin.dat", b"x\0y\n"),
            ("new.bin", b"n\0\n"),
            ("lfs.txt", b"plain text now\n"),
            ("keep.txt", b"keep, changed\n"),
        ],
    );
    let c3 = tree_commit(
        &git,
        "refs/heads/main",
        &[
            ("big/a.txt", &shared),
            ("src/a.txt", b"small now\n"),
            ("src/b.txt", &big("OTHER")),
            ("bin.dat", b"x\0y\n"),
            ("new.bin", b"n\0\n"),
            ("lfs.txt", LFS),
            ("keep.txt", b"keep, changed\n"),
        ],
    );
    let rules = glob_rules();
    let engine = || SpikeEngine::legacy_d2().with_rules(rules.clone());
    let inc_dir = tmp.path().join("inc");
    std::fs::create_dir_all(&inc_dir).unwrap();
    let mut inc = engine();
    let base = manifest(&git, vec![ref_at("refs/heads/main", &c1)]);
    inc.index(&base, &inc_dir).unwrap();
    assert_eq!(counts_of(&inc_dir), walk_counts(&base, &rules), "base");
    let steps = [
        manifest(&git, vec![ref_at("refs/heads/main", &c2)]),
        // A new ref, derived from the default branch's base tree.
        manifest(
            &git,
            vec![
                ref_at("refs/heads/main", &c2),
                ref_at("refs/heads/other", &c3),
            ],
        ),
        manifest(
            &git,
            vec![
                ref_at("refs/heads/main", &c3),
                ref_at("refs/heads/other", &c1),
            ],
        ),
    ];
    for (i, m) in steps.iter().enumerate() {
        inc.update(m, &inc_dir).unwrap();
        let fresh_dir = tmp.path().join(format!("fresh{i}"));
        std::fs::create_dir_all(&fresh_dir).unwrap();
        engine().index(m, &fresh_dir).unwrap();
        let got = counts_of(&inc_dir);
        assert_all_recorded(&got, &format!("step {i}"));
        assert_eq!(
            got,
            counts_of(&fresh_dir),
            "step {i}: update vs fresh build"
        );
        assert_eq!(got, walk_counts(m, &rules), "step {i}: update vs walk");
    }
    // The glob cases were exercised: at c3, `src/b.txt` and `src/a.txt`
    // (c1) are too large, `big/a.txt` is not, `gen/` is excluded.
    let last = counts_of(&inc_dir);
    let other = &last[&("synth/counts".to_owned(), "refs/heads/other".to_owned())];
    assert_eq!(other["file_too_large"], 1, "{other}");
    assert_eq!(other["excluded_by_config"], 1, "{other}");
    assert_eq!(other["binary"], 2, "{other}");
}

/// `git mktree --missing` in `dir` from `ls-tree` lines: the same tree
/// object, whether or not its blobs are present.
fn mktree_missing(dir: &Path, ls_tree: &[u8]) -> String {
    let mut child = git_cmd(dir)
        .args(["mktree", "--missing"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(ls_tree).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "mktree");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn ref_counts_recount_when_an_old_side_blob_is_missing() {
    let tmp = tempfile::tempdir().unwrap();
    // X has both commits; Y has c2's objects and c1's tree, but not the
    // binary blob c2 removed.
    let x = tmp.path().join("x.git");
    let c1 = tree_commit(
        &x,
        "refs/heads/main",
        &[
            ("keep.txt", b"keep\n"),
            ("gone.bin", b"g\0\n"),
            ("b.bin", b"b\0\n"),
        ],
    );
    let y = tmp.path().join("y.git");
    let c2 = tree_commit(
        &y,
        "refs/heads/main",
        &[("keep.txt", b"keep, changed\n"), ("b.bin", b"b\0\n")],
    );
    let ls = git_cmd(&x).args(["ls-tree", &c1.1]).output().unwrap();
    assert!(ls.status.success());
    assert_eq!(
        mktree_missing(&y, &ls.stdout),
        c1.1,
        "the same tree object in Y"
    );

    let rules = SkipRules::LEGACY_D2;
    let dir = tmp.path().join("inc");
    std::fs::create_dir_all(&dir).unwrap();
    let mut inc = SpikeEngine::legacy_d2();
    let base = manifest(&x, vec![ref_at("refs/heads/main", &c1)]);
    inc.index(&base, &dir).unwrap();
    let m = manifest(&y, vec![ref_at("refs/heads/main", &c2)]);
    let stats = inc.update(&m, &dir).unwrap();
    assert_eq!(stats.extra["skip_count_fallbacks"], 1, "{:?}", stats.extra);
    let got = counts_of(&dir);
    assert_all_recorded(&got, "after the fallback");
    assert_eq!(got, walk_counts(&m, &rules));
}

#[test]
fn ref_counts_are_all_or_nothing_per_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let fx = fixtures::build(&tmp.path().join("fixtures")).unwrap();
    // A fixture repo's refs, and a moved and a new ref of it, so the
    // overlay holds a base ref, a derived ref and a ref listed in full.
    let mut base = fx.clone();
    base.repos.retain(|r| r.repo_id == "fixtures/alpha");
    base.validate().unwrap();
    let alpha = base.repos[0].clone();
    assert!(alpha.refs.len() >= 2, "{:?}", alpha.refs);
    let mut moved = base.clone();
    let first = moved.repos[0].refs[0].clone();
    moved.repos[0].refs[1].commit = first.commit.clone();
    moved.repos[0].refs[1].root_tree = first.root_tree.clone();
    let mut added = first.clone();
    added.name = "refs/heads/r114-new".into();
    moved.repos[0].refs.push(added);
    moved.sort();
    moved.validate().unwrap();

    for strip_all in [true, false] {
        let dir = tmp.path().join(format!("idx-{strip_all}"));
        std::fs::create_dir_all(&dir).unwrap();
        let mut inc = SpikeEngine::legacy_d2();
        inc.index(&base, &dir).unwrap();
        // Positive control: the build records counts on every ref (red on
        // a binary without stage B, which would pass the rest vacuously).
        assert_all_recorded(&counts_of(&dir), "before the tamper");
        // As an older binary wrote it: no counts (on every ref, or on one).
        let seg = tamper::base_dir(&dir).unwrap();
        tamper::edit_meta(&seg, true, |meta| {
            for (i, r) in meta["refs"].as_array_mut().unwrap().iter_mut().enumerate() {
                if strip_all || i == 0 {
                    r.as_object_mut().unwrap().remove("skipped");
                }
            }
        })
        .unwrap();
        let mut inc = SpikeEngine::legacy_d2();
        inc.open(&base, &dir).unwrap();
        inc.update(&moved, &dir).unwrap();
        let got = counts_of(&dir);
        assert_eq!(got.len(), moved.ref_count());
        for (k, v) in &got {
            assert!(v.is_null(), "strip_all={strip_all}: {k:?} has counts {v}");
        }
    }
}

/// R107's listing gate trusts the stored `non_utf8_path` count: a ref whose
/// count is 0 is never listed for files at non-UTF-8 paths. So updates must
/// keep it exact when such a file is added (a changed ref, through
/// `diff-tree`, and a new ref, listed in full) and removed: equal to a
/// fresh build and to the walk at every step, raw path bytes throughout.
#[test]
fn non_utf8_counts_follow_updates() {
    let tmp = tempfile::tempdir().unwrap();
    let x = tmp.path().join("x.git");
    let bad: &[u8] = b"bad-\xff.txt";
    let c1 = tree_commit_raw(&x, "refs/heads/main", &[(b"keep.txt", b"keep\n")]);
    let c2 = tree_commit_raw(
        &x,
        "refs/heads/main",
        &[(b"keep.txt", b"keep\n"), (bad, b"MARKER\n")],
    );
    let c3 = tree_commit_raw(&x, "refs/heads/main", &[(b"keep.txt", b"keep, changed\n")]);
    let steps = [
        manifest(
            &x,
            vec![
                ref_at("refs/heads/main", &c2),
                ref_at("refs/heads/dev", &c2),
            ],
        ),
        manifest(
            &x,
            vec![
                ref_at("refs/heads/main", &c3),
                ref_at("refs/heads/dev", &c2),
            ],
        ),
    ];
    let rules = SkipRules::LEGACY_D2;
    let dir = tmp.path().join("inc");
    std::fs::create_dir_all(&dir).unwrap();
    let mut inc = SpikeEngine::legacy_d2();
    inc.index(&manifest(&x, vec![ref_at("refs/heads/main", &c1)]), &dir)
        .unwrap();
    let key = |rf: &str| ("synth/counts".to_owned(), rf.to_owned());
    for (i, m) in steps.iter().enumerate() {
        inc.update(m, &dir).unwrap();
        let got = counts_of(&dir);
        assert_all_recorded(&got, &format!("step {i}"));
        let fresh = tmp.path().join(format!("fresh-{i}"));
        std::fs::create_dir_all(&fresh).unwrap();
        SpikeEngine::legacy_d2().index(m, &fresh).unwrap();
        assert_eq!(got, counts_of(&fresh), "step {i}: update vs fresh build");
        assert_eq!(got, walk_counts(m, &rules), "step {i}: update vs walk");
        let main = got[&key("refs/heads/main")]["non_utf8_path"].as_u64();
        assert_eq!(main, (i == 0).then_some(1), "step {i}: {got:?}");
        assert_eq!(got[&key("refs/heads/dev")]["non_utf8_path"], 1, "step {i}");
    }
}

/// R107 review LOW 1: removing a non-UTF-8 file from a ref whose indexed
/// base holds it subtracts it: the count is absent after the update, as in
/// a fresh build and the walk.
#[test]
fn non_utf8_count_is_subtracted_when_the_base_file_is_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let x = tmp.path().join("x.git");
    let bad: &[u8] = b"bad-\xff.txt";
    let c2 = tree_commit_raw(
        &x,
        "refs/heads/main",
        &[(b"keep.txt", b"keep\n"), (bad, b"MARKER\n")],
    );
    let c3 = tree_commit_raw(&x, "refs/heads/main", &[(b"keep.txt", b"keep, changed\n")]);
    let dir = tmp.path().join("inc");
    std::fs::create_dir_all(&dir).unwrap();
    let mut inc = SpikeEngine::legacy_d2();
    inc.index(&manifest(&x, vec![ref_at("refs/heads/main", &c2)]), &dir)
        .unwrap();
    let key = ("synth/counts".to_owned(), "refs/heads/main".to_owned());
    assert_eq!(counts_of(&dir)[&key]["non_utf8_path"], 1);
    let m = manifest(&x, vec![ref_at("refs/heads/main", &c3)]);
    inc.update(&m, &dir).unwrap();
    let got = counts_of(&dir);
    let fresh = tmp.path().join("fresh");
    std::fs::create_dir_all(&fresh).unwrap();
    SpikeEngine::legacy_d2().index(&m, &fresh).unwrap();
    assert_eq!(got, counts_of(&fresh), "update vs fresh build");
    assert_eq!(
        got,
        walk_counts(&m, &SkipRules::LEGACY_D2),
        "update vs walk"
    );
    assert_eq!(got[&key]["non_utf8_path"].as_u64(), None, "{got:?}");
}
