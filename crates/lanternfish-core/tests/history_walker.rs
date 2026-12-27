//! The history walker's H tests (`design/history.md` §2.3, §8; slice S1).
//!
//! Every test builds `fixtures::history` in a temporary directory. The
//! walker-level leak tests compare whole transcripts of walker answers and
//! errors between mirrors that differ only in hidden state (R44): a hidden
//! branch moved, added or deleted, a hidden `HEAD` carrying `.mailmap`,
//! `.gitattributes` and a note, and grafts plus a replace ref.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lanternfish_core::HashAlgo;
use lanternfish_core::fixtures::history::{self as fx, Hidden, HistoryFixture};
use lanternfish_core::git::git_binary;
use lanternfish_core::git::history::{
    HistoryError, HistoryWalker, Limits, MergeSides, Oid, SpawnHook, args_to_strings, fixed_config,
};

const GIB: u64 = 1 << 30;

fn limits() -> Limits {
    Limits::new(Duration::from_secs(120), GIB)
}

fn oid(s: &str) -> Oid {
    Oid::parse(s).unwrap()
}

fn build(dir: &Path, hidden: Hidden) -> HistoryFixture {
    fx::build(dir, HashAlgo::Sha1, hidden).unwrap()
}

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<(Vec<String>, Vec<u8>)>>,
    count: AtomicUsize,
}

impl SpawnHook for Recorder {
    fn before_spawn(&self, args: &[OsString], stdin: &[u8]) {
        self.count.fetch_add(1, Ordering::SeqCst);
        self.calls
            .lock()
            .unwrap()
            .push((args_to_strings(args), stdin.to_vec()));
    }
}

/// Every walker entry point over `tips`, rendered as text: answers and
/// errors alike. Two mirrors whose visible state is the same must give the
/// same transcript byte for byte.
fn transcript(w: &HistoryWalker, f: &HistoryFixture, probe_ids: &[String]) -> String {
    let main = oid(&f.main);
    let v1 = oid(&f.v1);
    let tips = [main.clone(), v1.clone()];
    let mut t = String::new();
    let walk = w.enumerate(&tips);
    // The keys only: the set is bound to this walker (L-a).
    writeln!(t, "enumerate {:?}", walk.as_ref().map(|e| e.keys())).unwrap();
    let (keys, reach) = walk.unwrap().into_parts();
    let ids: Vec<Oid> = keys.iter().map(|k| k.id.clone()).collect();
    writeln!(t, "commits {:?}", w.commits(&ids, &reach)).unwrap();
    let non_merge: Vec<Oid> = keys
        .iter()
        .filter(|k| !k.is_merge())
        .map(|k| k.id.clone())
        .collect();
    writeln!(t, "changed {:?}", w.changed_paths(&non_merge, &reach, None)).unwrap();
    for path in [
        "src/a.rs",
        "src/b.rs",
        "README.md",
        "data/bin.dat",
        "docs/ünï.txt",
        "lit/*",
        "lit/:(glob)a",
        "lit/a",
        ":(glob)*.md",
        ":!README.md",
        "src",
        "hidden.txt",
        ".mailmap",
        "nope",
    ] {
        for tip in &tips {
            writeln!(
                t,
                "file_history {tip} {path} {:?}",
                w.file_history(tip, path.as_bytes()).map(|e| e.into_keys())
            )
            .unwrap();
        }
    }
    for (tip, path, range) in [
        (&main, "src/b.rs", None),
        (&main, "README.md", None),
        (&main, "docs/ünï.txt", None),
        (&main, "side.txt", Some((1, 99))),
        (&v1, "src/a.rs", Some((2, 5))),
        (&main, "src/a.rs", None),
        (&main, "hidden.txt", None),
        (&main, ".mailmap", None),
        (&main, "src/b.rs", Some((0, 3))),
        (&main, "src/b.rs", Some((50, 60))),
        (&main, fx::ALG_PATH, None),
        (&main, fx::INDENT_PATH, None),
        (&main, fx::FORGE_PATH, Some((119, 122))),
    ] {
        writeln!(
            t,
            "blame {tip} {path} {range:?} {:?}",
            w.blame(tip, path.as_bytes(), range)
        )
        .unwrap();
    }
    for (tip, path, s, e) in [
        (&main, "src/b.rs", 1, 11),
        (&main, "src/b.rs", 3, 3),
        (&main, "docs/ünï.txt", 1, 99),
        (&v1, "src/a.rs", 1, 10),
        (&main, "README.md", 1, 1),
        (&main, "nope", 1, 1),
        (&main, "src/b.rs", 99, 100),
        (&main, fx::ALG_PATH, 1, 6),
        (&main, fx::INDENT_PATH, 1, 8),
    ] {
        writeln!(
            t,
            "line_history {tip} {path} {s},{e} {:?}",
            w.line_history(tip, path.as_bytes(), s, e)
        )
        .unwrap();
    }
    for path in ["src/b.rs", "src", "nope", ".mailmap", "hidden.txt"] {
        writeln!(
            t,
            "entry_at {path} {:?}",
            w.entry_at(&main, path.as_bytes())
        )
        .unwrap();
    }
    for id in probe_ids {
        writeln!(t, "usable {id} {:?}", w.usable(id, &tips)).unwrap();
    }
    t
}

