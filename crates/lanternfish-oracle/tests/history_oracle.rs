//! The history oracles O1 to O4 against the walker (`design/history.md`
//! §3.2, §8), on `fixtures::history` (renames, a merge, deletes, a binary
//! file, a non-ASCII path, skewed dates, 51 commits), each run twice: on
//! the mirror as built, and on a copy with a commit-graph with changed-path
//! Bloom filters written (S0's form). The walker's answers must agree with
//! the oracles both times and be byte-identical between the two.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use lanternfish_core::fixtures::history::{self as fx, Hidden, HistoryFixture};
use lanternfish_core::git::history::{HistoryWalker, Limits, Oid};
use lanternfish_core::{HashAlgo, Query, QueryClass, SkipRules};
use lanternfish_oracle::history::{CommitFilter, HistoryOracle};

fn oid(s: &str) -> Oid {
    Oid::parse(s).unwrap()
}

fn walker(git_dir: &Path) -> HistoryWalker {
    HistoryWalker::new(git_dir, Limits::new(Duration::from_secs(120), 1 << 30))
}

fn literal(p: &str) -> Query {
    Query {
        id: format!("h-{p}"),
        class: QueryClass::C2,
        pattern: p.to_owned(),
        is_regex: false,
        case_sensitive: true,
        filters: Default::default(),
        k: None,
    }
}

