//! What one repository may cost an index run. One whose refs list more
//! than the bounds allow is an error that names it, before its content is
//! read, and never memory the process does not have. An ordinary repository with
//! many refs is not refused, whatever its refs share.

mod common;

use std::path::{Path, PathBuf};

use common::{exhaustive, query, ref_at, repo_entry};
use lanternfish_core::git::child::{self, ChildLimits, LimitKind};
use lanternfish_core::git::git_cmd;
use lanternfish_core::git::size::{Measured, RepoLimits, RepoSize, measure};
use lanternfish_core::{Engine, Error, GitRepo, Manifest, RepoEntry, SkipRules};
use lanternfish_index::SpikeEngine;
use lanternfish_index::limits::{BuildOpts, IndexLimits, OverlayRoom, overlay_full};
use lanternfish_index::update;

fn git(dir: &Path, args: &[&str], input: &str) -> String {
    let mut c = git_cmd(dir);
    c.args(args);
    let out = child::output(&mut c, Some(input.into()), ChildLimits::INDEX, 1 << 30).unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn init(dir: PathBuf) -> PathBuf {
    git(&dir, &["init", "-q", "--bare"], "");
    dir
}

fn blob(dir: &Path, text: &str) -> String {
    git(dir, &["hash-object", "-w", "--stdin"], text)
}

/// A tree of files (`f`) and directories (`d`).
fn tree(dir: &Path, entries: &[(char, String, &str)]) -> String {
    let list: String = entries
        .iter()
        .map(|(kind, name, id)| match kind {
            'd' => format!("040000 tree {id}\t{name}\n"),
            _ => format!("100644 blob {id}\t{name}\n"),
        })
        .collect();
    git(dir, &["mktree"], &list)
}

/// A tree that names one subtree `wide` times, `deep` times over:
/// `wide^deep` files.
fn nest(dir: &Path, leaf: &str, wide: usize, deep: usize) -> String {
    let mut t = tree(dir, &[('f', "f".into(), leaf)]);
    for _ in 1..deep {
        let e: Vec<_> = (0..wide).map(|i| ('d', format!("d{i:02}"), &*t)).collect();
        t = tree(dir, &e);
    }
    let e: Vec<_> = (0..wide).map(|i| ('d', format!("d{i:02}"), &*t)).collect();
    tree(dir, &e)
}

fn refs(id: &str, dir: &Path, roots: &[String]) -> RepoEntry {
    let refs = roots
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let commit = git(dir, &["hash-object", "-t", "tree", "-w", "--stdin"], "");
            let name = if i == 0 {
                "refs/heads/main".to_owned()
            } else {
                format!("refs/heads/b{i:04}")
            };
            ref_at(&name, &(commit, t.clone()))
        })
        .collect();
    repo_entry(id, dir, refs)
}

fn manifest(repos: Vec<RepoEntry>) -> Manifest {
    let mut m = Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "limits".into(),
        repos,
    };
    m.sort();
    m
}

/// The repository and the bound an error names.
fn git_limit(e: &anyhow::Error) -> Option<(PathBuf, LimitKind)> {
    e.chain().find_map(|c| match c.downcast_ref() {
        Some(Error::GitLimit { git_dir, kind }) => Some((git_dir.clone()?, *kind)),
        _ => None,
    })
}

struct World {
    _d: tempfile::TempDir,
    index: PathBuf,
    good: RepoEntry,
    bad: PathBuf,
}

/// An index of one ordinary repository, and an empty one beside it.
fn world() -> World {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let g = init(d.path().join("good.git"));
    let root = tree(&g, &[('f', "a.txt".into(), &blob(&g, "good_word\n"))]);
    let good = refs("good", &g, &[root]);
    let index = d.path().join("index");
    let mut e = SpikeEngine::legacy_d2();
    e.index(&manifest(vec![good.clone()]), &index).unwrap();
    let bad = init(d.path().join("bad.git"));
    World {
        _d: d,
        index,
        good,
        bad,
    }
}