/// Ids every transcript asks `usable` about: visible ones, the hidden
/// commits of every variant (which exist in some mirrors and not in
/// others), a random well-formed id and malformed ones.
fn probe_ids(fixtures: &[&HistoryFixture]) -> Vec<String> {
    let mut ids = vec![
        fixtures[0].main.clone(),
        fixtures[0].id("c10").to_owned(),
        fixtures[0].id("s2").to_owned(),
        "0123456789abcdef0123456789abcdef01234567".to_owned(),
        "HEAD".to_owned(),
        "refs/heads/hidden".to_owned(),
        fixtures[0].main[..12].to_owned(),
    ];
    // Objects that exist in every variant but are not commits: main's
    // root tree, a subtree and a blob. Never usable, never peeled.
    let repo = lanternfish_core::GitRepo::open(&fixtures[0].git_dir).unwrap();
    for e in repo.ls_tree_with_trees(&fixtures[0].main).unwrap() {
        if e.path == b"src" || e.path == b"README.md" {
            ids.push(e.oid);
        }
    }
    let w0 = HistoryWalker::new(&fixtures[0].git_dir, limits());
    let main0 = oid(&fixtures[0].main);
    let walk0 = w0.enumerate(std::slice::from_ref(&main0)).unwrap();
    let root_tree = w0.commits(&[main0], walk0.reachable()).unwrap()[0]
        .1
        .as_ref()
        .unwrap()
        .tree
        .as_str()
        .to_owned();
    ids.push(root_tree);
    for f in fixtures {
        for n in ["hidden", "hidden2", "tag_on_visible"] {
            if let Some(h) = f.commits.get(n) {
                ids.push(h.clone());
            }
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

#[test]
fn walker_reads_the_fixture() {
    let d = tempfile::tempdir().unwrap();
    let f = build(d.path(), Hidden::Base);
    let w = HistoryWalker::new(&f.git_dir, limits());
    let main = oid(&f.main);
    let (keys, reach) = w
        .enumerate(std::slice::from_ref(&main))
        .unwrap()
        .into_parts();
    // root + 40 + 3 side + merge + rename + needle_add + delete + skew +
    // signed + needle_remove.
    assert_eq!(keys.len(), 1 + 40 + 3 + 1 + 6);
    assert_eq!(keys.iter().filter(|k| k.is_merge()).count(), 1);
    // §3.1's order: time descending, then id; the skewed commit sorts by
    // its own (old) committer time, after the root.
    for w2 in keys.windows(2) {
        assert!(
            w2[0].time > w2[1].time || (w2[0].time == w2[1].time && w2[0].id < w2[1].id),
            "order"
        );
    }
    assert_eq!(keys.last().unwrap().id.as_str(), f.id("skew"));
    // The hidden branch is not reached from main.
    assert!(!keys.iter().any(|k| k.id.as_str() == f.id("hidden")));

    // Metadata from raw objects: continuation headers and the encoding.
    let signed = w.commits(&[oid(f.id("signed"))], &reach).unwrap();
    let m = signed[0].1.as_ref().unwrap();
    // L5: the canonical text form, decoded per the encoding header: the
    // Latin-1 name, and the bytes C3 A9 as two Latin-1 characters.
    assert_eq!(m.author.name, "D\u{e4}v\u{e9} Signer");
    assert_eq!(m.committer.name, "D\u{e4}v\u{e9} Signer");
    assert_eq!(m.author.tz, "+0100");
    assert_eq!(m.encoding.as_deref(), Some(&b"ISO-8859-1"[..]));
    assert_eq!(m.message, "signed commit\n\nwith a body caf\u{c3}\u{a9}\n");
    assert_eq!(m.subject(), "signed commit");
    // Blame gives the same text for that commit (its line of
    // docs/ünï.txt), from the same decoding, and only walked commits.
    let ub = w.blame(&main, "docs/ünï.txt".as_bytes(), None).unwrap();
    let sc = &ub.commits[&oid(f.id("signed"))];
    assert_eq!(sc.author, m.author);
    assert_eq!(sc.committer, m.committer);
    assert_eq!(sc.summary, "signed commit");
    assert!(ub.commits.keys().all(|k| reach.contains(k)));
    let c3 = w.commits(&[oid(f.id("c3"))], &reach).unwrap();
    let m = c3[0].1.as_ref().unwrap();
    assert_eq!(m.author.email, "bob@example.com");
    assert!(
        m.message
            .ends_with("Signed-off-by: Bob Example <bob@example.com>\n")
    );

    // A merge has no diff; a root diffs against the empty tree.
    let ch = w
        .changed_paths(&[oid(f.id("merge")), oid(f.id("root"))], &reach, None)
        .unwrap();
    assert_eq!(ch.len(), 1);
    assert_eq!(ch[0].commit.as_str(), f.id("root"));
    assert_eq!(ch[0].changes.len(), 10);
    assert!(ch[0].changes.iter().all(|c| c.status == b'A'));

    // File history: no rename following; the rename commit is in both.
    let fh = |p: &str| -> Vec<String> {
        w.file_history(&main, p.as_bytes())
            .unwrap()
            .into_keys()
            .into_iter()
            .map(|k| k.id.as_str().to_owned())
            .collect()
    };
    let b = fh("src/b.rs");
    assert_eq!(
        b,
        vec![f.id("needle_remove"), f.id("needle_add"), f.id("rename")]
    );
    let a = fh("src/a.rs");
    assert_eq!(a.len(), 1 + 40 + 1);
    assert_eq!(a[0], f.id("rename"));
    // Literal pathspecs (I-M8): `*` and `:(glob)` match only themselves.
    assert_eq!(fh("lit/*"), vec![f.id("c13"), f.id("root")]);
    assert_eq!(fh("lit/:(glob)a"), vec![f.id("c14"), f.id("root")]);
    assert_eq!(fh("lit/a"), vec![f.id("c12"), f.id("root")]);
    assert_eq!(fh(":(glob)*.md"), vec![f.id("c15"), f.id("root")]);
    assert_eq!(fh(":!README.md"), vec![f.id("c16"), f.id("root")]);
    // A directory path lists what changed under it (as `git log -- dir`).
    assert_eq!(fh("lit").len(), 4);
    // Non-merge only: the side commit that changed README is listed, the
    // merge is not.
    let readme = fh("README.md");
    assert!(readme.contains(&f.id("s2").to_owned()));
    assert!(!readme.contains(&f.id("merge").to_owned()));

    // Blame follows the whole-file rename inside the ancestry.
    let bl = w.blame(&main, b"src/b.rs", None).unwrap();
    assert_eq!(bl.lines.len(), 10);
    assert_eq!(bl.lines[1].text, b"line 31 token31");
    assert_eq!(bl.lines[1].commit.as_str(), f.id("c31"));
    assert_eq!(bl.lines[1].orig_path[..], b"src/a.rs"[..]);
    let c31 = &bl.commits[&oid(f.id("c31"))];
    assert_eq!(c31.author.name, "Bob Example");
    assert_eq!(c31.author.email, "bob@example.com");
    assert_eq!(c31.summary, "change 31");
    let ranged = w.blame(&main, b"src/b.rs", Some((3, 4))).unwrap();
    assert_eq!(
        ranged
            .lines
            .iter()
            .map(|l| l.final_line)
            .collect::<Vec<_>>(),
        vec![3, 4]
    );
    assert_eq!(
        w.blame(&main, b"nope", None).unwrap_err(),
        HistoryError::NotFound
    );
    assert_eq!(
        w.blame(&main, b"src", None).unwrap_err(),
        HistoryError::NotFound
    );

    // Line history stops at the rename (--no-renames, I-H3): the lines
    // of src/b.rs were last added, as a whole file, by the rename commit;
    // nothing from src/a.rs's history comes through.
    let lh = w.line_history(&main, b"src/b.rs", 1, 11).unwrap();
    let lc: Vec<&str> = lh.iter().map(|r| r.commit.as_str()).collect();
    assert_eq!(lc, vec![f.id("rename")]);
    let add = &lh[0].ranges[0];
    assert_eq!(
        (add.old_start, add.old_len, add.new_start, add.new_len),
        (0, 0, 1, 10)
    );
    // On v1 (before the rename), src/a.rs's line 2 has its own history.
    let lh = w.line_history(&oid(&f.v1), b"src/a.rs", 2, 2).unwrap();
    let lc: Vec<&str> = lh.iter().map(|r| r.commit.as_str()).collect();
    assert_eq!(lc, vec![f.id("c21"), f.id("c11"), f.id("c1"), f.id("root")]);

    // Usable: reachable from a visible tip, nothing else.
    assert!(w.usable(f.id("c5"), std::slice::from_ref(&main)).unwrap());
    assert!(
        !w.usable(f.id("hidden"), std::slice::from_ref(&main))
            .unwrap()
    );
    assert!(!w.usable("HEAD", std::slice::from_ref(&main)).unwrap());
    assert!(
        !w.usable(&"0".repeat(40), std::slice::from_ref(&main))
            .unwrap()
    );
}

#[test]
fn history_empty_visible_set_spawns_no_git() {
    // A git that does not exist: any spawn would fail. With an empty id
    // set every entry point answers empty and the hook sees no spawn.
    let d = tempfile::tempdir().unwrap();
    let f = build(d.path(), Hidden::Base);
    for git in [PathBuf::from("/nonexistent/lanternfish-git"), git_binary()] {
        let rec = Arc::new(Recorder::default());
        let w = HistoryWalker::new(&f.git_dir, limits())
            .with_git_binary(&git)
            .with_hook(rec.clone());
        let none = w.enumerate(&[]).unwrap();
        assert_eq!(none.keys(), &[]);
        let none = none.reachable();
        assert_eq!(w.changed_paths(&[], none, None).unwrap(), vec![]);
        assert_eq!(
            w.changed_paths(&[], none, Some(b"src/b.rs")).unwrap(),
            vec![]
        );
        assert_eq!(w.commits(&[], none).unwrap(), vec![]);
        assert!(!w.usable(&f.main, &[]).unwrap());
        assert_eq!(rec.count.load(Ordering::SeqCst), 0, "{git:?}");
    }
    // The binary is really the one used: a non-empty set fails on it.
    let rec = Arc::new(Recorder::default());
    let w = HistoryWalker::new(&f.git_dir, limits())
        .with_git_binary("/nonexistent/lanternfish-git")
        .with_hook(rec.clone());
    assert_eq!(
        w.enumerate(&[oid(&f.main)]).unwrap_err(),
        HistoryError::Transient
    );
    assert_eq!(rec.count.load(Ordering::SeqCst), 1);
}

#[test]
fn history_walks_start_at_visible_tips() {
    // Everything that reaches git: ids on stdin are visible tips (for
    // walks) or ids the walk itself produced (commits, blobs); positional
    // ids are tips; no ref name, `HEAD` or abbreviation reaches git.
    let d = tempfile::tempdir().unwrap();
    let f = build(d.path(), Hidden::HiddenHead);
    let rec = Arc::new(Recorder::default());
    let w = HistoryWalker::new(&f.git_dir, limits()).with_hook(rec.clone());
    let _ = transcript(&w, &f, &probe_ids(&[&f]));
    let tips = [f.main.clone(), f.v1.clone()];
    let reachable: Vec<String> = HistoryWalker::new(&f.git_dir, limits())
        .enumerate(&[oid(&f.main), oid(&f.v1)])
        .unwrap()
        .into_keys()
        .into_iter()
        .map(|k| k.id.as_str().to_owned())
        .collect();
    let mut tip_blobs: Vec<String> = Vec::new();
    for t in &tips {
        for l in plain_git(&f.git_dir, &["ls-tree", "-r", t]).lines() {
            tip_blobs.push(l.split(['\t', ' ']).nth(2).unwrap().to_owned());
        }
    }
    let empty = lanternfish_core::git::history::empty_tree(HashAlgo::Sha1);
    let mut checked: Vec<String> = Vec::new();
    let calls = rec.calls.lock().unwrap();
    assert!(calls.len() > 20);
    assert!(calls.iter().any(|(a, _)| a[0] == "merge-base"));
    for (args, stdin) in calls.iter() {
        let sub = args[0].as_str();
        let stdin_ids: Vec<String> = String::from_utf8(stdin.clone())
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        match sub {
            "rev-list"
                if args.iter().any(|a| a == "--max-count=1")
                    && !args.iter().any(|a| a == "--merges") =>
            {
                // L-d's ancestry check: the ids just type-checked (from the
                // walk's own answer) as positives, one visible tip negated.
                let (neg, pos): (Vec<&String>, Vec<&String>) =
                    stdin_ids.iter().partition(|i| i.starts_with('^'));
                assert_eq!(neg.len(), 1, "{stdin_ids:?}");
                assert!(tips.contains(&neg[0][1..].to_owned()), "{stdin_ids:?}");
                assert!(!pos.is_empty());
                assert!(pos.iter().all(|i| checked.contains(i)), "{stdin_ids:?}");
                assert!(pos.iter().all(|i| reachable.contains(i)), "{stdin_ids:?}");
            }
            "rev-list" | "log" => {
                assert!(!stdin_ids.is_empty());
                assert!(stdin_ids.iter().all(|i| tips.contains(i)), "{args:?}");
            }
            "diff-tree" => {
                // One commit a line, or a commit and its parent.
                assert!(
                    stdin_ids
                        .iter()
                        .flat_map(|l| l.split(' '))
                        .all(|i| reachable.iter().any(|r| r == i)),
                    "{args:?}"
                );
            }
            "cat-file" if args[1] == "--batch" => {
                // Commits from the walk, or a blob in a visible tip's tree
                // (`file_lines` reads the file at a tip).
                assert!(!stdin_ids.is_empty());
                assert!(
                    stdin_ids
                        .iter()
                        .all(|i| reachable.contains(i) || tip_blobs.contains(i)),
                    "{args:?} {stdin_ids:?}"
                );
            }
            "cat-file" => {
                // A type check: `usable`'s (one id, then its merge-bases)
                // or L-d's (the ids a blame or line history named).
                assert_eq!(args[1], "--batch-check");
                assert!(!stdin_ids.is_empty());
                checked = stdin_ids.clone();
            }
            "merge-base" => {
                // (the checked id or the empty tree, a visible tip).
                assert_eq!(args.len(), 4, "{args:?}");
                assert_eq!(args[1], "--is-ancestor");
                assert!(
                    (checked.len() == 1 && args[2] == checked[0]) || args[2] == empty,
                    "{args:?} after {checked:?}"
                );
                assert!(tips.contains(&args[3]), "{args:?}");
            }
            "blame" | "ls-tree" => {
                let pos: Vec<&String> = args[1..]
                    .iter()
                    .take_while(|a| *a != "--")
                    .filter(|a| a.len() == 40)
                    .collect();
                assert_eq!(pos.len(), 1);
                assert!(tips.contains(pos[0]), "{args:?}");
            }
            "rev-parse" | "config" => {}
            other => panic!("unexpected subcommand {other}"),
        }
        for a in args.iter().take_while(|a| *a != "--") {
            assert!(
                !a.contains("refs/") && a != "HEAD" && a != "main" && a != "v1",
                "{args:?}"
            );
        }
        for i in &stdin_ids {
            let i = i.strip_prefix('^').unwrap_or(i);
            // Full ids only: one a line, or for `diff-tree` a pair.
            let ids: Vec<&str> = i.split(' ').collect();
            assert!(ids.len() == 1 || (sub == "diff-tree" && ids.len() == 2));
            for i in ids {
                assert!(i.len() == 40 && i.bytes().all(|b| b.is_ascii_hexdigit()));
            }
        }
    }
}

#[test]
fn history_hidden_refs_change_nothing() {
    // R44: two states differing only in hidden refs (moved, added,
    // deleted, a hidden HEAD with .mailmap/.gitattributes/notes, grafts
    // and a replace ref) give byte-identical answers and errors.
    let d = tempfile::tempdir().unwrap();
    let variants = [
        Hidden::Base,
        Hidden::None,
        Hidden::Moved,
        Hidden::Added,
        Hidden::HiddenHead,
        Hidden::Grafts,
        Hidden::Replace,
        Hidden::HiddenConfig,
    ];
    let fixtures: Vec<HistoryFixture> = variants
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let dir = d.path().join(format!("v{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            build(&dir, *v)
        })
        .collect();
    for f in &fixtures[1..] {
        assert_eq!(
            f.main, fixtures[0].main,
            "visible history must be identical"
        );
        assert_eq!(f.v1, fixtures[0].v1);
    }
    let refs: Vec<&HistoryFixture> = fixtures.iter().collect();
    let ids = probe_ids(&refs);
    // H3: the same spawns too, in the same order, each with the same
    // number of standard-input lines.
    let run = |dir: &Path, f: &HistoryFixture| {
        let rec = Arc::new(Recorder::default());
        let t = transcript(
            &HistoryWalker::new(dir, limits()).with_hook(rec.clone()),
            f,
            &ids,
        );
        let spawns: Vec<(String, usize)> = rec
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|(a, s)| (a[0].clone(), s.iter().filter(|&&b| b == b'\n').count()))
            .collect();
        (t, spawns)
    };
    let (base, base_spawns) = run(&fixtures[0].git_dir, &fixtures[0]);
    assert!(base.contains("Ok("));
    assert!(base_spawns.len() > 20);
    for (f, v) in fixtures.iter().zip(variants).skip(1) {
        let (t, spawns) = run(&f.git_dir, f);
        assert!(t == base, "{v:?} differs:\n{}", first_diff(&base, &t));
        assert_eq!(spawns, base_spawns, "{v:?} spawns differ");
    }
    // And with a commit-graph (Bloom filters) written: the same bytes.
    for (i, f) in fixtures.iter().enumerate() {
        let copy = d.path().join(format!("graph{i}.git"));
        fx::copy_repo(&f.git_dir, &copy).unwrap();
        fx::write_commit_graph(&copy).unwrap();
        assert!(
            copy.join("objects/info/commit-graph").exists()
                || copy.join("objects/info/commit-graphs").exists(),
            "no commit-graph written for variant {i}"
        );
        let (t, spawns) = run(&copy, f);
        assert!(t == base, "graph {i} differs:\n{}", first_diff(&base, &t));
        assert_eq!(spawns, base_spawns, "graph {i} spawns differ");
    }
}

fn first_diff(a: &str, b: &str) -> String {
    for (x, y) in a.lines().zip(b.lines()) {
        if x != y {
            return format!("- {}\n+ {}", &x[..x.len().min(600)], &y[..y.len().min(600)]);
        }
    }
    format!("lengths {} {}", a.len(), b.len())
}

/// Run plain git (no H9 configuration; replace objects allowed) in a
/// fixture, as a reader without the walker's guards would.
fn plain_git(git_dir: &Path, args: &[&str]) -> String {
    let out = Command::new(git_binary())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("--git-dir")
        .arg(git_dir)
        .args(args)
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn history_fixture_hidden_state_has_teeth() {
    // Without H9, the hidden state would change answers: so the leak test
    // above is not passing vacuously.
    let d = tempfile::tempdir().unwrap();
    let hh = build(&d.path().join("hh"), Hidden::HiddenHead);
    let blame = plain_git(
        &hh.git_dir,
        &["blame", "--porcelain", &hh.main, "--", "src/b.rs"],
    );
    assert!(blame.contains("author Mapped"), "{blame}");
    let walker_blame = HistoryWalker::new(&hh.git_dir, limits())
        .blame(&oid(&hh.main), b"src/b.rs", None)
        .unwrap();
    assert!(
        walker_blame
            .commits
            .values()
            .all(|c| !c.author.name.starts_with("Mapped"))
    );
    let note = plain_git(&hh.git_dir, &["log", "-1", "--format=%N", &hh.main]);
    assert!(note.contains("a hidden note"), "{note}");
    // `.gitattributes` at the hidden HEAD: `*.txt -diff` makes a bare
    // repository's `log -L` print no lines for a .txt file.
    let lh = plain_git(
        &hh.git_dir,
        &["log", "-L1,2:docs/ünï.txt", "--format=%H", &hh.main],
    );
    assert!(lh.contains("Binary files"), "{lh}");

    // Grafts and the replace ref, each on its own, change a plain walk.
    let n = |s: String| s.lines().count();
    for v in [Hidden::Grafts, Hidden::Replace] {
        let g = build(&d.path().join(format!("{v:?}")), v);
        let plain = n(plain_git(&g.git_dir, &["rev-list", &g.main]));
        let walked = HistoryWalker::new(&g.git_dir, limits())
            .enumerate(&[oid(&g.main)])
            .unwrap()
            .len();
        assert_ne!(plain, walked, "{v:?} must change a plain walk");
        assert_eq!(walked, 51);
    }
    let gr = build(&d.path().join("gr"), Hidden::Base);

    // Pathspec magic: without `--literal-pathspecs` these names are a
    // glob and an exclusion, and list other commits.
    for (path, own) in [(":(glob)*.md", "c15"), (":!README.md", "c16")] {
        let plain = plain_git(
            &gr.git_dir,
            &[
                "log",
                "--format=%H",
                "--full-history",
                "--no-merges",
                &gr.main,
                "--",
                path,
            ],
        );
        let walked: Vec<String> = HistoryWalker::new(&gr.git_dir, limits())
            .file_history(&oid(&gr.main), path.as_bytes())
            .unwrap()
            .into_keys()
            .into_iter()
            .map(|k| k.id.as_str().to_owned())
            .collect();
        assert_eq!(
            walked,
            vec![gr.id(own).to_owned(), gr.id("root").to_owned()]
        );
        assert_ne!(plain.lines().collect::<Vec<_>>(), walked, "{path}");
    }

    // A hidden annotated tag on a visible commit: `merge-base` peels it,
    // `usable` does not.
    let ad = build(&d.path().join("ad"), Hidden::Added);
    let tag = ad.id("tag_on_visible");
    let st = Command::new(git_binary())
        .arg("--git-dir")
        .arg(&ad.git_dir)
        .args(["merge-base", "--is-ancestor", tag, &ad.main])
        .status()
        .unwrap();
    assert!(st.success(), "merge-base peels the tag");
    let w = HistoryWalker::new(&ad.git_dir, limits());
    assert!(!w.usable(tag, &[oid(&ad.main)]).unwrap());
    assert!(w.usable(ad.id("c10"), &[oid(&ad.main)]).unwrap());
}

#[test]
fn history_shallow_mirror_is_unavailable() {
    let d = tempfile::tempdir().unwrap();
    let f = build(d.path(), Hidden::None);
    std::fs::write(f.git_dir.join("shallow"), format!("{}\n", f.id("c10"))).unwrap();
    let rec = Arc::new(Recorder::default());
    let w = HistoryWalker::new(&f.git_dir, limits()).with_hook(rec.clone());
    let main = oid(&f.main);
    assert_eq!(
        w.enumerate(std::slice::from_ref(&main)).unwrap_err(),
        HistoryError::Unavailable
    );
    assert_eq!(
        w.file_history(&main, b"src/b.rs").unwrap_err(),
        HistoryError::Unavailable
    );
    assert_eq!(
        w.blame(&main, b"src/b.rs", None).unwrap_err(),
        HistoryError::Unavailable
    );
    // Only the probe ran: no walk.
    let calls = rec.calls.lock().unwrap();
    assert!(calls.iter().all(|(a, _)| a[0] == "rev-parse"), "{calls:?}");
}

fn fake_git(dir: &Path, body: &str) -> (PathBuf, PathBuf) {
    let pidfile = dir.join("fake.pid");
    let script = dir.join("fake-git");
    std::fs::write(
        &script,
        format!("#!/bin/sh\necho $$ > '{}'\n{body}\n", pidfile.display()),
    )
    .unwrap();
    let ok = Command::new("chmod")
        .arg("+x")
        .arg(&script)
        .status()
        .unwrap();
    assert!(ok.success());
    (script, pidfile)
}

/// The process is gone: neither running nor a zombie (it was reaped).
/// On Linux `/proc/<pid>` exists until a process is reaped (the gate image
/// may have no `ps`); on macOS `ps` lists a zombie too.
fn assert_reaped(pidfile: &Path) {
    let pid = std::fs::read_to_string(pidfile).unwrap();
    let pid = pid.trim();
    if Path::new("/proc/self").exists() {
        assert!(
            !Path::new("/proc").join(pid).exists(),
            "pid {pid} still present"
        );
    } else {
        let out = Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).trim().is_empty(),
            "pid {pid} still present: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

#[test]
fn history_deadline_kills_and_reaps() {
    let d = tempfile::tempdir().unwrap();
    let f = build(&d.path().join("r"), Hidden::None);
    let (git, pidfile) = fake_git(d.path(), "exec sleep 30");
    let start = Instant::now();
    let w = HistoryWalker::new(&f.git_dir, Limits::new(Duration::from_millis(400), GIB))
        .with_git_binary(&git);
    let err = w.enumerate(&[oid(&f.main)]).unwrap_err();
    assert_eq!(err, HistoryError::Deadline);
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    assert_reaped(&pidfile);
    assert!(!err.to_string().contains(&f.main));

    // A deadline already past spawns nothing.
    let rec = Arc::new(Recorder::default());
    let w = HistoryWalker::new(
        &f.git_dir,
        Limits {
            deadline: Instant::now(),
            max_output_bytes: GIB,
        },
    )
    .with_hook(rec.clone());
    assert_eq!(
        w.enumerate(&[oid(&f.main)]).unwrap_err(),
        HistoryError::Deadline
    );
    assert_eq!(rec.count.load(Ordering::SeqCst), 0);
}

#[test]
fn history_output_cap_kills_and_reaps() {
    let d = tempfile::tempdir().unwrap();
    let f = build(&d.path().join("r"), Hidden::None);
    let (git, pidfile) = fake_git(d.path(), "exec yes flood");
    let w = HistoryWalker::new(&f.git_dir, Limits::new(Duration::from_secs(60), 1 << 16))
        .with_git_binary(&git);
    assert_eq!(
        w.enumerate(&[oid(&f.main)]).unwrap_err(),
        HistoryError::OutputCap
    );
    assert_reaped(&pidfile);

    // Real git over the cap: the probe fits, the walk does not.
    let w = HistoryWalker::new(&f.git_dir, Limits::new(Duration::from_secs(60), 200));
    assert_eq!(
        w.enumerate(&[oid(&f.main)]).unwrap_err(),
        HistoryError::OutputCap
    );
}

#[derive(Default)]
struct Vanish {
    n: AtomicUsize,
    at: usize,
    dir: PathBuf,
    empty: bool,
}

impl SpawnHook for Vanish {
    fn before_spawn(&self, _: &[OsString], _: &[u8]) {
        if self.n.fetch_add(1, Ordering::SeqCst) + 1 == self.at {
            let away = self.dir.with_extension("away");
            std::fs::rename(&self.dir, &away).unwrap();
            if self.empty {
                std::fs::create_dir(&self.dir).unwrap();
            }
        }
    }
}

#[test]
fn history_mirror_vanished_is_one_fixed_transient_error() {
    let d = tempfile::tempdir().unwrap();
    let mut texts = Vec::new();
    // (a) gone before the call; (b) gone between the probe and the walk,
    // so git itself fails; (c) replaced by an empty directory mid-read;
    // (d) gone during the probe's config listing (L-c), which git answers
    // without complaint for a missing directory.
    for (case, at, empty) in [
        ("a", 0usize, false),
        ("b", 3, false),
        ("c", 3, true),
        ("d", 2, false),
    ] {
        let f = build(&d.path().join(case), Hidden::Base);
        let logged = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = logged.clone();
        let mut w = HistoryWalker::new(&f.git_dir, limits()).with_diag(Arc::new(move |m: &str| {
            sink.lock().unwrap().push(m.to_owned())
        }));
        if at == 0 {
            std::fs::rename(&f.git_dir, f.git_dir.with_extension("away")).unwrap();
        } else {
            w = w.with_hook(Arc::new(Vanish {
                at,
                dir: f.git_dir.clone(),
                empty,
                ..Vanish::default()
            }));
        }
        let main = oid(&f.main);
        let err = w.file_history(&main, b"src/b.rs").unwrap_err();
        assert_eq!(err, HistoryError::Transient, "case {case}");
        let text = err.to_string();
        assert!(
            !text.contains(&f.main) && !text.contains("history.git") && !text.contains("src/b.rs")
        );
        texts.push(text);
        if at != 0 && !empty {
            // git's own complaint went to the operator log only.
            assert!(!logged.lock().unwrap().is_empty(), "case {case}");
        }
    }
    assert!(texts.windows(2).all(|w| w[0] == w[1]), "{texts:?}");
}

#[test]
fn history_stderr_never_in_answers() {
    let d = tempfile::tempdir().unwrap();
    let f = build(d.path(), Hidden::Base);
    let logged = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = logged.clone();
    let w = HistoryWalker::new(&f.git_dir, limits()).with_diag(Arc::new(move |m: &str| {
        sink.lock().unwrap().push(m.to_owned())
    }));
    let missing = "0123456789abcdef0123456789abcdef01234567";
    // git fails on a tip the mirror does not have: history_unavailable
    // (L3: classified by exit status and the mirror's presence, never by
    // stderr).
    let err = w.enumerate(&[oid(missing)]).unwrap_err();
    assert_eq!(err, HistoryError::Unavailable);
    assert_eq!(err.to_string(), HistoryError::Unavailable.as_str());
    assert!(!format!("{err} {err:?}").contains(missing));
    let log = logged.lock().unwrap().join("\n");
    assert!(
        log.contains(missing),
        "stderr goes to the operator log: {log}"
    );
    // A missing commit object through cat-file is history_unavailable:
    // the walk ran, then the object went (a damaged mirror); the set is
    // the walker's own (L-a).
    let walk = w.enumerate(&[oid(&f.main)]).unwrap();
    let c7 = oid(f.id("c7"));
    std::fs::remove_file(loose(&f.git_dir, c7.as_str())).unwrap();
    let err = w
        .commits(std::slice::from_ref(&c7), walk.reachable())
        .unwrap_err();
    assert_eq!(err, HistoryError::Unavailable);
    assert!(!format!("{err} {err:?}").contains(c7.as_str()));
    // Blame at a missing commit: the same fixed error.
    assert_eq!(
        w.blame(&oid(missing), b"src/b.rs", None).unwrap_err(),
        HistoryError::Unavailable
    );
}

#[test]
fn history_sha256_mirror() {
    let d = tempfile::tempdir().unwrap();
    let f = fx::build(d.path(), HashAlgo::Sha256, Hidden::HiddenHead).unwrap();
    let w = HistoryWalker::new(&f.git_dir, limits());
    let main = oid(&f.main);
    assert_eq!(main.as_str().len(), 64);
    let keys = w.enumerate(std::slice::from_ref(&main)).unwrap();
    assert_eq!(keys.len(), 51);
    let bl = w.blame(&main, b"src/b.rs", None).unwrap();
    assert!(
        bl.commits
            .values()
            .all(|c| !c.author.name.starts_with("Mapped"))
    );
    let lh = w
        .line_history(&main, "docs/ünï.txt".as_bytes(), 1, 2)
        .unwrap();
    assert!(!lh.is_empty());
    // A SHA-1 id against a SHA-256 mirror is malformed for it.
    assert_eq!(
        w.enumerate(&[oid(&"a".repeat(40))]).unwrap_err(),
        HistoryError::Invalid
    );
    assert!(
        !w.usable(&"a".repeat(40), std::slice::from_ref(&main))
            .unwrap()
    );
}

#[test]
fn history_line_log_content_cannot_forge_records() {
    // M1: a text file whose line holds `x<NUL><id>` past byte 8000 comes out
    // verbatim in `log -L`; the id is a real commit no visible tip reaches.
    // It must never become a row.
    let d = tempfile::tempdir().unwrap();
    let f = build(d.path(), Hidden::Base);
    let target = f.id("forge_target");
    let main = f.main.clone();
    // Teeth: plain git prints the forged line with its NUL and the id.
    let raw = plain_git(
        &f.git_dir,
        &[
            "log",
            &format!("-L{0},{0}:{1}", fx::FORGE_LINE, fx::FORGE_PATH),
            "--format=%x00%H",
            &main,
        ],
    );
    assert!(raw.contains(&format!("+x\0{target}\n")), "{raw}");
    assert!(!raw.contains("Binary files"));

    let w = HistoryWalker::new(&f.git_dir, limits());
    let lh = w
        .line_history(
            &oid(&main),
            fx::FORGE_PATH.as_bytes(),
            fx::FORGE_LINE,
            fx::FORGE_LINE,
        )
        .unwrap();
    let ids: Vec<&str> = lh.iter().map(|r| r.commit.as_str()).collect();
    assert_eq!(ids, vec![f.id("c18")]);
    assert!(lh.iter().all(|r| !r.ranges.is_empty()));

    // `commits` and `changed_paths` take the caller's reachable set and
    // refuse any id outside it, before any spawn.
    let rec = Arc::new(Recorder::default());
    let w = HistoryWalker::new(&f.git_dir, limits()).with_hook(rec.clone());
    let reach = w.enumerate(&[oid(&main)]).unwrap().into_parts().1;
    let before = rec.count.load(Ordering::SeqCst);
    for outside in [target, f.id("hidden")] {
        let ids = [oid(f.id("c3")), oid(outside)];
        assert_eq!(w.commits(&ids, &reach).unwrap_err(), HistoryError::Refused);
        assert_eq!(
            w.changed_paths(&ids, &reach, None).unwrap_err(),
            HistoryError::Refused
        );
    }
    assert_eq!(rec.count.load(Ordering::SeqCst), before);
    assert!(
        w.commits(&[oid(f.id("c3"))], &reach).unwrap()[0]
            .1
            .is_some()
    );

    // Second layer: a well-framed record whose id the walk from the tip
    // did not reach (here from a git that answers `log` with one) makes
    // the whole answer history_unavailable.
    let fd = tempfile::tempdir().unwrap();
    let (fake, _) = fake_git(
        fd.path(),
        &format!(
            "for a in \"$@\"; do if [ \"$a\" = log ]; then printf '\\000%s\\n\\ndiff --git a/f b/f\\n@@ -1 +1 @@\\n' {target}; exit 0; fi; done\nexec '{}' \"$@\"",
            git_binary().display()
        ),
    );
    let w = HistoryWalker::new(&f.git_dir, limits()).with_git_binary(&fake);
    assert_eq!(
        w.line_history(
            &oid(&main),
            fx::FORGE_PATH.as_bytes(),
            fx::FORGE_LINE,
            fx::FORGE_LINE
        )
        .unwrap_err(),
        HistoryError::Unavailable
    );
}

#[test]
fn history_usable_deadline_equals_absent() {
    // M2: a merge-base walk from a real hidden commit takes time where the
    // empty-tree stand-in for an absent id answers at once. A deadline in
    // `usable`'s merge-base must answer as an absent id does, not with a
    // distinct error. The fake git hangs on any merge-base whose candidate
    // is not the empty tree.
    let d = tempfile::tempdir().unwrap();
    let f = build(&d.path().join("r"), Hidden::Base);
    let empty = lanternfish_core::git::history::empty_tree(HashAlgo::Sha1);
    let (fake, _) = fake_git(
        d.path(),
        &format!(
            "case \" $* \" in *\" merge-base \"*) case \" $* \" in *\" {empty} \"*) ;; *) exec sleep 30 ;; esac ;; esac\nexec '{}' \"$@\"",
            git_binary().display()
        ),
    );
    let tips = [oid(&f.main), oid(&f.v1)];
    let ask = |id: &str| {
        let w = HistoryWalker::new(&f.git_dir, Limits::new(Duration::from_secs(3), GIB))
            .with_git_binary(&fake);
        let t = Instant::now();
        let r = w.usable(id, &tips);
        assert!(t.elapsed() < Duration::from_secs(20));
        r
    };
    let absent = ask("0123456789abcdef0123456789abcdef01234567");
    assert_eq!(absent, Ok(false));
    assert_eq!(ask(f.id("hidden")), absent);
    assert_eq!(ask("not-an-id"), absent);
}

/// A history command that runs out of memory is a budget, not a broken
/// mirror; and it has a memory limit.
#[cfg(target_os = "linux")]
#[test]
fn history_commands_have_a_memory_limit_and_say_when_it_is_reached() {
    let d = tempfile::tempdir().unwrap();
    let f = build(&d.path().join("r"), Hidden::Base);
    let log = d.path().join("limits");
    let (fake, _) = fake_git(
        d.path(),
        &format!(
            "case \" $* \" in *\" cat-file \"*) sleep 0.5; ulimit -H -d >> '{}'; \
             echo 'fatal: Out of memory, malloc failed' >&2; exit 128 ;; esac\n\
             exec '{}' \"$@\"",
            log.display(),
            git_binary().display()
        ),
    );
    let w = HistoryWalker::new(&f.git_dir, Limits::new(Duration::from_secs(60), GIB))
        .with_git_binary(&fake);
    let r = w.usable(&f.main, &[oid(&f.main)]);
    assert_eq!(r, Err(HistoryError::OutputCap));
    let limit = lanternfish_core::git::child::ChildLimits::REQUEST.memory >> 10;
    let seen = std::fs::read_to_string(&log).unwrap();
    assert_eq!(seen.trim(), limit.to_string());
}

/// A git that appends its stderr to `log` and is otherwise the real one.
fn stderr_tee_git(dir: &Path, log: &Path) -> PathBuf {
    fake_git(
        dir,
        &format!(
            "exec '{}' \"$@\" 2>>'{}'",
            git_binary().display(),
            log.display()
        ),
    )
    .0
}

#[test]
fn history_hidden_config_has_teeth() {
    // L2 (and L1): each repository setting of `Hidden::HiddenConfig`
    // changes plain git's output against the value history pins.
    let d = tempfile::tempdir().unwrap();
    let f = build(d.path(), Hidden::HiddenConfig);
    let main = f.main.as_str();
    let root = f.id("root");
    let signed = f.id("signed");
    let c25 = f.id("c25");
    let ly = format!("-L1,8:{}", fx::INDENT_PATH);
    let lx = format!("-L1,6:{}", fx::ALG_PATH);
    let cases: Vec<(&str, Vec<&str>)> = vec![
        (
            "blame.showRoot=false",
            vec!["blame", "--porcelain", main, "--", "docs/ünï.txt"],
        ),
        (
            "diff.algorithm=myers",
            vec!["blame", "--porcelain", main, "--", fx::ALG_PATH],
        ),
        (
            "diff.indentHeuristic=true",
            vec!["blame", "--porcelain", main, "--", fx::INDENT_PATH],
        ),
        ("log.showRoot=true", vec!["log", "-p", "--format=%H", root]),
        ("color.ui=never", vec!["log", &ly, "--format=%H", main]),
        (
            "i18n.logOutputEncoding=UTF-8",
            vec!["log", "-1", "--format=%an", signed],
        ),
        (
            "core.attributesFile=/dev/null",
            vec!["log", &lx, "--format=%H", main],
        ),
        ("core.warnAmbiguousRefs=false", vec!["ls-tree", main]),
        (
            "core.bigFileThreshold=512m",
            vec![
                "log",
                "-1",
                "-p",
                "--format=%H",
                c25,
                "--",
                "secret/key.pem",
            ],
        ),
    ];
    for (pin, args) in cases {
        let open = plain_git(&f.git_dir, &args);
        let mut pinned = vec!["-c", pin];
        pinned.extend(&args);
        let closed = plain_git(&f.git_dir, &pinned);
        assert_ne!(open, closed, "{pin} has no teeth");
        assert!(
            fixed_config(HashAlgo::Sha1).iter().any(|c| c == pin),
            "{pin} not pinned"
        );
    }
    // `--no-textconv` on blame: the attributes file's driver would upcase.
    let open = plain_git(&f.git_dir, &["blame", main, "--", "README.md"]);
    let closed = plain_git(
        &f.git_dir,
        &["blame", "--no-textconv", main, "--", "README.md"],
    );
    assert!(open.contains("HELLO"), "{open}");
    assert!(!closed.contains("HELLO"), "{closed}");
}

#[test]
fn history_ambiguous_ref_warns_nothing() {
    // L1: a hidden ref named like main's full hex id makes git warn on
    // stderr whenever main's id is a revision argument. With the walker's
    // pin, a git whose stderr is all captured writes nothing about it,
    // and nothing reaches the operator log.
    let d = tempfile::tempdir().unwrap();
    let f = build(&d.path().join("r"), Hidden::HiddenConfig);
    let teeth = plain_git(
        &f.git_dir,
        &["blame", "--porcelain", &f.main, "--", "README.md"],
    );
    assert!(teeth.contains("is ambiguous"), "{teeth}");
    let log = d.path().join("stderr.log");
    let git = stderr_tee_git(d.path(), &log);
    let logged = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = logged.clone();
    let w = HistoryWalker::new(&f.git_dir, limits())
        .with_git_binary(&git)
        .with_diag(Arc::new(move |m: &str| {
            sink.lock().unwrap().push(m.to_owned())
        }));
    let ids = probe_ids(&[&f]);
    let t = transcript(&w, &f, &ids);
    assert!(t.contains("Ok("));
    let err = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(!err.contains("ambiguous"), "{err}");
    let diag = logged.lock().unwrap().join("\n");
    assert!(!diag.contains("ambiguous"), "{diag}");
}

#[test]
fn history_info_attributes_is_refused() {
    // L2: `info/attributes` is read whatever `-c` says; its `-diff` makes
    // line history binary (a silently empty answer). A mirror with a
    // non-empty one is history_unavailable for every entry point; an
    // empty one is harmless.
    let d = tempfile::tempdir().unwrap();
    let f = build(d.path(), Hidden::Base);
    let main = oid(&f.main);
    let attrs = f.git_dir.join("info").join("attributes");
    std::fs::create_dir_all(attrs.parent().unwrap()).unwrap();
    std::fs::write(&attrs, "* -diff\n").unwrap();
    let teeth = plain_git(
        &f.git_dir,
        &["log", "-L1,2:src/b.rs", "--format=%H", &f.main],
    );
    assert!(teeth.contains("Binary files"), "{teeth}");
    let w = HistoryWalker::new(&f.git_dir, limits());
    let u = Err(HistoryError::Unavailable);
    assert_eq!(w.enumerate(std::slice::from_ref(&main)).map(|_| ()), u);
    assert_eq!(w.line_history(&main, b"src/b.rs", 1, 2).map(|_| ()), u);
    assert_eq!(w.blame(&main, b"src/b.rs", None).map(|_| ()), u);
    assert_eq!(
        w.usable(f.id("c3"), std::slice::from_ref(&main))
            .map(|_| ()),
        u
    );
    std::fs::write(&attrs, "").unwrap();
    let w = HistoryWalker::new(&f.git_dir, limits());
    assert_eq!(w.line_history(&main, b"src/b.rs", 1, 2).unwrap().len(), 1);
}

/// The loose object file of `id`.
fn loose(git_dir: &Path, id: &str) -> PathBuf {
    git_dir.join("objects").join(&id[..2]).join(&id[2..])
}

#[test]
fn history_damaged_mirror_is_unavailable() {
    // L3: a missing object or a broken pack in a mirror that is there is
    // history_unavailable (git exits non-zero while the mirror exists;
    // stderr is never parsed); a mirror that is gone stays transient.
    let d = tempfile::tempdir().unwrap();
    let f = build(&d.path().join("r"), Hidden::Base);
    let main = oid(&f.main);
    let w = HistoryWalker::new(&f.git_dir, limits());
    let walk = w.enumerate(std::slice::from_ref(&main)).unwrap();
    let c3 = oid(f.id("c3"));
    let tree3 = w
        .commits(std::slice::from_ref(&c3), walk.reachable())
        .unwrap()[0]
        .1
        .as_ref()
        .unwrap()
        .tree
        .clone();

    // A commit object missing in the middle of the walk.
    let a = d.path().join("a.git");
    fx::copy_repo(&f.git_dir, &a).unwrap();
    std::fs::remove_file(loose(&a, f.id("c20"))).unwrap();
    let w = HistoryWalker::new(&a, limits());
    assert_eq!(
        w.enumerate(std::slice::from_ref(&main)).unwrap_err(),
        HistoryError::Unavailable
    );
    assert_eq!(
        w.line_history(&main, b"src/b.rs", 1, 2).unwrap_err(),
        HistoryError::Unavailable
    );

    // A tree object missing under a reachable commit.
    let b = d.path().join("b.git");
    fx::copy_repo(&f.git_dir, &b).unwrap();
    std::fs::remove_file(loose(&b, tree3.as_str())).unwrap();
    let w = HistoryWalker::new(&b, limits());
    // The set is this walker's own walk of b.git (L-a: a set from another
    // mirror is refused); the walk reads commits only, so it succeeds.
    let walk = w.enumerate(std::slice::from_ref(&main)).unwrap();
    assert_eq!(
        w.changed_paths(std::slice::from_ref(&c3), walk.reachable(), None)
            .unwrap_err(),
        HistoryError::Unavailable
    );
    assert_eq!(
        w.blame(&c3, b"src/a.rs", None).unwrap_err(),
        HistoryError::Unavailable
    );

    // A broken pack: everything packed, then the pack truncated.
    let c = d.path().join("c.git");
    fx::copy_repo(&f.git_dir, &c).unwrap();
    let ok = Command::new(git_binary())
        .arg("--git-dir")
        .arg(&c)
        .args(["repack", "-a", "-d", "-q"])
        .status()
        .unwrap();
    assert!(ok.success());
    let pack = std::fs::read_dir(c.join("objects/pack"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "pack"))
        .unwrap();
    let len = std::fs::metadata(&pack).unwrap().len();
    let mut perm = std::fs::metadata(&pack).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    std::fs::set_permissions(&pack, perm).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&pack)
        .unwrap()
        .set_len(len / 2)
        .unwrap();
    let w = HistoryWalker::new(&c, limits());
    assert_eq!(
        w.enumerate(std::slice::from_ref(&main)).unwrap_err(),
        HistoryError::Unavailable
    );

    // Gone: transient.
    let w = HistoryWalker::new(d.path().join("gone.git"), limits());
    assert_eq!(
        w.enumerate(std::slice::from_ref(&main)).unwrap_err(),
        HistoryError::Transient
    );
}

#[test]
fn history_line_history_through_an_evil_merge() {
    // git 2.56.1 prints a merge whose result differs from every parent in
    // the range as a header with no patch; the framing must accept it (a
    // row without ranges), not fail the whole answer.
    let d = tempfile::tempdir().unwrap();
    let wt = d.path().join("w");
    let g = |args: &[&str]| {
        let out = Command::new(git_binary())
            .current_dir(&wt)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@x")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@x")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    std::fs::create_dir_all(&wt).unwrap();
    let w = |s: &str| std::fs::write(wt.join("f.txt"), s).unwrap();
    g(&["init", "-q", "-b", "main"]);
    w("one\ntwo\nthree\n");
    g(&["add", "f.txt"]);
    g(&["commit", "-qm", "1"]);
    g(&["checkout", "-qb", "side"]);
    w("ONE-side\ntwo\nthree\n");
    g(&["commit", "-qam", "side"]);
    g(&["checkout", "-q", "main"]);
    w("ONE-main\ntwo\nthree\n");
    g(&["commit", "-qam", "main"]);
    g(&["merge", "-q", "side"]);
    w("EVIL\ntwo\nthree\n");
    g(&["add", "f.txt"]);
    g(&["commit", "-qm", "merge"]);
    let merge = g(&["rev-parse", "HEAD"]);
    let bare = d.path().join("r.git");
    g(&["clone", "-q", "--bare", ".", bare.to_str().unwrap()]);
    let walker = HistoryWalker::new(&bare, limits());
    let lh = walker.line_history(&oid(&merge), b"f.txt", 1, 1).unwrap();
    assert_eq!(lh[0].commit.as_str(), merge);
    assert!(lh[0].ranges.is_empty());
    assert!(lh.len() >= 3 && lh[1..].iter().all(|r| !r.ranges.is_empty()));
}

#[test]
fn history_reachable_is_bound_to_its_walk() {
    // L-a: a reachable set is the walk of one walker over one mirror. Passed
    // to another walker (another mirror, or the same mirror) it is refused
    // before any spawn.
    let d = tempfile::tempdir().unwrap();
    let f = build(&d.path().join("a"), Hidden::Base);
    let other = d.path().join("b.git");
    fx::copy_repo(&f.git_dir, &other).unwrap();
    let main = oid(&f.main);
    let wa = HistoryWalker::new(&f.git_dir, limits());
    let (keys, reach) = wa
        .enumerate(std::slice::from_ref(&main))
        .unwrap()
        .into_parts();
    let ids: Vec<Oid> = keys.iter().map(|k| k.id.clone()).collect();
    for dir in [other.clone(), f.git_dir.clone()] {
        let rec = Arc::new(Recorder::default());
        let wb = HistoryWalker::new(&dir, limits()).with_hook(rec.clone());
        assert_eq!(wb.commits(&ids, &reach).unwrap_err(), HistoryError::Refused);
        assert_eq!(
            wb.changed_paths(&ids, &reach, None).unwrap_err(),
            HistoryError::Refused
        );
        assert_eq!(rec.count.load(Ordering::SeqCst), 0, "{dir:?}");
    }
    // Its own walker accepts it; an empty set from another walker is
    // refused too.
    assert_eq!(wa.commits(&ids, &reach).unwrap().len(), ids.len());
    let empty = HistoryWalker::new(&other, limits()).enumerate(&[]).unwrap();
    assert_eq!(
        wa.commits(&[], empty.reachable()).unwrap_err(),
        HistoryError::Refused
    );
    // The same walker, after its mirror was replaced (the two-rename
    // re-creation): transient, never an answer from the old walk's set.
    std::fs::rename(&f.git_dir, d.path().join("old.git")).unwrap();
    fx::copy_repo(&other, &f.git_dir).unwrap();
    assert_eq!(
        wa.commits(&ids, &reach).unwrap_err(),
        HistoryError::Transient
    );
}

/// A small bare repository built with porcelain in a work tree under `d`
/// (fixed identities and dates): `steps` are (path, bytes, message), one
/// commit each. Returns the bare mirror and the commit ids in order.
fn small_repo(d: &Path, steps: &[(&str, Vec<u8>, &str)]) -> (PathBuf, Vec<String>) {
    let wt = d.join("w");
    std::fs::create_dir_all(&wt).unwrap();
    let g = |args: &[&str]| {
        let out = Command::new(git_binary())
            .current_dir(&wt)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@x")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@x")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    g(&["init", "-q", "-b", "main"]);
    let mut ids = Vec::new();
    for (path, bytes, msg) in steps {
        std::fs::write(wt.join(path), bytes).unwrap();
        g(&["add", path]);
        g(&["commit", "-qm", msg]);
        ids.push(g(&["rev-parse", "HEAD"]));
    }
    let bare = d.join("r.git");
    g(&["clone", "-q", "--bare", ".", bare.to_str().unwrap()]);
    (bare, ids)
}

#[test]
fn history_line_history_nul_in_function_context() {
    // L-b: `log -L`'s hunk header carries the function-context line. A NUL
    // in such a line past byte 8000 (git still calls the file text) must
    // not make the whole answer history_unavailable: content cannot deny
    // line history. The NUL is accepted only after the closing ` @@`.
    let d = tempfile::tempdir().unwrap();
    let pad: Vec<u8> = (0..900)
        .flat_map(|i| format!("  pad {i:04}\n").into_bytes())
        .collect();
    let file = |body4: &str| {
        let mut v = pad.clone();
        v.extend_from_slice(b"fn ctx\0 after the nul\n");
        for i in 0..6 {
            if i == 4 {
                v.extend_from_slice(format!("  {body4}\n").as_bytes());
            } else {
                v.extend_from_slice(format!("  body {i}\n").as_bytes());
            }
        }
        v
    };
    assert!(pad.len() > 8000);
    let (bare, ids) = small_repo(
        d.path(),
        &[
            ("f.txt", file("body 4"), "one"),
            ("f.txt", file("BODY 4"), "two"),
        ],
    );
    let line = 900 + 1 + 5;
    // Teeth: plain git puts the NUL in the hunk header.
    let raw = plain_git(
        &bare,
        &[
            "log",
            &format!("-L{line},{line}:f.txt"),
            "--format=%x00%H",
            &ids[1],
        ],
    );
    assert!(
        raw.lines()
            .any(|l| l.starts_with("@@ -") && l.contains("ctx\0")),
        "{raw:?}"
    );
    let w = HistoryWalker::new(&bare, limits());
    let lh = w.line_history(&oid(&ids[1]), b"f.txt", line, line).unwrap();
    let got: Vec<&str> = lh.iter().map(|r| r.commit.as_str()).collect();
    assert_eq!(got, vec![ids[1].as_str(), ids[0].as_str()]);
    assert!(lh.iter().all(|r| r.ranges.len() == 1));
}

#[test]
fn history_config_includes_are_refused() {
    // L-c: `includeIf.onbranch:` picks config by the branch `HEAD` names
    // (and `HEAD` may be hidden), so it can set keys the walker does not
    // pin. A mirror whose config includes anything (`include.*` can pull
    // in a file that has one) is history_unavailable at the probe, before
    // any walk.
    let d = tempfile::tempdir().unwrap();
    let extra = d.path().join("extra.cfg");
    std::fs::write(&extra, "[core]\n\tbigFileThreshold = 1\n").unwrap();
    let nested = d.path().join("nested.cfg");
    std::fs::write(
        &nested,
        format!(
            "[includeIf \"onbranch:main\"]\n\tpath = {}\n",
            extra.display()
        ),
    )
    .unwrap();
    for (case, key, value) in [
        ("onbranch", "includeIf.onbranch:main.path", &extra),
        ("onBranch", "includeIf.onBranch:main.path", &extra),
        ("include", "include.path", &nested),
    ] {
        let f = build(&d.path().join(case), Hidden::Base);
        let set = Command::new(git_binary())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("--git-dir")
            .arg(&f.git_dir)
            .args(["config", key])
            .arg(value)
            .status()
            .unwrap();
        assert!(set.success());
        let head = plain_git(&f.git_dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        assert!(head.is_empty(), "{head}");
        if case != "onBranch" {
            // Teeth: plain git reads the included key.
            let v = plain_git(&f.git_dir, &["config", "core.bigFileThreshold"]);
            assert_eq!(v.trim(), "1", "{case}");
        }
        let rec = Arc::new(Recorder::default());
        let w = HistoryWalker::new(&f.git_dir, limits()).with_hook(rec.clone());
        let main = oid(&f.main);
        let u = Err(HistoryError::Unavailable);
        assert_eq!(
            w.enumerate(std::slice::from_ref(&main)).map(|_| ()),
            u,
            "{case}"
        );
        assert_eq!(w.blame(&main, b"src/b.rs", None).map(|_| ()), u);
        assert_eq!(w.line_history(&main, b"src/b.rs", 1, 2).map(|_| ()), u);
        assert_eq!(w.file_history(&main, b"src/b.rs").map(|_| ()), u);
        assert_eq!(
            w.usable(f.id("c3"), std::slice::from_ref(&main))
                .map(|_| ()),
            u
        );
        // No walk ran: only the probe's spawns.
        let calls = rec.calls.lock().unwrap();
        assert!(
            calls
                .iter()
                .all(|(a, _)| a[0] == "rev-parse" || a[0] == "config"),
            "{calls:?}"
        );
    }
}

#[test]
fn history_never_fetches_lazily() {
    // L-c: a promisor mirror with a missing object would fetch it from its
    // promisor remote. Every history spawn has `GIT_NO_LAZY_FETCH=1`, so no
    // connection is ever made (here: a git:// remote on a local listener
    // that counts connections) and the mirror is never written.
    use std::net::TcpListener;
    let d = tempfile::tempdir().unwrap();
    let f = build(&d.path().join("r"), Hidden::Base);
    // Every connection is counted and closed at once, so a git that does
    // connect fails fast instead of waiting for an answer.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let conns = Arc::new(AtomicUsize::new(0));
    let seen = conns.clone();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(s);
        }
    });
    for (k, v) in [
        ("core.repositoryformatversion", "1".to_owned()),
        ("extensions.partialClone", "origin".to_owned()),
        ("remote.origin.url", format!("git://127.0.0.1:{port}/r.git")),
        ("remote.origin.promisor", "true".to_owned()),
        ("remote.origin.partialclonefilter", "blob:none".to_owned()),
    ] {
        let st = Command::new(git_binary())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("--git-dir")
            .arg(&f.git_dir)
            .args(["config", k, &v])
            .status()
            .unwrap();
        assert!(st.success());
    }
    // The blob of src/b.rs at main goes missing.
    let blob = plain_git(&f.git_dir, &["rev-parse", &format!("{}:src/b.rs", f.main)]);
    std::fs::remove_file(loose(&f.git_dir, blob.trim())).unwrap();
    // Teeth: hardened git without the variable tries the remote.
    let out = lanternfish_core::git::git_cmd(&f.git_dir)
        .args(["cat-file", "-p", blob.trim()])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        conns.load(Ordering::SeqCst) >= 1,
        "plain git did not try the promisor"
    );
    conns.store(0, Ordering::SeqCst);
    let w = HistoryWalker::new(&f.git_dir, limits());
    let main = oid(&f.main);
    assert_eq!(
        w.blame(&main, b"src/b.rs", None).unwrap_err(),
        HistoryError::Unavailable
    );
    assert_eq!(
        w.line_history(&main, b"src/b.rs", 1, 2).unwrap_err(),
        HistoryError::Unavailable
    );
    assert_eq!(
        conns.load(Ordering::SeqCst),
        0,
        "the walker contacted the promisor"
    );
}