/// Check every oracle against the walker on `git_dir`; return the
/// walker's answers as text, for the with/without commit-graph comparison.
fn agree(f: &HistoryFixture, git_dir: &Path) -> String {
    let w = walker(git_dir);
    let o = HistoryOracle::new(git_dir, f.algo);
    let mut out = String::new();
    let scopes: Vec<Vec<&str>> = vec![
        vec![f.main.as_str()],
        vec![f.v1.as_str()],
        vec![f.main.as_str(), f.v1.as_str()],
        vec![f.id("s3")],
    ];
    let mut all_paths: BTreeSet<Vec<u8>> = BTreeSet::new();
    for tips in &scopes {
        let tip_ids: Vec<Oid> = tips.iter().map(|t| oid(t)).collect();
        // O1, commits: the same set, order, parents and metadata.
        let oc = o.commits(tips).unwrap();
        let (keys, reach) = w.enumerate(&tip_ids).unwrap().into_parts();
        writeln!(out, "enumerate {keys:?}").unwrap();
        assert_eq!(
            keys.iter().map(|k| k.id.as_str()).collect::<Vec<_>>(),
            oc.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            "commit order"
        );
        let ids: Vec<Oid> = keys.iter().map(|k| k.id.clone()).collect();
        let metas = w.commits(&ids, &reach).unwrap();
        writeln!(out, "commits {metas:?}").unwrap();
        for ((k, (_, m)), c) in keys.iter().zip(&metas).zip(&oc) {
            let m = m.as_ref().expect("every fixture commit parses");
            assert_eq!(k.time, c.committer_time);
            assert_eq!(
                k.parents.iter().map(Oid::as_str).collect::<Vec<_>>(),
                c.parents
            );
            assert_eq!(
                m.parents.iter().map(Oid::as_str).collect::<Vec<_>>(),
                c.parents
            );
            // git re-encodes to UTF-8 (iconv); the walker decodes the
            // raw object itself (L5): the two must agree.
            assert_eq!(m.author.name.as_bytes(), c.author_name);
            assert_eq!(m.author.email.as_bytes(), c.author_email);
            assert_eq!(m.author.time, c.author_time);
            assert_eq!(m.committer.name.as_bytes(), c.committer_name);
            assert_eq!(m.committer.email.as_bytes(), c.committer_email);
            assert_eq!(m.committer.time, c.committer_time);
            assert_eq!(m.message.as_bytes(), c.message, "message of {}", c.id);
        }
        // O1, file diffs: the walker's one stream equals one diff-tree
        // per commit.
        let non_merge: Vec<Oid> = keys
            .iter()
            .filter(|k| !k.is_merge())
            .map(|k| k.id.clone())
            .collect();
        let changed = w.changed_paths(&non_merge, &reach, None).unwrap();
        writeln!(out, "changed {changed:?}").unwrap();
        let mut by_commit = std::collections::HashMap::new();
        for c in &changed {
            by_commit.insert(c.commit.as_str().to_owned(), c);
        }
        for c in &oc {
            let od = o.file_diffs(c).unwrap();
            let wd = by_commit.get(&c.id);
            let mut wd: Vec<_> = wd
                .map(|x| x.changes.clone())
                .unwrap_or_default()
                .into_iter()
                .map(|e| {
                    (
                        e.path, e.old_mode, e.new_mode, e.old_oid, e.new_oid, e.status,
                    )
                })
                .collect();
            wd.sort();
            let od: Vec<_> = od
                .into_iter()
                .map(|e| {
                    (
                        e.path, e.old_mode, e.new_mode, e.old_oid, e.new_oid, e.status,
                    )
                })
                .collect();
            assert_eq!(wd, od, "file diffs of {}", c.id);
            for d in &od {
                all_paths.insert(d.0.clone());
            }
        }
    }
    // O3, file history: every path ever changed and three directories,
    // from each tip; same set as O3, in §3.1's order.
    all_paths.extend([b"src".to_vec(), b"lit".to_vec(), b"docs".to_vec()]);
    for tip in [f.main.as_str(), f.v1.as_str(), f.id("c20")] {
        let keys = w.enumerate(&[oid(tip)]).unwrap().into_keys();
        let rank: std::collections::HashMap<&str, usize> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| (k.id.as_str(), i))
            .collect();
        for path in &all_paths {
            let mut o3 = o.file_history(tip, path).unwrap();
            o3.sort_by_key(|id| rank[id.as_str()]);
            let fh = w.file_history(&oid(tip), path).unwrap().into_keys();
            writeln!(out, "file_history {tip} {path:?} {fh:?}").unwrap();
            assert_eq!(
                fh.iter().map(|k| k.id.as_str()).collect::<Vec<_>>(),
                o3,
                "file history of {} at {tip}",
                String::from_utf8_lossy(path)
            );
        }
    }
    // O4, blame: every file of three trees, line for line.
    for tip in [f.main.as_str(), f.v1.as_str(), f.id("c20")] {
        let files: Vec<Vec<u8>> = lanternfish_core::GitRepo::open(git_dir)
            .unwrap()
            .ls_tree(tip)
            .unwrap()
            .into_iter()
            .map(|e| e.path)
            .collect();
        assert!(files.len() >= 8);
        for path in files {
            let ob = o.blame(tip, &path).unwrap();
            let wb = w.blame(&oid(tip), &path, None).unwrap();
            writeln!(out, "blame {tip} {path:?} {wb:?}").unwrap();
            assert_eq!(
                ob.len(),
                wb.lines.len(),
                "{}",
                String::from_utf8_lossy(&path)
            );
            for (x, y) in ob.iter().zip(&wb.lines) {
                let c = &wb.commits[&y.commit];
                assert_eq!(x.commit, y.commit.as_str());
                assert_eq!((x.orig_line, x.final_line), (y.orig_line, y.final_line));
                assert_eq!(x.filename[..], y.orig_path[..]);
                assert_eq!(x.text, y.text);
                assert_eq!(x.author, c.author.name.as_bytes());
                assert_eq!(x.author_mail, format!("<{}>", c.author.email).as_bytes());
                assert_eq!(x.author_time, c.author.time);
                assert_eq!(x.committer, c.committer.name.as_bytes());
                assert_eq!(
                    x.committer_mail,
                    format!("<{}>", c.committer.email).as_bytes()
                );
                assert_eq!(x.committer_time, c.committer.time);
                assert_eq!(x.summary, c.summary.as_bytes());
                assert_eq!(x.boundary, c.boundary);
                assert_eq!(
                    x.previous,
                    c.previous
                        .as_ref()
                        .map(|(i, p)| (i.as_str().to_owned(), p.clone()))
                );
            }
        }
    }
    // Line history, both ways (no oracle of its own in §3.2: git's `log
    // -L` is the definition; recorded so the graph comparison covers it).
    for (tip, path, s, e) in [
        (f.main.as_str(), &b"src/b.rs"[..], 1, 10),
        (f.v1.as_str(), &b"src/a.rs"[..], 1, 10),
        (f.main.as_str(), "docs/ünï.txt".as_bytes(), 1, 9),
        (f.main.as_str(), &b"README.md"[..], 1, 1),
    ] {
        let lh = w.line_history(&oid(tip), path, s, e).unwrap();
        writeln!(out, "line_history {tip} {path:?} {lh:?}").unwrap();
    }
    out
}