/// The bounds a release has, over a repository written against them: 40
/// refs, each with its own million and more of paths.
#[test]
fn refs_that_add_up_to_too_much_are_a_limit_not_an_abort() {
    let w = world();
    let leaf = blob(&w.bad, "x\n");
    let n = nest(&w.bad, &leaf, 30, 4);
    let roots: Vec<String> = (0..40)
        .map(|i| tree(&w.bad, &[('d', format!("r{i:02}"), &n)]))
        .collect();
    // Each alone is within the bounds.
    let repo = GitRepo::open(&w.bad).unwrap();
    measure(&repo, &[&roots[0]], &RepoLimits::INDEX).unwrap();
    let m = manifest(vec![w.good.clone(), refs("bad", &w.bad, &roots)]);
    let e = update::update(&w.index, &m, &SkipRules::LEGACY_D2, None).unwrap_err();
    assert_eq!(
        git_limit(&e),
        Some((w.bad.clone(), LimitKind::Size)),
        "{e:#}"
    );
    // A full build stops there too.
    let e = SpikeEngine::legacy_d2().rebuild(&m, &w.index).unwrap_err();
    assert_eq!(
        git_limit(&e),
        Some((w.bad.clone(), LimitKind::Size)),
        "{e:#}"
    );
    // What was served still is.
    let mut e = SpikeEngine::legacy_d2();
    let old = manifest(vec![w.good.clone()]);
    e.open(&old, &w.index).unwrap();
    assert_eq!(
        exhaustive(&e, &query("q", "good_word", false, true, None)).len(),
        1
    );
}

/// Small bounds: `paths` over all refs, and room in an overlay for
/// `overlay` entries.
fn limits(paths: u64, overlay: u64) -> IndexLimits {
    let room = OverlayRoom {
        entries: overlay,
        path_bytes: 1 << 20,
    };
    IndexLimits {
        repo: RepoLimits {
            paths,
            ..RepoLimits::INDEX
        },
        overlay_repo: room,
        overlay: room,
        ..Default::default()
    }
}

/// The measure against a count over git's own listings, for refs that
/// share some trees, have some at other paths, and repeat a root.
#[test]
fn the_measure_counts_what_refs_share_once() {
    let d = tempfile::tempdir().unwrap();
    let g = init(d.path().join("r.git"));
    let (x, y) = (blob(&g, "x\n"), blob(&g, "y\n"));
    let (nx, ny) = (nest(&g, &x, 3, 3), nest(&g, &y, 3, 2));
    let two = |a: &str, b: &str| {
        let e = [
            ('f', "file".into(), &*x),
            ('d', "one".into(), a),
            ('d', "two".into(), b),
        ];
        tree(&g, &e)
    };
    let roots = [
        two(&nx, &ny),
        two(&ny, &nx),
        two(&nx, &ny),
        two(&nx, &nx),
        nx.clone(),
    ];
    let repo = GitRepo::open(&g).unwrap();
    let mut want = RepoSize::default();
    let (mut paths, mut dirs) = (std::collections::BTreeSet::new(), Vec::new());
    let mut largest = (0, 0);
    for root in &roots {
        let list = repo.ls_tree_with_trees(root).unwrap();
        want.listed += list.len() as u64;
        let bytes: usize = list.iter().map(|e| e.path.len()).sum();
        largest = largest.max((list.len() as u64, bytes as u64));
        dirs.push((Vec::new(), root.clone()));
        for e in list {
            if e.size.is_none() {
                dirs.push((e.path.clone(), e.oid));
            }
            paths.insert(e.path);
        }
    }
    dirs.sort();
    dirs.dedup();
    want.paths = paths.len() as u64;
    want.path_bytes = paths.iter().map(|p| p.len() as u64).sum();
    want.dirs = dirs.len() as u64;
    want.dir_entries = dirs
        .iter()
        .map(|(_, t)| git(&g, &["ls-tree", t], "").lines().count() as u64)
        .sum();
    let ids: Vec<&str> = roots.iter().map(String::as_str).collect();
    assert_eq!(measure(&repo, &ids, &RepoLimits::INDEX).unwrap(), want);

    // Every bound, at the size and one below it.
    let exact = RepoLimits {
        listing_entries: largest.0,
        listing_path_bytes: largest.1,
        paths: want.paths,
        path_bytes: want.path_bytes,
        dirs: want.dirs,
        dir_entries: want.dir_entries,
        listed: want.listed,
        ..RepoLimits::INDEX
    };
    assert_eq!(measure(&repo, &ids, &exact).unwrap(), want);
    let below: [fn(&mut RepoLimits) -> &mut u64; 7] = [
        |l| &mut l.listing_entries,
        |l| &mut l.listing_path_bytes,
        |l| &mut l.paths,
        |l| &mut l.path_bytes,
        |l| &mut l.dirs,
        |l| &mut l.dir_entries,
        |l| &mut l.listed,
    ];
    for (i, field) in below.into_iter().enumerate() {
        let mut l = exact;
        *field(&mut l) -= 1;
        match measure(&repo, &ids, &l) {
            Err(Error::GitLimit { kind, git_dir }) => {
                assert_eq!((kind, git_dir), (LimitKind::Size, Some(g.clone())));
            }
            other => panic!("bound {i}: {other:?}"),
        }
    }
    let none = RepoLimits {
        time: std::time::Duration::ZERO,
        ..RepoLimits::INDEX
    };
    assert!(matches!(
        measure(&repo, &ids, &none),
        Err(Error::GitLimit {
            kind: LimitKind::Time,
            ..
        })
    ));
    // A root that is not there is a failure of git, not a size.
    assert!(matches!(
        measure(&repo, &[&"1".repeat(40)], &RepoLimits::INDEX),
        Err(Error::Git(_))
    ));
}