#[test]
fn history_blame_and_line_history_are_bounded() {
    // L-d: blame and line history check their ids against the tip with one
    // bounded ancestry check, not a full enumeration of the tip's history
    // per call. Under an output cap the enumeration does not fit (51
    // commits with times and parents), both still answer, and no
    // `rev-list --timestamp` runs.
    let d = tempfile::tempdir().unwrap();
    let f = build(d.path(), Hidden::Base);
    let main = oid(&f.main);
    let full = HistoryWalker::new(&f.git_dir, limits());
    let want_blame = full.blame(&main, b"lit/a", None).unwrap();
    let want_lh = full.line_history(&main, b"lit/a", 1, 1).unwrap();
    let rec = Arc::new(Recorder::default());
    let w = HistoryWalker::new(&f.git_dir, Limits::new(Duration::from_secs(120), 1500))
        .with_hook(rec.clone());
    assert_eq!(
        w.enumerate(std::slice::from_ref(&main)).unwrap_err(),
        HistoryError::OutputCap
    );
    rec.calls.lock().unwrap().clear();
    assert_eq!(w.blame(&main, b"lit/a", None).unwrap(), want_blame);
    assert_eq!(w.line_history(&main, b"lit/a", 1, 1).unwrap(), want_lh);
    let calls = rec.calls.lock().unwrap();
    assert!(
        !calls
            .iter()
            .any(|(a, _)| a[0] == "rev-list" && a.iter().any(|x| x == "--timestamp")),
        "{calls:?}"
    );
}