fn run_both_ways(algo: HashAlgo, hidden: Hidden) {
    let d = tempfile::tempdir().unwrap();
    let f = fx::build(d.path(), algo, hidden).unwrap();
    let plain = agree(&f, &f.git_dir);
    let copy = d.path().join("graph.git");
    fx::copy_repo(&f.git_dir, &copy).unwrap();
    fx::write_commit_graph(&copy).unwrap();
    assert!(copy.join("objects/info/commit-graph").exists());
    let graph = agree(&f, &copy);
    assert!(
        plain == graph,
        "a commit-graph changed the walker's answers"
    );
}

/// As [`run_both_ways`], with the graph written by the sync role's own
/// writer (`mirror::write_commit_graph`: split layers, v2 filters, every
/// ref reachable, hidden ones included, grafts ignored): the walker's
/// visible answers must not change (history S0 review, LOW 3).
fn run_with_mirror_graph(algo: HashAlgo, hidden: Hidden) {
    use lanternfish_corpus::mirror::{Caps, MirrorOptions, RefFetchOutcome, write_commit_graph};
    let d = tempfile::tempdir().unwrap();
    let f = fx::build(d.path(), algo, hidden).unwrap();
    let plain = agree(&f, &f.git_dir);
    let copy = d.path().join("graph.git");
    fx::copy_repo(&f.git_dir, &copy).unwrap();
    let scratch = d.path().join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let caps = Caps {
        max_pack_bytes: u64::MAX,
        max_blobs: u64::MAX,
    };
    let outcome = write_commit_graph(
        &copy,
        caps,
        &MirrorOptions::new(&scratch, &scratch),
        Duration::from_secs(120),
        &scratch.join("graph.log"),
        &|| true,
    )
    .unwrap();
    let version = lanternfish_core::git::hardened_git()
        .arg("--version")
        .output()
        .unwrap();
    let version =
        lanternfish_core::git::parse_git_version(std::str::from_utf8(&version.stdout).unwrap())
            .unwrap();
    if version < (2, 46) {
        eprintln!("skipped: the rest needs git 2.46 or later");
        return;
    }
    assert_eq!(outcome, RefFetchOutcome::Done, "{hidden:?}");
    assert!(
        copy.join("objects/info/commit-graphs/commit-graph-chain")
            .exists()
    );
    let graph = agree(&f, &copy);
    assert!(
        plain == graph,
        "the mirror's commit-graph changed the walker's answers ({hidden:?})"
    );
}

// One test per variant, so they run in parallel.
#[test]
fn mirror_graph_agrees_with_a_hidden_branch() {
    run_with_mirror_graph(HashAlgo::Sha1, Hidden::Base);
}

#[test]
fn mirror_graph_agrees_with_hidden_branches_and_tags() {
    run_with_mirror_graph(HashAlgo::Sha1, Hidden::Added);
}

#[test]
fn mirror_graph_agrees_with_a_grafts_file() {
    run_with_mirror_graph(HashAlgo::Sha1, Hidden::Grafts);
}

#[test]
fn mirror_graph_agrees_with_replace_refs() {
    run_with_mirror_graph(HashAlgo::Sha1, Hidden::Replace);
}

#[test]
fn mirror_graph_agrees_sha256_hidden_head() {
    run_with_mirror_graph(HashAlgo::Sha256, Hidden::HiddenHead);
}

#[test]
fn history_oracle_agrees_sha1_with_and_without_commit_graph() {
    run_both_ways(HashAlgo::Sha1, Hidden::Base);
}

#[test]
fn history_oracle_agrees_sha256_hidden_head() {
    run_both_ways(HashAlgo::Sha256, Hidden::HiddenHead);
}