/// A repository that a build takes can be too much for an overlay, where
/// refs share nothing: the update says so and publishes nothing, a rebuild
/// takes it, and the next small change is an ordinary update again.
#[test]
fn changes_that_do_not_fit_an_overlay_ask_for_a_new_base() {
    let w = world();
    let leaf = blob(&w.bad, "shared_word\n");
    let n = nest(&w.bad, &leaf, 3, 3);
    // Ten refs of 27 files and one of their own.
    let mut roots: Vec<String> = (0..10)
        .map(|i| {
            let own = blob(&w.bad, &format!("own_{i}_word\n"));
            tree(
                &w.bad,
                &[('d', "all".into(), &n), ('f', "own".into(), &own)],
            )
        })
        .collect();
    let opts = BuildOpts {
        limits: limits(80, 100),
        ..Default::default()
    };
    let rules = SkipRules::LEGACY_D2;
    let update = |m: &Manifest| update::update_within(&w.index, m, &rules, &opts, None);
    let m = manifest(vec![w.good.clone(), refs("many", &w.bad, &roots)]);
    let served = || lanternfish_index::snapshot::read_record(&w.index).unwrap();
    let before = served();
    let e = update(&m).unwrap_err();
    assert_eq!(overlay_full(&e).map(|o| &*o.repo_id), Some("many"), "{e:#}");
    assert_eq!(git_limit(&e), None);
    assert_eq!(served(), before);

    let mut e = SpikeEngine::legacy_d2().with_limits(opts.limits);
    e.rebuild(&m, &w.index).unwrap();
    let hits = |e: &SpikeEngine, word: &str| exhaustive(e, &query("q", word, false, true, None));
    assert_eq!(hits(&e, "shared_word").len(), 270);

    let own = blob(&w.bad, "new_word\n");
    roots[3] = tree(
        &w.bad,
        &[('d', "all".into(), &n), ('f', "own".into(), &own)],
    );
    let m = manifest(vec![w.good.clone(), refs("many", &w.bad, &roots)]);
    update(&m).unwrap().unwrap();
    e.open(&m, &w.index).unwrap();
    assert_eq!(hits(&e, "shared_word").len(), 270);
    assert_eq!(hits(&e, "new_word").len(), 1);
    assert_eq!(hits(&e, "own_3_word").len(), 0);
}

/// The room of an overlay is one for all repositories, reused entries
/// count, and the one named is a changed one: leaving its change out helps.
#[test]
fn a_full_overlay_names_the_changed_repository_with_the_most() {
    let w = world();
    let files = |n: usize, word: &str| {
        let b = blob(&w.bad, word);
        let e: Vec<_> = (0..n).map(|i| ('f', format!("f{i:03}"), &*b)).collect();
        tree(&w.bad, &e)
    };
    let one = |id: &str, root: String| refs(id, &w.bad, &[root]);
    let opts = BuildOpts {
        limits: limits(1000, 100),
        ..Default::default()
    };
    let update = |repos: Vec<RepoEntry>| {
        let m = manifest(repos);
        update::update_within(&w.index, &m, &SkipRules::LEGACY_D2, &opts, None)
    };
    let big = one("a-served", files(70, "one\n"));
    update(vec![w.good.clone(), big.clone()]).unwrap();
    let (small, more) = (
        one("b-new", files(10, "b\n")),
        one("c-new", files(25, "c\n")),
    );
    let e = update(vec![w.good.clone(), big.clone(), small.clone(), more]).unwrap_err();
    assert_eq!(
        overlay_full(&e).map(|o| &*o.repo_id),
        Some("c-new"),
        "{e:#}"
    );
    update(vec![w.good.clone(), big, small]).unwrap();
}