#[test]
fn history_blame_forged_ids_are_refused() {
    // L-d keeps M1's guarantee for blame: whatever ids blame's output
    // names (a blamed commit, or a `previous` parent) must be ancestors of
    // the tip, else the whole answer is history_unavailable. A git that
    // answers `blame` with a hidden commit in either place shows it.
    let d = tempfile::tempdir().unwrap();
    let f = build(&d.path().join("r"), Hidden::Base);
    let hidden = f.id("hidden");
    let c3 = f.id("c3");
    let main = oid(&f.main);
    for (case, porcelain) in [
        (
            "blamed",
            format!("{hidden} 1 1 1\\nauthor x\\nfilename lit/a\\n\\ta changed\\n"),
        ),
        (
            "previous",
            format!(
                "{c3} 1 1 1\\nauthor x\\nprevious {hidden} lit/a\\nfilename lit/a\\n\\ta changed\\n"
            ),
        ),
    ] {
        let fd = tempfile::tempdir().unwrap();
        let (fake, _) = fake_git(
            fd.path(),
            &format!(
                "for a in \"$@\"; do if [ \"$a\" = blame ]; then printf '{porcelain}'; exit 0; fi; done\nexec '{}' \"$@\"",
                git_binary().display()
            ),
        );
        let w = HistoryWalker::new(&f.git_dir, limits()).with_git_binary(&fake);
        let r = w.blame(&main, b"lit/a", None);
        assert_eq!(r.map(|_| ()), Err(HistoryError::Unavailable), "{case}");
    }
}