#[test]
fn history_oracle_diff_and_commit_search() {
    let d = tempfile::tempdir().unwrap();
    let f = fx::build(d.path(), HashAlgo::Sha1, Hidden::Base).unwrap();
    let o = HistoryOracle::new(&f.git_dir, f.algo);
    let rules = SkipRules::LEGACY_D2;
    let main = [f.main.as_str()];

    // O1 diff search: the needle is added once and removed once; the
    // hidden branch's needle is not reachable from main.
    let (hits, skipped) = o.diff_search(&main, &rules, &literal("needle")).unwrap();
    let got: Vec<(&str, u8)> = hits.iter().map(|h| (h.commit.as_str(), h.sign)).collect();
    assert_eq!(
        got,
        vec![(f.id("needle_remove"), b'-'), (f.id("needle_add"), b'+')]
    );
    assert!(hits.iter().all(|h| h.path == b"src/b.rs" && h.line == 11));
    // The binary file's diffs are path-only, never searched.
    assert!(!skipped.is_empty());
    assert!(skipped.iter().all(|s| s.path == b"data/bin.dat"));
    let (bin, _) = o.diff_search(&main, &rules, &literal("binary")).unwrap();
    assert!(bin.is_empty());
    // From the hidden tip, its needle is found (the oracle is not the
    // visibility filter; the caller's tips are).
    let (h, _) = o
        .diff_search(&[f.id("hidden")], &rules, &literal("HIDDEN-ONLY"))
        .unwrap();
    assert_eq!(h.len(), 1);

    // Never-index globs make a side path-only (H4).
    let never = SkipRules::LEGACY_D2
        .with_globs(vec![], vec!["secret/**".to_owned()])
        .unwrap();
    let (k, _) = o.diff_search(&main, &rules, &literal("KEY")).unwrap();
    assert_eq!(k.len(), 3, "root's add, c25's change (- and +)");
    let (k, ks) = o.diff_search(&main, &never, &literal("KEY")).unwrap();
    assert!(k.is_empty());
    assert_eq!(ks.iter().filter(|s| s.path == b"secret/key.pem").count(), 2);

    // O2 agrees with O1's commit set on literals that touch no binary,
    // never-index or over-cap file.
    for p in [
        "needle",
        "token7",
        "unicode 25",
        "side three",
        "hello",
        "glob",
        "KEY",
    ] {
        let (hits, _) = o.diff_search(&main, &rules, &literal(p)).unwrap();
        let o1: BTreeSet<String> = hits.into_iter().map(|h| h.commit).collect();
        let o2 = o.log_g(&main, p).unwrap();
        assert_eq!(o1, o2, "O1 and O2 on {p:?}");
        assert!(!o1.is_empty(), "{p:?} must hit");
    }

    // O1 commit search: author, message and dates over the metadata,
    // merges included.
    let by = |filter: CommitFilter| o.commit_search(&main, &filter).unwrap();
    let carol = by(CommitFilter {
        author: Some(regex::bytes::Regex::new("Carol").unwrap()),
        ..Default::default()
    });
    assert_eq!(carol, vec![f.id("s3"), f.id("s2"), f.id("s1")]);
    let needle = by(CommitFilter {
        message: Some(regex::bytes::Regex::new("needle").unwrap()),
        ..Default::default()
    });
    assert_eq!(needle, vec![f.id("needle_remove"), f.id("needle_add")]);
    let merges = by(CommitFilter {
        message: Some(regex::bytes::Regex::new("^Merge").unwrap()),
        ..Default::default()
    });
    assert_eq!(merges, vec![f.id("merge")]);
    let skewed = by(CommitFilter {
        before: Some(1_700_000_000 - 1),
        ..Default::default()
    });
    assert_eq!(skewed, vec![f.id("skew")]);
    let email = by(CommitFilter {
        author: Some(regex::bytes::Regex::new("<bob@example\\.com>").unwrap()),
        after: Some(1_700_000_000 + 39 * 600),
        ..Default::default()
    });
    assert!(email.contains(&f.id("c39").to_owned()));
    assert!(!email.contains(&f.id("c38").to_owned()));
}