/// Measured from an earlier measure, a repository is never smaller than it
/// is, is not measured again as a whole for a small change, and is when the
/// bound of the changes passes a limit that the repository keeps to.
#[test]
fn a_measure_carried_over_never_counts_too_little() {
    let d = tempfile::tempdir().unwrap();
    let g = init(d.path().join("r.git"));
    let repo = GitRepo::open(&g).unwrap();
    let words: Vec<String> = (0..12).map(|i| blob(&g, &format!("{i}\n"))).collect();
    let nests: Vec<String> = words.iter().map(|b| nest(&g, b, 3, 2)).collect();
    let root = |step: usize, r: usize| {
        let own = &nests[(step * 5 + r) % 12];
        let mut e = vec![
            ('d', "same".into(), &*nests[0]),
            ('d', format!("r{r}"), &**own),
            ('f', "file".into(), &*words[step % 12]),
        ];
        // A directory that becomes a file, and back.
        e.push(match (step + r) % 2 {
            0 => ('d', "swap".into(), &*nests[r]),
            _ => ('f', "swap".into(), &*words[r]),
        });
        tree(&g, &e)
    };
    let mut last = None;
    let mut largest = RepoSize::default();
    for step in 0..12 {
        let refs: Vec<(String, String)> = (0..4)
            .filter(|r| (step + r) % 5 != 0)
            .map(|r| (format!("refs/heads/{r}"), root(step, r)))
            .collect();
        let refs: Vec<(&str, &str)> = refs.iter().map(|(a, b)| (&**a, &**b)).collect();
        let roots: Vec<&str> = refs.iter().map(|r| r.1).collect();
        let m = Measured::of(&repo, &refs, &RepoLimits::INDEX, last.take()).unwrap();
        let (got, real) = (
            m.size(),
            measure(&repo, &roots, &RepoLimits::INDEX).unwrap(),
        );
        for (what, got, real) in [
            ("paths", got.paths, real.paths),
            ("path bytes", got.path_bytes, real.path_bytes),
            ("dirs", got.dirs, real.dirs),
            ("dir entries", got.dir_entries, real.dir_entries),
            ("listed", got.listed, real.listed),
        ] {
            assert!(got >= real, "step {step}: {what} {got} < {real}");
        }
        largest = got;
        // Nothing changed: nothing is added.
        let same = Measured::of(&repo, &refs, &RepoLimits::INDEX, Some(m.clone())).unwrap();
        assert_eq!(same.size(), got);
        // Too much as carried over, not as it is.
        let tight = RepoLimits {
            paths: real.paths,
            ..RepoLimits::INDEX
        };
        let exact = Measured::of(&repo, &refs, &tight, Some(m.clone())).unwrap();
        assert!(exact.size().paths == real.paths);
        last = Some(m);
    }
    let fresh: Vec<String> = (0..4).map(|r| root(11, r)).collect();
    let fresh: Vec<&str> = fresh.iter().map(String::as_str).collect();
    let real = measure(&repo, &fresh, &RepoLimits::INDEX).unwrap();
    assert!(largest.dirs > real.dirs, "nothing was carried over");
}