/// L-d measurement, not a gate: `LF_HISTORY_BENCH_MIRROR` names a bare
/// mirror (dev data only), `LF_HISTORY_BENCH_PATH` a file at its `HEAD`
/// commit (`LF_HISTORY_BENCH_TIP`, full hex). Prints the time of one full
/// enumeration (what blame and line history each ran per call before
/// L-d) and of blame and line history as they are now.
#[test]
#[ignore = "measurement on a local mirror; run by hand"]
fn history_bench_bounded_checks() {
    let (Some(dir), Some(path), Some(tip)) = (
        std::env::var_os("LF_HISTORY_BENCH_MIRROR"),
        std::env::var("LF_HISTORY_BENCH_PATH").ok(),
        std::env::var("LF_HISTORY_BENCH_TIP").ok(),
    ) else {
        eprintln!("set LF_HISTORY_BENCH_MIRROR, _PATH and _TIP");
        return;
    };
    let tip = oid(&tip);
    let lim = || Limits::new(Duration::from_secs(600), 8 * GIB);
    let time = |label: &str, f: &dyn Fn() -> String| {
        let t = Instant::now();
        let r = f();
        eprintln!("{label}: {:?} ({r})", t.elapsed());
    };
    time("enumerate (the old per-call check)", &|| {
        let w = HistoryWalker::new(&dir, lim());
        format!(
            "{} commits",
            w.enumerate(std::slice::from_ref(&tip)).unwrap().len()
        )
    });
    time("blame, whole file", &|| {
        let w = HistoryWalker::new(&dir, lim());
        let b = w.blame(&tip, path.as_bytes(), None).unwrap();
        format!("{} lines, {} commits", b.lines.len(), b.commits.len())
    });
    time("blame, lines 1-50", &|| {
        let w = HistoryWalker::new(&dir, lim());
        let b = w.blame(&tip, path.as_bytes(), Some((1, 50))).unwrap();
        format!("{} lines, {} commits", b.lines.len(), b.commits.len())
    });
    time("line_history, lines 1-20", &|| {
        let w = HistoryWalker::new(&dir, lim());
        let r = w.line_history(&tip, path.as_bytes(), 1, 20).unwrap();
        format!("{} rows", r.len())
    });
}