/// A full build works on one repository for a bounded time, whatever takes
/// it; the time others take is not counted against it. Nothing is published.
#[test]
fn a_repository_that_takes_too_long_is_named() {
    use lanternfish_index::limits::TEST_BUILD_TIME;
    use std::time::Duration;
    let w = world();
    let root = tree(&w.bad, &[('f', "a".into(), &blob(&w.bad, "slow_word\n"))]);
    let m = manifest(vec![w.good.clone(), refs("bad", &w.bad, &[root])]);
    let build = |limits: IndexLimits| {
        let mut e = SpikeEngine::legacy_d2().with_limits(limits);
        e.rebuild(&m, &w.index).map(|_| e)
    };
    let took = |id: &str, t: Duration| {
        let mut all = TEST_BUILD_TIME.lock().unwrap();
        all.clear();
        all.insert(id.to_owned(), t);
    };
    let limit = IndexLimits::default().build_time;
    let before = lanternfish_index::snapshot::read_record(&w.index).unwrap();
    for (id, dir) in [("bad", &w.bad), ("good", &w.good.mirror_path)] {
        took(id, limit);
        let e = build(IndexLimits::default()).unwrap_err();
        let want = Some((dir.clone(), LimitKind::BuildTime));
        assert_eq!(git_limit(&e), want, "{e:#}");
        let now = lanternfish_index::snapshot::read_record(&w.index).unwrap();
        assert_eq!(now, before);
    }
    took("bad", limit - Duration::from_secs(60));
    let e = build(IndexLimits::default()).unwrap();
    assert_eq!(
        exhaustive(&e, &query("q", "slow_word", false, true, None)).len(),
        1
    );

    // Measuring is part of it, in an update too.
    let e = tree(&w.bad, &[('f', "b".into(), &blob(&w.bad, "new\n"))]);
    let m = manifest(vec![w.good.clone(), refs("new", &w.bad, &[e])]);
    let opts = BuildOpts {
        limits: IndexLimits {
            build_time: Duration::ZERO,
            ..Default::default()
        },
        ..Default::default()
    };
    // Measured from nothing: this process has not seen the mirror so.
    let moved = w.bad.with_file_name("moved.git");
    std::fs::rename(&w.bad, &moved).unwrap();
    let mut m = m;
    for r in m.repos.iter_mut().filter(|r| r.repo_id == "new") {
        r.mirror_path.clone_from(&moved);
    }
    let e = update::update_within(&w.index, &m, &SkipRules::LEGACY_D2, &opts, None).unwrap_err();
    let want = Some((moved, LimitKind::BuildTime));
    assert_eq!(git_limit(&e), want, "{e:#}");
}

/// The bounds a release has.
#[test]
fn release_values() {
    use std::time::Duration;
    let want = IndexLimits {
        repo: RepoLimits {
            listing_entries: 2_000_000,
            listing_path_bytes: 268_435_456,
            paths: 4_000_000,
            path_bytes: 536_870_912,
            dirs: 16_000_000,
            dir_entries: 128_000_000,
            listed: 400_000_000,
            time: Duration::from_secs(1800),
        },
        overlay_repo: OverlayRoom {
            entries: 1_000_000,
            path_bytes: 134_217_728,
        },
        overlay: OverlayRoom {
            entries: 4_000_000,
            path_bytes: 536_870_912,
        },
        build_time: Duration::from_secs(900),
    };
    assert_eq!(IndexLimits::default(), want);
    assert_eq!(BuildOpts::default().limits, want);
    let git = ChildLimits {
        memory: 2_147_483_648,
        time: Duration::from_secs(600),
    };
    assert_eq!(ChildLimits::INDEX, git);
}

/// A measure carried over a push keeps to the bounds of one listing and of
/// all of them, which refs reach without a new directory or path.
#[test]
fn a_measure_carried_over_keeps_the_bounds_of_listings() {
    let d = tempfile::tempdir().unwrap();
    let g = init(d.path().join("r.git"));
    let repo = GitRepo::open(&g).unwrap();
    let x = blob(&g, "x\n");
    let (sub, small) = (nest(&g, &x, 3, 2), tree(&g, &[('f', "f".into(), &x)]));
    let one = tree(&g, &[('d', "long_name".into(), &sub)]);
    let refs = [("refs/heads/a", &*one), ("refs/heads/b", &*small)];
    let all = Measured::of(&repo, &refs, &RepoLimits::INDEX, None).unwrap();
    let list = |t: &str| repo.ls_tree_with_trees(t).unwrap();
    let entries = list(&one).len() as u64;
    let bytes: u64 = list(&one).iter().map(|e| e.path.len() as u64).sum();
    assert_eq!(all.size().listed, entries + 1);

    // `b` becomes what `a` is: nothing new but what is listed.
    let same = [("refs/heads/a", &*one), ("refs/heads/b", &*one)];
    // Lower bounds than at the last measure.
    for (refs, listed, field) in [
        (
            same,
            2 * entries,
            (|l| &mut l.listed) as fn(&mut RepoLimits) -> &mut u64,
        ),
        (refs, entries, |l| &mut l.listing_entries),
        (refs, bytes, |l| &mut l.listing_path_bytes),
    ] {
        let mut l = RepoLimits::INDEX;
        *field(&mut l) = listed;
        Measured::of(&repo, &refs, &l, Some(all.clone())).unwrap();
        *field(&mut l) -= 1;
        let e = Measured::of(&repo, &refs, &l, Some(all.clone())).unwrap_err();
        let size = matches!(
            e,
            Error::GitLimit {
                kind: LimitKind::Size,
                ..
            }
        );
        assert!(size, "{e}");
    }
}

/// An overlay without the counts its base has, as an older binary writes
/// it, is derived again and not reused. That is no change either: it has no
/// bound, also when it is larger than a change may be.
#[test]
fn an_overlay_derived_again_is_no_change() {
    let w = world();
    let files = |own: &str| {
        let own = blob(&w.bad, own);
        let e: Vec<_> = (0..9).map(|i| ('f', format!("f{i}"), &*own)).collect();
        tree(&w.bad, &e)
    };
    let many = refs("many", &w.bad, &[files("many_word\n")]);
    let update = |m: &Manifest, limits| {
        let opts = BuildOpts {
            limits,
            ..Default::default()
        };
        update::update_within(&w.index, m, &SkipRules::LEGACY_D2, &opts, None)
    };
    let m = manifest(vec![w.good.clone(), many.clone()]);
    update(&m, IndexLimits::default()).unwrap().unwrap();
    let mut stripped = 0;
    lanternfish_index::tamper::edit_overlay(&w.index, true, |bytes| {
        let mut v: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        for r in v["refs"].as_array_mut().unwrap() {
            let had = r.as_object_mut().unwrap().remove("skipped");
            stripped += u32::from(had.is_some_and(|s| !s.is_null()));
        }
        *bytes = serde_json::to_vec(&v).unwrap();
    })
    .unwrap();
    assert!(stripped > 0);

    let one = tree(&w.bad, &[('f', "f".into(), &blob(&w.bad, "one_word\n"))]);
    let m = manifest(vec![w.good.clone(), many, refs("one", &w.bad, &[one])]);
    update(&m, limits(1000, 4)).unwrap().unwrap();
    let mut e = SpikeEngine::legacy_d2();
    e.open(&m, &w.index).unwrap();
    for (word, n) in [("many_word", 9), ("one_word", 1)] {
        let hits = exhaustive(&e, &query("q", word, false, true, None));
        assert_eq!(hits.len(), n, "{word}");
    }
}

/// Path bytes are counted like entries, new and served ones alike, against
/// the bound of one repository and that of all.
#[test]
fn an_overlay_is_bounded_in_path_bytes_too() {
    let w = world();
    // Paths of 4 bytes.
    let repo = |id: &str, n: usize| {
        let b = blob(&w.bad, &format!("{id}\n"));
        let e: Vec<_> = (0..n).map(|i| ('f', format!("f{i:03}"), &*b)).collect();
        refs(id, &w.bad, &[tree(&w.bad, &e)])
    };
    let room = |path_bytes| OverlayRoom {
        entries: 1000,
        path_bytes,
    };
    let opts = BuildOpts {
        limits: IndexLimits {
            overlay_repo: room(40),
            overlay: room(60),
            ..Default::default()
        },
        ..Default::default()
    };
    let update = |more: &[RepoEntry]| {
        let m = manifest([std::slice::from_ref(&w.good), more].concat());
        update::update_within(&w.index, &m, &SkipRules::LEGACY_D2, &opts, None)
    };
    let full = |more: &[RepoEntry]| {
        let e = update(more).unwrap_err();
        overlay_full(&e).map(|o| o.repo_id.clone())
    };
    let a = repo("a-served", 10);
    assert_eq!(full(&[repo("a-served", 11)]).as_deref(), Some("a-served"));
    update(std::slice::from_ref(&a)).unwrap();
    assert_eq!(full(&[a.clone(), repo("b", 6)]).as_deref(), Some("b"));
    update(&[a, repo("b", 5)]).unwrap();
}