/// What the walk over every parent adds to `log -L`, on the same mirror,
/// path and tip as [`history_bench_bounded_checks`] and the lines
/// `LF_HISTORY_BENCH_LINES` (`<start>,<end>`). Prints each git command's
/// time, from its spawn to the next one's (so with what the walker does on
/// its output), added up per kind.
#[test]
#[ignore = "measurement on a local mirror; run by hand"]
fn history_bench_line_walk() {
    #[derive(Default)]
    struct Clock(Mutex<Vec<(&'static str, Instant)>>);
    impl SpawnHook for Clock {
        fn before_spawn(&self, args: &[OsString], _: &[u8]) {
            let a = args_to_strings(args);
            let has = |f: &str| a.iter().any(|x| x == f);
            let kind = match a[0].as_str() {
                "log" => "log -L",
                "diff-tree" => "walk: diff-tree",
                "rev-list" if has("--parents") => "walk: rev-list",
                "rev-list" if has("--merges") || has("--count") => "merge-side check",
                _ => "other",
            };
            self.0.lock().unwrap().push((kind, Instant::now()));
        }
    }
    let var = |k: &str| std::env::var(format!("LF_HISTORY_BENCH_{k}")).ok();
    let (Some(dir), Some(path), Some(tip), Some(lines)) =
        (var("MIRROR"), var("PATH"), var("TIP"), var("LINES"))
    else {
        eprintln!("set LF_HISTORY_BENCH_MIRROR, _PATH, _TIP and _LINES");
        return;
    };
    let (s, e) = lines.split_once(',').unwrap();
    let clock = Arc::new(Clock::default());
    let w = HistoryWalker::new(&dir, Limits::new(Duration::from_secs(600), 64 << 20))
        .with_hook(clock.clone());
    let walk = w
        .line_walk(
            &oid(&tip),
            path.as_bytes(),
            s.parse().unwrap(),
            e.parse().unwrap(),
            50,
        )
        .unwrap();
    let end = Instant::now();
    let spawns = clock.0.lock().unwrap();
    let mut by: std::collections::BTreeMap<&str, (u32, Duration)> = Default::default();
    for (i, (kind, at)) in spawns.iter().enumerate() {
        let next = spawns.get(i + 1).map_or(end, |n| n.1);
        let k = by.entry(kind).or_default();
        k.0 += 1;
        k.1 += next - *at;
    }
    eprintln!("{} rows, sides {:?}", walk.len(), walk.merge_sides());
    for (kind, (n, t)) in by {
        eprintln!("{kind}: {n} spawns, {t:?}");
    }
}

#[test]
fn spilled_history_validates_records_and_mirror_before_metadata() {
    use lanternfish_core::git::history::spill::{SpilledRun, spill_bytes};
    use std::os::unix::fs::FileExt;
    for (algo, width) in [(HashAlgo::Sha1, 32), (HashAlgo::Sha256, 44)] {
        let dir = tempfile::tempdir().unwrap();
        let fx = fx::build(dir.path(), algo, Hidden::None).unwrap();
        let w = HistoryWalker::new(&fx.git_dir, limits());
        let enumeration = w.enumerate(&[oid(&fx.main)]).unwrap();
        let file = tempfile::tempfile().unwrap();
        let handle = file.try_clone().unwrap();
        let run = SpilledRun::write(file, &enumeration).unwrap();
        assert_eq!(
            spill_bytes(&enumeration),
            Some(enumeration.len() as u64 * width)
        );
        assert_eq!(
            handle.metadata().unwrap().len(),
            spill_bytes(&enumeration).unwrap()
        );
        let next = HistoryWalker::new(&fx.git_dir, limits());
        let (keys, reach) = run.read(&next, 1..4).unwrap();
        assert!(
            keys.iter()
                .zip(&enumeration.keys()[1..4])
                .all(|(a, b)| a.time == b.time)
        );
        let ids: Vec<_> = keys.into_iter().map(|k| k.id).collect();
        let expected: Vec<_> = enumeration.keys()[1..4]
            .iter()
            .map(|k| k.id.clone())
            .collect();
        assert_eq!(ids, expected);
        assert_eq!(reach.len(), 3);
        assert_eq!(next.commits(&ids, &reach).unwrap().len(), 3);
        let other = HistoryWalker::new(dir.path(), limits());
        assert_eq!(
            run.read(&other, 1..4).unwrap_err(),
            HistoryError::Unavailable
        );
        let mut byte = [0; 1];
        handle.read_exact_at(&mut byte, 14).unwrap();
        handle.write_all_at(&[byte[0] ^ 1], 14).unwrap();
        assert_eq!(
            run.read(&next, 1..4).unwrap_err(),
            HistoryError::Unavailable
        );
        handle.set_len(0).unwrap();
        assert_eq!(
            run.read(&next, 1..4).unwrap_err(),
            HistoryError::Unavailable
        );
    }
}

#[test]
fn spilled_line_ranges_keep_order_and_reject_damaged_records() {
    use std::os::unix::fs::FileExt;
    for (algo, key_bytes) in [(HashAlgo::Sha1, 32), (HashAlgo::Sha256, 44)] {
        let dir = tempfile::tempdir().unwrap();
        let fx = fx::build(dir.path(), algo, Hidden::None).unwrap();
        let w = HistoryWalker::new(&fx.git_dir, limits());
        let walk = w.line_walk(&oid(&fx.v1), b"src/a.rs", 2, 2, 1).unwrap();
        let expected = w.line_history(&oid(&fx.v1), b"src/a.rs", 2, 2).unwrap();
        assert_eq!(walk.first_page(), &expected[..1]);
        assert_eq!(expected.len(), 4);
        let bytes = expected
            .iter()
            .map(|r| key_bytes + 1 + 16 * r.ranges.len() as u64)
            .sum::<u64>();
        assert_eq!(walk.spill_bytes(), Some(bytes));
        let file = tempfile::tempfile().unwrap();
        let handle = file.try_clone().unwrap();
        let run = walk.spill(file).unwrap();
        assert_eq!(handle.metadata().unwrap().len(), bytes);
        let next = HistoryWalker::new(&fx.git_dir, limits());
        assert_eq!(run.read(&next, 1..4).unwrap(), expected[1..4]);
        let other = HistoryWalker::new(dir.path(), limits());
        assert_eq!(
            run.read(&other, 1..4).unwrap_err(),
            HistoryError::Unavailable
        );
        let mut byte = [0; 1];
        handle.read_exact_at(&mut byte, bytes - 1).unwrap();
        handle.write_all_at(&[byte[0] ^ 1], bytes - 1).unwrap();
        assert_eq!(
            run.read(&next, 3..4).unwrap_err(),
            HistoryError::Unavailable
        );
        handle.set_len(bytes - 1).unwrap();
        assert_eq!(
            run.read(&next, 0..1).unwrap_err(),
            HistoryError::Unavailable
        );
    }
}

#[test]
fn mixed_format_history_runs_share_one_file_and_keep_their_own_proof() {
    use lanternfish_core::git::history::spill::SpillArchive;
    use std::os::unix::fs::FileExt;
    let sha1 = tempfile::tempdir().unwrap();
    let sha256 = tempfile::tempdir().unwrap();
    let a = fx::build(sha1.path(), HashAlgo::Sha1, Hidden::None).unwrap();
    let b = fx::build(sha256.path(), HashAlgo::Sha256, Hidden::None).unwrap();
    let wa = HistoryWalker::new(&a.git_dir, limits());
    let wb = HistoryWalker::new(&b.git_dir, limits());
    let ea = wa.enumerate(&[oid(&a.main)]).unwrap();
    let eb = wb.enumerate(&[oid(&b.main)]).unwrap();
    let file = tempfile::tempfile().unwrap();
    let handle = file.try_clone().unwrap();
    let archive = Arc::new(SpillArchive::new(file).unwrap());
    let first = archive.append(0, &ea).unwrap();
    let second = archive.append(1, &eb).unwrap();
    let offset = (32 * ea.len()) as u64;
    assert_eq!(
        handle.metadata().unwrap().len(),
        offset + (44 * eb.len()) as u64
    );
    let mut repo = [0; 4];
    handle.read_exact_at(&mut repo, offset + 8).unwrap();
    assert_eq!(u32::from_be_bytes(repo), 1);
    assert_eq!(first.read(&wa, 0..1).unwrap().0[0].id, ea.keys()[0].id);
    assert_eq!(second.read(&wb, 0..1).unwrap().0[0].id, eb.keys()[0].id);
    assert_eq!(
        second.read(&wa, 0..1).unwrap_err(),
        HistoryError::Unavailable
    );
}

/// R123 re-read LOW-1: `AtMost` is an upper bound on what `log -L` misses,
/// so it counts an evil merge off the first-parent chain too. `side` has
/// `s1` (line 2 x to Z) and then `e`, a merge of a branch that touched only
/// `g` whose result sets line 2 to Y; `main`'s `m1` sets it to Y, and
/// merging `side` is file-TREESAME to `m1`, so the merge gate stays quiet.
/// `log -L` lists `m1` and the base: `s1` and `e` are both missing. The
/// count had skipped merges and said 1.
#[test]
fn merge_sides_counts_an_evil_merge_off_the_first_parent_chain() {
    let d = tempfile::tempdir().unwrap();
    let wt = d.path().join("w");
    let g = |args: &[&str]| {
        let out = Command::new(git_binary())
            .current_dir(&wt)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@x")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@x")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    std::fs::create_dir_all(&wt).unwrap();
    let w = |f: &str, s: &str| std::fs::write(wt.join(f), s).unwrap();
    g(&["init", "-q", "-b", "main"]);
    w("f", "a\nx\nc\n");
    w("g", "0\n");
    g(&["add", "."]);
    g(&["commit", "-qm", "base"]);
    g(&["branch", "other"]);
    g(&["checkout", "-qb", "side"]);
    w("f", "a\nZ\nc\n");
    g(&["commit", "-qam", "s1"]);
    g(&["checkout", "-q", "other"]);
    w("g", "1\n");
    g(&["commit", "-qam", "o1"]);
    g(&["checkout", "-q", "side"]);
    g(&["merge", "-q", "--no-ff", "--no-commit", "other"]);
    w("f", "a\nY\nc\n");
    g(&["add", "f"]);
    g(&["commit", "-qm", "e"]);
    g(&["checkout", "-q", "main"]);
    w("f", "a\nY\nc\n");
    g(&["commit", "-qam", "m1"]);
    g(&["merge", "-q", "--no-ff", "side", "-m", "merge side"]);
    let tip = g(&["rev-parse", "HEAD"]);
    let bare = d.path().join("r.git");
    g(&["clone", "-q", "--bare", ".", bare.to_str().unwrap()]);
    let walker = HistoryWalker::new(&bare, limits());
    let lh = walker.line_history(&oid(&tip), b"f", 2, 2).unwrap();
    // `log -L`'s two rows, m1 and the base, then the two it skipped.
    let subjects: Vec<String> = lh
        .iter()
        .map(|r| r.meta.as_ref().unwrap().subject())
        .collect();
    assert_eq!(subjects, ["m1", "base", "e", "s1"]);
    let sides = walker.merge_sides(&oid(&tip), b"f").unwrap();
    assert_eq!(sides, MergeSides::AtMost(2), "log -L skips s1 and e");
}
