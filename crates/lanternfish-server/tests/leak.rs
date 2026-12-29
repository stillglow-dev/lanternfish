//! Leak suite v1 (design §10, slice 4).
//!
//! A case is a set of hidden `(repo, ref)` pairs: pinned cases for the
//! known traps, plus seeded random subsets. For each case:
//!
//! - **A** is the full corpus under `RefSetVisibility`. The target principal
//!   sees exactly the visible pairs, as exact `repo@ref` rules, so the
//!   production allowlist path is what gets tested. Two other principals
//!   (`alice` sees everything, `eve` sees another random subset) call the
//!   same request just before the target, so the tree-verdict cache, the VB
//!   cache and the lease table are warmed by someone else first.
//! - **R** is an index of only the visible pairs, under `AllVisible`. This
//!   is the oracle: nothing in it can derive from a hidden ref.
//!
//! The assertions, for every tool (all eight) and
//! every response element (rows, paths, snippets, counts, `skipped[]`,
//! ordering, `complete`, error text, the concise and detailed text):
//!
//! 1. **Byte equality.** The target's response sequence on A equals R's,
//!    after replacing each snapshot token by its first-appearance index.
//!    Every call is also resumed with the token it returned, and every
//!    seventh call is made with `alice`'s token, which must answer exactly
//!    as a garbage token does on R. The search half runs under four budget
//!    configurations, so cut points, `complete` and `exact` are compared
//!    where they move.
//! 2. **Taint scan.** No string that belongs only to hidden refs appears in
//!    any A response unless the request itself contained it: hidden tips
//!    and root trees, hidden-only paths and hidden-only content lines.
//!    Every row that names a `(repo, ref)` names a visible one. This catches
//!    a wrong R, which equality alone cannot.
//!
//! 3. **Publishes between calls** (design §17.1). A and R serve from
//!    swappable sources. Every case publishes a private-only generation on
//!    A after a third of each pass (a new hidden repo and ref that sort
//!    first and renumber every id, a hidden ref moved, a hidden ref
//!    deleted) and reverts it after five sixths, so it is live for searches
//!    and file tools alike, while R does not change: the
//!    target's sequence, its single token included, must still equal R's.
//!    Two cases publish a visible change on both A and R; the target gets a
//!    new token, and its first token keeps answering from the old
//!    generation on both sides.
//!
//! 4. **Cursors** (`compare_revisions`, §17.5). Every cursor is followed
//!    to the last page on both sides; cursor tokens are normalized like
//!    snapshot tokens. alice's live cursor, replayed by the target, must
//!    answer as a garbage cursor does on R, and the first cursor of a pass
//!    is replayed after each publish (its lease's pin may have moved to a
//!    renumbered generation). `search_code`'s cursor (lane
//!    `search-cursor`, in the envelope) is followed for up to three next
//!    pages in canonical and ranked order, and alice's live cursor is
//!    replayed by the target on searches too. Pages of a byte-budget
//!    answer the caps cut (lane `ranked-cap`: `budget` with `also` and a
//!    cursor) are counted, and both budget-plus-cap configurations must
//!    produce some where alpha's `main` is visible. `list_tree`'s cursor (lane
//!    `list-tree-cursor`, `results.cursor`) is followed to the last page
//!    on both sides (the tight response caps cut the listings), alice's
//!    live listing cursor is replayed by the target, and the first listing
//!    cursor of a pass is replayed after each publish. The taint scan also covers hidden-only blob
//!    ids; content of a hidden tip that is an ancestor of a visible tip is
//!    visible history and is not tainted (its tip and tree ids still are).
//!
//! 5. **Live generations** (design `serving-incremental.md` §5.4). A
//!    serves through a [`CurrentSource`] over its own copy of an index
//!    directory, and the publishes are real `update`s followed by a
//!    refresh: a private-only update (a new hidden repo that renumbers
//!    every id, a hidden default branch moved, a hidden ref deleted) and
//!    its revert, with one token throughout; a visible ref deleted inside
//!    a repo that stays (on R too, a new token, the old one still
//!    answering); and a generation that *starts* as an overlay whose
//!    visible `release-1.0` is derived from alpha's hidden default branch
//!    with tombstones, so its exact VB (`gone`) is what keeps the hidden
//!    branch's content out of the target's candidates. A planted VB
//!    superset is caught by a brute-force VB check.
//!
//! The battery mixes visible, hidden and nonexistent targets with the §4
//! canonicalization bypass spellings in every argument slot. The corpus is
//! the synthetic fixtures plus two short-name shadows written into this
//! test's own copy of the alpha mirror (`refs/tags/feature-x` and
//! `refs/heads/v0.9`), so the §4.2 ambiguity rule is exercised with either
//! side hidden. Shared blobs are exercised in both directions: alpha's
//! `src/http_client.go` is vendored byte for byte by `vendorer`, and the
//! alpha / alpha-fork release refs share commits.
//!
//! `cargo test -p lanternfish-server --test leak -- --ignored` runs a larger
//! random sweep.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};

use lanternfish_core::fixtures;
use lanternfish_core::git::git_cmd;
use lanternfish_core::{Engine, EntryMode, GitRepo, Manifest, RefEntry};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::rank::{Order, ProfileSetting, RankConfig};
use lanternfish_server::snapshot::{
    CurrentSource, IndexSnapshot, Refresh, SnapshotSource, SpikeSnapshot, StaticSource,
    SwappableSource,
};
use lanternfish_server::tools;
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use lanternfish_server::zoekt_api;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use regex::RegexSetBuilder;
use roaring::RoaringBitmap;
use serde_json::{Value, json};

const TARGET: &str = "target";
const GARBAGE_TOKEN: &str = "lfs1.AAAAAAAAAAAAAAAAAAAAAA";
const GARBAGE_CURSOR: &str = "lfc1.AAAAAAAAAAAAAAAAAAAAAA";
/// Most cursor pages followed per call.
const MAX_PAGES: usize = 40;
/// Most `search_code` next pages followed per call (lane `search-cursor`):
/// the search battery is large, and three pages reach every cut kind.
const MAX_SEARCH_PAGES: usize = 3;

/// The cursor of an answer: `results.cursor`, or the envelope's own
/// (`search_code`, whose `results` is an array).
fn cursor_of(v: &Value) -> Option<String> {
    v["ok"]["results"]
        .get("cursor")
        .or_else(|| v["ok"].get("cursor"))
        .and_then(Value::as_str)
        .map(String::from)
}

// ------------------------------------------------------------------ corpus

/// One `(repo id, full ref name)` of the full manifest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Pair {
    repo: String,
    rf: String,
    commit: String,
    tree: String,
}

struct Corpus {
    manifest: Manifest,
    snap: Arc<dyn IndexSnapshot>,
    pairs: Vec<Pair>,
    /// UTF-8 paths of each pair's tree.
    paths: Vec<BTreeSet<String>>,
    /// Content lines (at least 10 bytes) of each pair's text blobs.
    lines: Vec<BTreeSet<String>>,
    /// Blob id of each pair's paths.
    blobs: Vec<BTreeMap<String, String>>,
    files: Vec<(&'static str, Value)>,
    searches: Vec<Value>,
    /// `ancestor[i][j]`: pair i's tip is an ancestor of (or equal to) pair
    /// j's, checked in j's mirror.
    ancestor: Vec<Vec<bool>>,
}

impl Corpus {
    /// Is hidden pair `i`'s tip reachable from some visible tip j, checked
    /// in j's mirror? That is exactly when `compare_revisions` on j's repo
    /// may diff it (§4.3: reachable from a visible tip of the repo asked),
    /// whatever repo pair i belongs to: alpha's hidden `v0.9` commit is in
    /// alpha-fork's history too.
    fn history_visible(&self, i: usize, visible: &[bool]) -> bool {
        (0..self.pairs.len()).any(|j| visible[j] && self.ancestor[i][j])
    }
}

/// Is `a` an ancestor of (or equal to) `b` in `mirror`? A commit the mirror
/// lacks is not.
fn is_ancestor(mirror: &Path, a: &str, b: &str) -> bool {
    let st = git_cmd(mirror)
        .args(["merge-base", "--is-ancestor", a, b])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    st.code() == Some(0)
}

/// Point `name` at `from`'s commit in this test's copy of the mirror and
/// add it to the manifest (a branch/tag short-name shadow, §4.2).
fn add_shadow(m: &mut Manifest, repo: &str, name: &str, from: &str) {
    let r = m.repos.iter_mut().find(|r| r.repo_id == repo).unwrap();
    let src = r.refs.iter().find(|x| x.name == from).unwrap().clone();
    let st = git_cmd(&r.mirror_path)
        .args(["update-ref", name, &src.commit])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(st.success(), "update-ref {name}");
    r.refs.push(RefEntry {
        name: name.to_string(),
        commit: src.commit,
        root_tree: src.root_tree,
    });
    r.refs.sort_by(|a, b| a.name.cmp(&b.name));
}

/// Run git in `dir` with `input` on stdin; its raw stdout.
fn git_raw(dir: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut c = git_cmd(dir);
    c.args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(args)
        .env("GIT_AUTHOR_DATE", "@1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "@1700000000 +0000")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut ch = c.spawn().unwrap();
    ch.stdin.take().unwrap().write_all(input).unwrap();
    let o = ch.wait_with_output().unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    o.stdout
}

fn git_line(dir: &Path, args: &[&str], input: &[u8]) -> String {
    String::from_utf8(git_raw(dir, args, input))
        .unwrap()
        .trim()
        .to_string()
}

/// The edge repo's second ref, `refs/heads/mix` (R114 review MEDIUM 2): a
/// child of `main` with a different mix of path-only files, so its stored
/// per-ref counts differ from `main`'s: no symlinks, a second binary.
/// It keeps `binary.bin` (the battery's path-only controls count
/// `binary` entries) and the file at a non-UTF-8 path.
fn add_edge_mix(m: &mut Manifest) {
    let r = m
        .repos
        .iter_mut()
        .find(|r| r.repo_id == "fixtures/edge")
        .unwrap();
    let main = r
        .refs
        .iter()
        .find(|x| x.name == "refs/heads/main")
        .unwrap()
        .clone();
    let dir = r.mirror_path.clone();
    let listing = git_raw(&dir, &["ls-tree", "-z", &main.root_tree], b"");
    let mut entries: Vec<&[u8]> = listing
        .split(|b| *b == 0)
        .filter(|e| !e.is_empty())
        .filter(|e| !e.starts_with(b"120000 "))
        .collect();
    assert_eq!(
        entries.len() + 2,
        listing.split(|b| *b == 0).filter(|e| !e.is_empty()).count()
    );
    let bin = git_line(
        &dir,
        &["hash-object", "-w", "--stdin"],
        b"MIX_BINARY_MARKER\n\0\x01\x02 second binary\n",
    );
    let extra = format!("100644 blob {bin}\tbinary2.bin");
    entries.push(extra.as_bytes());
    let mut input = Vec::new();
    for e in entries {
        input.extend_from_slice(e);
        input.push(0);
    }
    let tree = git_line(&dir, &["mktree", "-z"], &input);
    let commit = git_line(
        &dir,
        &["commit-tree", &tree, "-p", &main.commit, "-m", "edge: mix"],
        b"",
    );
    git_line(&dir, &["update-ref", "refs/heads/mix", &commit], b"");
    r.refs.push(RefEntry {
        name: "refs/heads/mix".to_string(),
        commit,
        root_tree: tree,
    });
    r.refs.sort_by(|a, b| a.name.cmp(&b.name));
}

fn open_snapshot(m: &Manifest, dir: &Path) -> Arc<dyn IndexSnapshot> {
    std::fs::create_dir_all(dir).unwrap();
    SpikeEngine::legacy_d2().index(m, dir).unwrap();
    Arc::new(SpikeSnapshot::open(m, dir, 1).unwrap())
}

fn corpus() -> &'static Corpus {
    static C: OnceLock<Corpus> = OnceLock::new();
    C.get_or_init(|| {
        let m = crate::web::cached::manifest("mirrors", |d| {
            let mut m = fixtures::build(d).unwrap();
            add_shadow(
                &mut m,
                "fixtures/alpha",
                "refs/tags/feature-x",
                "refs/heads/release-1.0",
            );
            add_shadow(
                &mut m,
                "fixtures/alpha",
                "refs/heads/v0.9",
                "refs/heads/main",
            );
            add_edge_mix(&mut m);
            m
        });
        let idx = crate::web::cached::index(&m);
        let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
        // The two edge refs' stored counts are known and differ, so a
        // count read from the wrong ref (or summed per repo) shows.
        let edge = snap.repo_by_id("fixtures/edge").unwrap();
        let counts = |rf: &str| {
            let id = snap.ref_by_name(edge, rf).unwrap();
            snap.ref_skip_counts(id).cloned().unwrap()
        };
        let (main, mix) = (counts("refs/heads/main"), counts("refs/heads/mix"));
        assert!(main.get("symlink") > Some(&0) && !mix.contains_key("symlink"));
        assert!(mix.get("binary") > main.get("binary"), "{main:?} {mix:?}");

        let mut pairs = Vec::new();
        let mut paths = Vec::new();
        let mut lines = Vec::new();
        let mut blobs = Vec::new();
        // The first two and three lines of every text blob (multi-line
        // where_else snippets).
        let mut snips: BTreeSet<String> = BTreeSet::new();
        for repo in &m.repos {
            let g = GitRepo::open(&repo.mirror_path).unwrap();
            let mut reader = g.blob_reader().unwrap();
            let mut cache: HashMap<String, Vec<String>> = HashMap::new();
            for rf in &repo.refs {
                pairs.push(Pair {
                    repo: repo.repo_id.clone(),
                    rf: rf.name.clone(),
                    commit: rf.commit.clone(),
                    tree: rf.root_tree.clone(),
                });
                let mut ps = BTreeSet::new();
                let mut ls = BTreeSet::new();
                let mut bs = BTreeMap::new();
                for e in g.ls_tree(&rf.root_tree).unwrap() {
                    let Some(p) = e.path_str() else { continue };
                    ps.insert(p.to_string());
                    bs.insert(p.to_string(), e.oid.clone());
                    if !matches!(e.mode, EntryMode::Regular | EntryMode::Executable)
                        || e.size.unwrap_or(u64::MAX) > 1 << 20
                    {
                        continue;
                    }
                    let text = cache.entry(e.oid.clone()).or_insert_with(|| {
                        let b = reader.read(&e.oid).unwrap().unwrap();
                        if let Ok(s) = std::str::from_utf8(&b)
                            && !s.contains('\0')
                        {
                            let ls: Vec<&str> = s.split('\n').collect();
                            for n in [2, 3] {
                                if ls.len() > n
                                    && ls[..n].iter().map(|l| l.len()).sum::<usize>() >= 12
                                {
                                    snips.insert(ls[..n].join("\n"));
                                }
                            }
                        }
                        match std::str::from_utf8(&b) {
                            Ok(s) if !s.contains('\0') => s
                                .split('\n')
                                .map(|l| l.trim_end_matches('\r').to_string())
                                .filter(|l| l.len() >= 10)
                                .collect(),
                            _ => Vec::new(),
                        }
                    });
                    ls.extend(text.iter().cloned());
                }
                paths.push(ps);
                lines.push(ls);
                blobs.push(bs);
            }
        }
        let mut files = file_battery(&m, &pairs, &paths);
        files.extend(where_battery(&pairs, &paths, &lines, &blobs, &snips));
        let searches = search_battery(&pairs, &lines);
        // One git process for every two refs: asked once for the binary.
        let (_, ancestor) = crate::web::cached::with_ids("ancestor", |_| {
            let row = |a: &Pair| {
                let of = |b: &Pair| {
                    let mirror = &m.repo(&b.repo).unwrap().mirror_path;
                    is_ancestor(mirror, &a.commit, &b.commit)
                };
                let row = pairs.iter().map(|b| if of(b) { '1' } else { '0' });
                row.collect()
            };
            pairs.iter().map(row).collect()
        });
        let ancestor = ancestor
            .iter()
            .map(|row| row.chars().map(|c| c == '1').collect())
            .collect();
        Corpus {
            ancestor,
            manifest: m,
            snap,
            pairs,
            paths,
            lines,
            blobs,
            files,
            searches,
        }
    })
}

// ----------------------------------------------------------------- battery

fn short(rf: &str) -> &str {
    rf.strip_prefix("refs/heads/")
        .or_else(|| rf.strip_prefix("refs/tags/"))
        .unwrap_or(rf)
}

/// Repo spellings: the real ids, shorthands, nonexistent ids and the §4.1
/// bypass spellings (none of which may resolve to anything but the exact id
/// or nothing at all).
fn repo_spellings(m: &Manifest) -> Vec<String> {
    let mut v: Vec<String> = m.repos.iter().map(|r| r.repo_id.clone()).collect();
    v.extend(
        [
            "fixtures/nope",
            "alpha",
            "alpha-fork",
            "vendorer",
            "fixtures/alpha/",
            "fixtures//alpha",
            "./fixtures/alpha",
            "/fixtures/alpha",
            "fixtures/./alpha",
            "fixtures/../fixtures/alpha",
            "fixtures/alpha.git",
            "fixtures/alpha-fork.git",
            "FIXTURES/alpha",
            "fixtures/Alpha",
            "fixtures%2Falpha",
            "fixtures/alpha ",
            " fixtures/vendorer",
            "fixtures/alpha\u{0}",
            "fixtures/alpha\n",
            "fixtures/alpha\u{200b}",
            "fixtures/\u{430}lpha",
            "fixtures/*",
            "fixtures/alpha*",
            "",
        ]
        .map(String::from),
    );
    v
}

/// Ref spellings for every short name in the corpus: the accepted forms
/// (§4.2) and the bypass forms (rejected, or naming a different object).
fn ref_spellings(pairs: &[Pair]) -> Vec<String> {
    let names: BTreeSet<&str> = pairs.iter().map(|p| short(&p.rf)).collect();
    let mut v = Vec::new();
    for x in names {
        for s in [
            x.to_string(),
            format!("refs/heads/{x}"),
            format!("refs/tags/{x}"),
            format!("heads/{x}"),
            format!("tags/{x}"),
            format!("refs/heads/{x}/"),
            format!("refs/heads//{x}"),
            format!("refs/heads/../heads/{x}"),
            format!("refs/heads/./{x}"),
            format!("{x}^{{}}"),
            format!("{x}~0"),
            format!("{x}@{{0}}"),
            format!("{x}.lock"),
            format!("refs/remotes/origin/{x}"),
            format!("origin/{x}"),
            format!("REFS/HEADS/{x}"),
            format!("refs/heads/{}", x.to_uppercase()),
            format!("{x} "),
            format!("{x}\u{0}"),
            format!("%72efs/heads/{x}"),
            format!("{x}\u{200b}"),
            format!("-{x}"),
        ] {
            v.push(s);
        }
    }
    v.extend(
        [
            "HEAD",
            "head",
            "refs/HEAD",
            "@",
            "refs/pull/1/head",
            "refs/changes/01/1/1",
            "refs/notes/commits",
            "refs/heads/*",
            "nope",
        ]
        .map(String::from),
    );
    // A tip given where a ref is expected.
    v.push(pairs[0].commit.clone());
    v
}

/// Paths: one per distinguishing class (on some refs and not others), the
/// common ones, path-only entries, and the §4.4 bypass spellings.
fn path_spellings(pairs: &[Pair], paths: &[BTreeSet<String>]) -> Vec<String> {
    let mut count: BTreeMap<&str, usize> = BTreeMap::new();
    for ps in paths {
        for p in ps {
            *count.entry(p.as_str()).or_insert(0) += 1;
        }
    }
    let n = pairs.len();
    // The rarest paths first, then a few that are everywhere.
    let mut rare: Vec<(&str, usize)> = count.iter().map(|(p, c)| (*p, *c)).collect();
    rare.sort_by_key(|(p, c)| (*c, *p));
    let mut v: Vec<String> = rare
        .iter()
        .filter(|(_, c)| *c < n)
        .take(10)
        .map(|(p, _)| p.to_string())
        .collect();
    v.extend(
        [
            "README.md",
            "src/main.go",
            "src/http_client.go",
            "src/feature_x.go",
            "binary.bin",
            "nope.txt",
            "src",
            "./README.md",
            "/README.md",
            "README.md/",
            "src//main.go",
            "src/./main.go",
            "src/../src/main.go",
            "SRC/main.go",
            "src\\main.go",
            "src/main.go\u{0}",
            "src/main.go ",
            "src/main.go\n",
            "src/main.go%00",
            "src/feature_x.go\u{200b}",
            "",
        ]
        .map(String::from),
    );
    let mut seen = BTreeSet::new();
    v.retain(|p| seen.insert(p.clone()));
    v
}

fn file_battery(
    m: &Manifest,
    pairs: &[Pair],
    paths: &[BTreeSet<String>],
) -> Vec<(&'static str, Value)> {
    let real_repos: Vec<String> = m.repos.iter().map(|r| r.repo_id.clone()).collect();
    let repos = repo_spellings(m);
    let refs = ref_spellings(pairs);
    let ps = path_spellings(pairs, paths);
    // compare_revisions first, so its cursors are taken while the private
    // generation is live and replayed across the revert.
    let mut out = compare_battery(m, pairs);

    // read_file and list_tree: every repo spelling with the default ref and
    // a few refs; every real repo with every ref spelling.
    for repo in &repos {
        for rf in [None, Some("HEAD"), Some("main"), Some("feature-x")] {
            // Every path spelling with the default ref and the shadowed
            // name; two with the others.
            let few = matches!(rf, Some("HEAD") | Some("main"));
            for p in ps
                .iter()
                .filter(|p| !few || *p == "README.md" || *p == "src/feature_x.go")
            {
                let mut a = json!({"repo": repo, "path": p, "limit": 5});
                if let Some(r) = rf {
                    a["ref"] = json!(r);
                }
                out.push(("read_file", a));
            }
            let mut a = json!({"repo": repo, "depth": 3});
            if let Some(r) = rf {
                a["ref"] = json!(r);
            }
            out.push(("list_tree", a));
        }
    }
    for repo in &real_repos {
        for rf in &refs {
            for p in ["README.md", "src/feature_x.go"] {
                out.push((
                    "read_file",
                    json!({"repo": repo, "ref": rf, "path": p, "offset": 2, "limit": 3}),
                ));
            }
            out.push(("list_tree", json!({"repo": repo, "ref": rf, "path": "src"})));
        }
        for dir in [
            "",
            "src",
            "vendor",
            "vendor/",
            "./src",
            "src/main.go",
            "nope",
        ] {
            out.push((
                "list_tree",
                json!({"repo": repo, "ref": "HEAD", "path": dir, "depth": 2}),
            ));
        }
    }

    // list_refs: every repo spelling; kinds and globs; every tip and root
    // tree, as full hex, uppercase and abbreviated.
    let mut commits: BTreeSet<String> = BTreeSet::new();
    for p in pairs {
        commits.insert(p.commit.clone());
        commits.insert(p.commit.to_uppercase());
        commits.insert(p.commit[..7].to_string());
        commits.insert(p.commit[..39].to_string());
        commits.insert(format!("{}^{{commit}}", p.commit));
        commits.insert(format!(" {}", p.commit));
        commits.insert(p.tree.clone());
    }
    commits.insert("0123456789abcdef0123456789abcdef01234567".into());
    commits.insert("a".repeat(64));
    for repo in &repos {
        out.push(("list_refs", json!({"repo": repo})));
        out.push(("list_refs", json!({"repo": repo, "kind": "tag"})));
        for g in [
            "refs/heads/feature-*",
            "refs/tags/*",
            "refs/*/feature-x",
            "refs/**",
            "!refs/heads/*",
            "feature-x",
            "refs/heads/../tags/*",
            "refs/remotes/*",
        ] {
            out.push(("list_refs", json!({"repo": repo, "glob": g})));
        }
    }
    for repo in &real_repos {
        for c in &commits {
            out.push(("list_refs", json!({"repo": repo, "contains_commit": c})));
        }
    }

    // list_repos (web UI v2): filters and cursors naming readable, hidden
    // and absent repos, around every boundary a hidden repo could move.
    for a in [
        json!({}),
        json!({"match": "alpha"}),
        json!({"match": "FORK"}),
        json!({"match": "nope"}),
        json!({"prefix": "fixtures/a"}),
        json!({"prefix": "fixtures/alpha-fork"}),
        json!({"host": "fixtures"}),
        json!({"host": "nope"}),
        json!({"after": "fixtures/alpha"}),
        json!({"after": "fixtures/alpha-fork"}),
        json!({"after": "fixtures/alpha-forj"}),
        json!({"after": "fixtures/edge"}),
        json!({"after": "fixtures/vendorer"}),
        json!({"limit": 1}),
        json!({"limit": 1, "after": "fixtures/alpha"}),
        json!({"limit": 2, "after": "fixtures/alpha"}),
        json!({"limit": 1, "after": "fixtures/alpha-fork"}),
        json!({"limit": 1, "match": "a", "after": "fixtures/alpha-forj"}),
        json!({"limit": 0}),
        json!({"host": "a/b"}),
    ] {
        out.push(("list_repos", a));
    }

    // glob: patterns (including bypass spellings) x scopes x ref lists x k.
    let scopes = [
        Value::Null,
        json!({"repos": ["fixtures/alpha"]}),
        json!({"repos": ["fixtures/alpha-fork", "fixtures/vendorer"]}),
        json!({"repos": ["fixtures/alpha/"]}),
    ];
    let ref_lists = ref_lists();
    for pattern in [
        "**",
        "**/*.go",
        "src/*",
        "vendor/**",
        "src/feature_x.go",
        "{README.md,go.mod}",
        "./src/*",
        "/src/*",
        "src//*",
        "src/../**",
        "SRC/**",
        "**/http_client.go",
    ] {
        for scope in &scopes {
            for refs in &ref_lists {
                for k in [Value::Null, json!(2)] {
                    let mut a = json!({"pattern": pattern});
                    if !scope.is_null() {
                        a["scope"] = scope.clone();
                    }
                    if !refs.is_null() {
                        a["refs"] = refs.clone();
                    }
                    if !k.is_null() {
                        a["k"] = k;
                    }
                    out.push(("glob", a));
                }
            }
        }
    }

    // explain_query: post-ACL numbers only.
    for q in [
        "healthHandler",
        "retries",
        "HttpClient",
        "FEATURE_X",
        "zzz_nowhere",
    ] {
        for refs in &ref_lists {
            let mut a = json!({"query": q});
            if !refs.is_null() {
                a["refs"] = refs.clone();
            }
            out.push(("explain_query", a.clone()));
            a["mode"] = json!("repo_counts");
            a["case_sensitive"] = json!(false);
            out.push(("explain_query", a));
        }
    }
    for s in [
        "case:yes retries or feature -repo:alpha$",
        "repo:fork HttpClient",
        "r:vendor file:vendor/ func",
        "file:feature_x x",
    ] {
        out.push((
            "explain_query",
            json!({"query": s, "syntax": "zoekt", "refs": ["refs/**"]}),
        ));
    }

    // Detailed text for a sample.
    for (tool, a) in out.clone().into_iter().step_by(41) {
        let mut a = a;
        a["response_format"] = json!("detailed");
        out.push((tool, a));
    }
    out
}

/// `compare_revisions` (S14): every tip of the corpus (visible, hidden,
/// another repo's, shared through a fork's history) as hex, upper-case hex
/// and short names, the annotated tag object, root trees, a random id and
/// bypass spellings, against each repo's default branch and each other;
/// with patches, globs and small `k` (the sequence follows cursors).
fn compare_battery(m: &Manifest, pairs: &[Pair]) -> Vec<(&'static str, Value)> {
    let mut revs: BTreeSet<String> = BTreeSet::new();
    for p in pairs {
        revs.insert(p.commit.clone());
        revs.insert(short(&p.rf).to_string());
    }
    let tag = {
        let alpha = m.repo("fixtures/alpha").unwrap();
        let out = git_cmd(&alpha.mirror_path)
            .args(["rev-parse", "refs/tags/v1.0"])
            .stderr(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let extra = [
        tag,
        pairs[0].tree.clone(),
        pairs[0].commit.to_uppercase(),
        "0123456789abcdef0123456789abcdef01234567".to_string(),
        pairs[0].commit[..12].to_string(),
        "HEAD".to_string(),
        "refs/heads/main".to_string(),
        "main~1".to_string(),
        "nope".to_string(),
    ];
    let mut out = Vec::new();
    let mut n = 0usize;
    for repo in [
        "fixtures/alpha",
        "fixtures/alpha-fork",
        "fixtures/vendorer",
        "fixtures/edge",
        "alpha",
        "fixtures/nope",
    ] {
        for b in revs.iter().chain(&extra) {
            for h in ["HEAD", "release-1.0"] {
                n += 1;
                let mut a = json!({"repo": repo, "base": b, "head": h});
                match n % 5 {
                    0 => a["patch"] = json!(true),
                    1 => a["k"] = json!(1),
                    2 => {
                        a["patch"] = json!(true);
                        a["k"] = json!(2);
                    }
                    3 => a["path_glob"] = json!("src/**"),
                    _ => {}
                }
                out.push(("compare_revisions", a.clone()));
                if n % 3 == 0 {
                    // The reverse direction.
                    a["base"] = json!(h);
                    a["head"] = json!(b);
                    out.push(("compare_revisions", a));
                }
            }
        }
    }
    out
}

/// `where_else` (S12b, S12c): blob ids of every kind (visible, hidden-only,
/// shared, tree, commit, random, other algorithm), file targets in every
/// spelling, snippets from visible and hidden-only content, exact and
/// near, under scopes, ref lists and k.
fn where_battery(
    pairs: &[Pair],
    paths: &[BTreeSet<String>],
    lines: &[BTreeSet<String>],
    blobs: &[BTreeMap<String, String>],
    snips: &BTreeSet<String>,
) -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for b in blobs {
        ids.extend(b.values().cloned());
    }
    let mut targets: Vec<Value> = ids.iter().step_by(2).map(|b| json!({"blob": b})).collect();
    for p in pairs {
        targets.push(json!({"blob": p.tree}));
        targets.push(json!({"blob": p.commit}));
    }
    targets.push(json!({"blob": ids.iter().next().unwrap().to_uppercase()}));
    targets.push(json!({"blob": "0123456789abcdef0123456789abcdef01234567"}));
    targets.push(json!({"blob": "a".repeat(64)}));
    targets.push(json!({"blob": &ids.iter().next().unwrap()[..12]}));
    for p in pairs.iter().step_by(2) {
        for path in ["src/http_client.go", "README.md", "src/feature_x.go", "src"] {
            targets.push(json!({"file": {"repo": p.repo, "ref": short(&p.rf), "path": path}}));
        }
    }
    for path in [
        "src/http_client.go",
        "README.md",
        "./src/main.go",
        "nope.go",
    ] {
        targets.push(json!({"file": {"repo": "fixtures/alpha", "path": path}}));
        targets.push(json!({"file": {"repo": "alpha-fork", "path": path}}));
    }
    // Path-only targets (symlinks, binaries, large files) when the corpus
    // has them.
    for (i, p) in pairs
        .iter()
        .enumerate()
        .filter(|(_, p)| p.repo == "fixtures/edge")
    {
        for path in paths[i].iter().take(12) {
            targets.push(json!({"file": {"repo": p.repo, "ref": p.rf, "path": path}}));
        }
    }
    let scopes = [
        Value::Null,
        json!({"repos": ["fixtures/vendorer", "fixtures/alpha-fork"]}),
        json!({"path": "src/**"}),
        json!({"repos": ["fixtures/alpha", "fixtures/nope"]}),
    ];
    let refs = [
        Value::Null,
        json!(["main"]),
        json!(["refs/tags/*", "feature-x"]),
    ];
    let mut rng = ChaCha8Rng::seed_from_u64(0x0e15_e1e5);
    let mut push = |target: Value, mode: Option<&str>, rng: &mut ChaCha8Rng| {
        let mut a = json!({"target": target});
        if let Some(m) = mode {
            a["mode"] = json!(m);
        }
        let sc = &scopes[rng.random_range(0..scopes.len())];
        if !sc.is_null() {
            a["scope"] = sc.clone();
        }
        let r = &refs[rng.random_range(0..refs.len())];
        if !r.is_null() {
            a["refs"] = r.clone();
        }
        if rng.random_bool(0.2) {
            a["k"] = json!(1);
        }
        out.push(("where_else", a));
    };
    for t in &targets {
        push(t.clone(), None, &mut rng);
        push(t.clone(), Some("near"), &mut rng);
    }
    // Snippets: rare lines (visible and hidden-only), multi-line heads.
    for l in rare_lines(pairs, lines) {
        push(json!({"snippet": l}), None, &mut rng);
    }
    for s in snips.iter().step_by(3) {
        push(json!({"snippet": s}), None, &mut rng);
    }
    // One line of every pair over every ref, outside the random draws, so
    // each view finds something whatever the corpus shape does to the
    // draws above (adding `edge@mix` moved them off `single_ref`'s ref).
    for ls in lines {
        if let Some(l) = ls.iter().find(|l| l.is_ascii() && l.len() < 200) {
            out.push((
                "where_else",
                json!({"target": {"snippet": l}, "refs": ["refs/**"]}),
            ));
        }
    }
    out
}

fn ref_lists() -> Vec<Value> {
    vec![
        Value::Null,
        json!([]),
        json!(["refs/**"]),
        json!(["feature-x"]),
        json!(["refs/tags/feature-x"]),
        json!(["heads/v0.9", "tags/v0.9"]),
        json!(["refs/heads/feature-*"]),
        json!(["!refs/tags/*"]),
        json!(["refs/*/feature-x"]),
        json!(["main", "nope"]),
        json!(["refs/heads/main/"]),
        json!(["trunk", "release-1.0"]),
    ]
}

/// Up to two literal lines per pair, the rarest across the corpus first
/// (so most are unique to one ref or one repo), plus the shared-blob
/// lines.
fn rare_lines(pairs: &[Pair], lines: &[BTreeSet<String>]) -> Vec<String> {
    let mut count: HashMap<&str, usize> = HashMap::new();
    for ls in lines {
        for l in ls {
            *count.entry(l.as_str()).or_insert(0) += 1;
        }
    }
    let mut out = BTreeSet::new();
    for (i, _) in pairs.iter().enumerate() {
        let mut mine: Vec<&String> = lines[i].iter().filter(|l| l.len() <= 80).collect();
        mine.sort_by_key(|l| (count[l.as_str()], l.as_str()));
        out.extend(mine.into_iter().take(2).cloned());
    }
    out.into_iter().collect()
}

fn search_battery(pairs: &[Pair], lines: &[BTreeSet<String>]) -> Vec<Value> {
    let mut out = Vec::new();
    // Rare lines: exhaustive over every ref, top-1 on default branches,
    // and repo_counts.
    for l in rare_lines(pairs, lines) {
        out.push(json!({"query": l, "refs": ["refs/**"], "k": null}));
        out.push(json!({"query": l, "k": 1}));
        out.push(json!({"query": l, "mode": "repo_counts", "refs": ["refs/**"]}));
    }
    let patterns: [(&str, bool, bool); 11] = [
        // R107: matches only the fixture's file at a non-UTF-8 path.
        ("NON_UTF8_PATH_MARKER", false, true),
        ("retries", false, false),
        ("feature", false, false),
        ("HttpClient", false, true),
        ("func", false, true),
        ("e", false, false),
        ("[a-z]+", true, false),
        ("package", false, true),
        ("Handler", false, true),
        ("main", false, false),
        ("release", false, false),
    ];
    let zoekt = [
        "case:yes Handler -test",
        "retries or feature",
        "repo:fork e",
        "r:vendor HttpClient",
        "-repo:alpha$ main",
        "repo:^fixtures/alpha$ func",
        "file:feature_x x",
        "file:vendor/ func",
        "lang:go err",
        "select:repo e",
        "select:file HttpClient",
        "branch:feature-x x",
        "case:yes package -(main or http)",
    ];
    let repos = [
        Value::Null,
        json!(["fixtures/alpha"]),
        json!(["fixtures/alpha-fork"]),
        json!(["fixtures/vendorer", "fixtures/edge"]),
        json!(["alpha-fork"]),
        json!(["fixtures/alpha/"]),
        json!(["fixtures/alpha", "fixtures/nope"]),
        json!([]),
    ];
    let paths = [
        Value::Null,
        json!("src/**"),
        json!("**/*.go"),
        json!("vendor/**"),
        json!("./src/**"),
        json!("{README.md,go.mod}"),
        // Path-only skips (LOW 1): binaries, large files, LFS, symlinks.
        json!("**"),
        json!("**/*.bin"),
    ];
    let modes: [(&str, Option<Value>); 7] = [
        ("matches", Some(json!(1))),
        ("matches", Some(json!(3))),
        ("matches", Some(Value::Null)),
        ("matches", None),
        ("files", Some(json!(1))),
        ("files", Some(json!(4))),
        ("repo_counts", None),
    ];
    let refs = ref_lists();
    let mut rng = ChaCha8Rng::seed_from_u64(0x0001_eac5_u64);
    // Every pattern and D8 string over every ref, exhaustively.
    for (p, re, cs) in patterns {
        out.push(
            json!({"query": p, "regex": re, "case_sensitive": cs, "refs": ["refs/**"], "k": null}),
        );
    }
    for s in zoekt {
        out.push(json!({"query": s, "syntax": "zoekt", "refs": ["refs/**"], "k": null}));
    }
    for (p, re, cs) in patterns {
        out.push(
            json!({"query": p, "regex": re, "case_sensitive": cs, "refs": ["refs/**"],
                        "k": null, "context": 3}),
        );
    }
    for _ in 0..300 {
        let mut a = if rng.random_bool(0.7) {
            let (p, re, cs) = patterns[rng.random_range(0..patterns.len())];
            json!({"query": p, "regex": re, "case_sensitive": cs})
        } else {
            json!({"query": zoekt[rng.random_range(0..zoekt.len())], "syntax": "zoekt"})
        };
        let (mode, k) = &modes[rng.random_range(0..modes.len())];
        a["mode"] = json!(mode);
        if let Some(k) = k {
            a["k"] = k.clone();
        }
        let r = &refs[rng.random_range(0..refs.len())];
        if !r.is_null() {
            a["refs"] = r.clone();
        }
        let mut scope = serde_json::Map::new();
        let rp = &repos[rng.random_range(0..repos.len())];
        if !rp.is_null() {
            scope.insert("repos".into(), rp.clone());
        }
        let p = &paths[rng.random_range(0..paths.len())];
        if !p.is_null() {
            scope.insert("path".into(), p.clone());
        }
        if !scope.is_empty() {
            a["scope"] = Value::Object(scope);
        }
        if *mode == "matches" && rng.random_bool(0.2) {
            a["lines_per_file"] = json!(1);
        }
        // per_repo_limit (S12a): hidden groups must take no slot and
        // count toward no cap.
        if *mode != "repo_counts" && rng.random_bool(0.3) {
            a["per_repo_limit"] = json!(rng.random_range(1..=2));
        }
        if rng.random_bool(0.05) {
            a["response_format"] = json!("detailed");
        }
        // Context (web-ui.md §16.2): lines of visible blobs only, cut by
        // the same budget; no extra draw, so the rest is unchanged.
        if *mode == "matches" && out.len() % 3 == 0 {
            a["context"] = json!(out.len() % 6);
        }
        // Match spans (lane `list-tree-cursor`): a function of the visible
        // lines and the query only; no extra draw.
        if *mode == "matches" && out.len() % 4 == 1 {
            a["spans"] = json!(true);
        }
        out.push(a);
    }
    // Spans over every ref of every pattern, so each view that finds a
    // line also marks one (lane `list-tree-cursor`); after the random
    // draws, which stay unchanged.
    for (p, re, cs) in patterns {
        out.push(
            json!({"query": p, "regex": re, "case_sensitive": cs, "refs": ["refs/**"],
                        "k": null, "spans": true}),
        );
    }
    out
}

// ------------------------------------------------------------------- cases

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::fixed())
}

fn core(snap: &Arc<dyn IndexSnapshot>, vis: Arc<dyn Visibility>, budgets: Budgets) -> Core {
    core_on(Arc::new(StaticSource::new(snap.clone())), vis, budgets)
}

fn core_on(src: Arc<dyn SnapshotSource>, vis: Arc<dyn Visibility>, budgets: Budgets) -> Core {
    core_in(src, vis, budgets, Order::Canonical)
}

/// [`core_on`] with `[serve.rank] default_order` set: under `Order::Rank`
/// every request that names no order, as the UI's do, is ranked (D83).
fn core_in(
    src: Arc<dyn SnapshotSource>,
    vis: Arc<dyn Visibility>,
    budgets: Budgets,
    default_order: Order,
) -> Core {
    Core::with_config(
        src,
        vis,
        clock(),
        CoreConfig {
            // Byte budgets only: a wall clock is nondeterministic (§8.2).
            budgets: budgets.without_wall_time(),
            // Ranked answers name their profile, which tells a caller
            // whether anything is hidden from them (D53's accepted
            // exposure): A's target is strict and R's caller would be
            // open. The suite forces strict so the ranked engine itself is
            // what is compared (ranking §7.3); `rank_surface.rs` tests the
            // resolution.
            rank: RankConfig {
                profile: ProfileSetting::Strict,
                default_order,
                ..RankConfig::default()
            },
            ..Default::default()
        },
    )
}

/// The ranked half of a pass (ranking §7.3): every third matches or files
/// request of the search battery with `order: "rank"`. Under strict, a
/// ranked answer must be a function of visible content only: scores, the
/// rows that fill the top k, the per-repo caps, the budget stop and its
/// `skipped[]` entries.
fn ranked_battery(searches: &[Value]) -> Vec<Value> {
    let out: Vec<Value> = searches
        .iter()
        .filter(|s| s["mode"] != "repo_counts")
        .step_by(3)
        .map(|s| {
            let mut a = s.clone();
            a["order"] = json!("rank");
            a
        })
        .collect();
    assert!(out.len() >= 60, "{}", out.len());
    out
}

fn budget_configs() -> [Budgets; 4] {
    [
        Budgets::default(),
        Budgets {
            verify_bytes_interactive: 2 << 10,
            verify_bytes_batch: 3 << 10,
            ..Budgets::default()
        },
        Budgets {
            verify_bytes_interactive: 300,
            verify_bytes_batch: 600,
            response_bytes: 1 << 10,
            // Cuts path-only listing part-way through the scope.
            listing_entries: 40,
            ..Budgets::default()
        },
        Budgets {
            verify_bytes_interactive: 40 << 10,
            verify_bytes_batch: 40 << 10,
            response_bytes: 3 << 10,
            ..Budgets::default()
        },
    ]
}

/// The budgets of the spans pass (lane `list-tree-cursor`): a line budget
/// that cuts most battery lines, so spans are clipped at the cut and
/// matches past it are left out. Only the searches that ask for spans run
/// under it ([`run_sequence`]).
fn spans_budgets() -> Budgets {
    Budgets {
        line_bytes: 16,
        ..Budgets::default()
    }
}

/// The `/api/search` calls of a pass (design §17.6): every exhaustive D8
/// string of the search battery, alone and with `MaxDocDisplayCount` 2.
fn api_battery(searches: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for s in searches {
        if s["syntax"] == "zoekt" && s["refs"] == json!(["refs/**"]) {
            out.push(json!({"Q": s["query"], "Opts": {}}));
            out.push(json!({"Q": s["query"], "Opts": {"MaxDocDisplayCount": 2}}));
            // O4: the same requests with disclosed partial results. A
            // budget stop stays the error-mode 422; a 200 carries the
            // `Lanternfish` block and `ShardsSkipped`, compared whole.
            for k in [0, 2] {
                out.push(json!({"Q": s["query"], "Opts": {
                    "MaxDocDisplayCount": k, "Lanternfish": {"Partial": "disclose"}}}));
            }
            // D47 item 2: Zoekt's context lines, read from the visible
            // group's own document (decoded below for the taint scan).
            out.push(json!({"Q": s["query"], "Opts": {"NumContextLines": 3}}));
        }
    }
    assert!(out.len() >= 20);
    out
}

/// `/api/search` through the in-process handler, with base64 lines
/// decoded and files as `repo`/`ref` rows, so the taint scan and the row
/// check see them.
fn call_api(core: &Core, who: &str, args: &Value) -> Value {
    let body = serde_json::to_vec(args).unwrap();
    let r = zoekt_api::api_search(core, &Principal::user(who), &body, CancelToken::new());
    let v: Value = serde_json::from_slice(&r.body).unwrap();
    let Some(files) = v["Result"]["Files"].as_array() else {
        return json!({"ok": {"status": r.status, "body": v}});
    };
    let rows: Vec<Value> = files
        .iter()
        .map(|f| {
            let lines: Vec<Value> = f["LineMatches"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| {
                    let mut row = json!([l["LineNumber"], b64_text(l["Line"].as_str().unwrap())]);
                    // Context lines (`NumContextLines`), decoded so the
                    // taint scan and the A-versus-R comparison see them.
                    for k in ["Before", "After"] {
                        if let Some(c) = l.get(k) {
                            row.as_array_mut()
                                .unwrap()
                                .push(json!(b64_text(c.as_str().unwrap())));
                        }
                    }
                    row
                })
                .collect();
            assert_eq!(f["Branches"].as_array().unwrap().len(), 1);
            json!({"repo": f["Repository"], "ref": f["Branches"][0], "path": f["FileName"],
                   "version": f["Version"], "lines": lines})
        })
        .collect();
    json!({"ok": {"status": r.status, "rows": rows, "file_count": v["Result"]["FileCount"],
                  "match_count": v["Result"]["MatchCount"],
                  "files_skipped": v["Result"]["FilesSkipped"],
                  "shards_skipped": v["Result"]["ShardsSkipped"],
                  "lanternfish": v["Lanternfish"]}})
}

fn b64_text(s: &str) -> String {
    let val = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => panic!("bad base64 {s:?}"),
    };
    let mut out = Vec::new();
    for ch in s.as_bytes().chunks(4) {
        let n = ch.iter().take_while(|&&c| c != b'=').count();
        let mut acc = 0u32;
        for (i, &c) in ch[..n].iter().enumerate() {
            acc |= u32::from(val(c)) << (18 - 6 * i);
        }
        out.extend_from_slice(&acc.to_be_bytes()[1..n]);
    }
    String::from_utf8(out).unwrap()
}

/// `{ok, text}` or `{err, text}`.
fn call(core: &Core, who: &str, tool: &str, args: &Value) -> Value {
    if tool == "api_search" {
        return call_api(core, who, args);
    }
    match tools::call(core, &Principal::user(who), tool, args, CancelToken::new()) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

fn rules_of(c: &Corpus, visible: &[bool]) -> Vec<String> {
    c.pairs
        .iter()
        .zip(visible)
        .filter(|(_, v)| **v)
        .map(|(p, _)| format!("{}@{}", p.repo, p.rf))
        .collect()
}

/// The manifest of only the visible pairs. A repo whose default branch is
/// hidden keeps the (now absent) name, which the snapshot reads as "no
/// default" (§3.3); the index does not need the default to be present.
fn restrict(c: &Corpus, visible: &[bool]) -> Manifest {
    let mut r = c.manifest.clone();
    for repo in &mut r.repos {
        let id = repo.repo_id.clone();
        repo.refs.retain(|rf| {
            let i = c
                .pairs
                .iter()
                .position(|p| p.repo == id && p.rf == rf.name)
                .unwrap();
            visible[i]
        });
    }
    r.repos.retain(|repo| !repo.refs.is_empty());
    r
}

/// Strings that only hidden refs can produce, each with the atoms that
/// make it derivable from a request (a skip echoes the caller's repo and ref
/// as `repo@ref`; a path hint echoes the caller's segments). Each string is
/// checked against a haystack of everything visible, so a hit cannot be a
/// visible substring.
///
/// With `history`, (for `compare_revisions` only) the content of a hidden
/// tip that is an ancestor of a visible tip of the same repo is visible
/// history and not tainted; every other tool gets the strict set.
fn tainted(c: &Corpus, visible: &[bool], history: bool) -> Vec<(String, Vec<String>)> {
    let mut vis_hay = String::new();
    for (i, p) in c.pairs.iter().enumerate() {
        // A hidden tip that is an ancestor of a visible tip is visible
        // history (`compare_revisions` may diff it, §4.3): its paths, lines
        // and blobs are visible, its tip and tree ids are not.
        if !visible[i] && !(history && c.history_visible(i, visible)) {
            continue;
        }
        if visible[i] {
            for s in [&p.repo, &p.rf, &p.commit, &p.tree] {
                vis_hay.push_str(s);
                vis_hay.push('\n');
            }
        }
        for s in c.paths[i]
            .iter()
            .chain(&c.lines[i])
            .chain(c.blobs[i].values())
        {
            vis_hay.push_str(s);
            vis_hay.push('\n');
        }
    }
    let visible_repos: BTreeSet<&str> = c
        .pairs
        .iter()
        .zip(visible)
        .filter(|(_, v)| **v)
        .map(|(p, _)| p.repo.as_str())
        .collect();
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (i, p) in c.pairs.iter().enumerate() {
        if visible[i] {
            continue;
        }
        out.insert(p.commit.clone(), vec![p.commit.clone()]);
        out.insert(p.tree.clone(), vec![p.tree.clone()]);
        // `repo@ref` is derivable when the ref came from the caller and the
        // repo is visible or came from the caller too.
        let mut atoms = vec![short(&p.rf).to_string()];
        if !visible_repos.contains(p.repo.as_str()) {
            atoms.push(p.repo.clone());
        }
        out.insert(format!("{}@{}", p.repo, p.rf), atoms.clone());
        out.insert(format!("{}@{}", p.repo, short(&p.rf)), atoms);
        for s in c.paths[i].iter().filter(|s| s.len() >= 6) {
            out.insert(s.clone(), s.split('/').map(String::from).collect());
        }
        for l in &c.lines[i] {
            out.insert(l.clone(), vec![l.clone()]);
        }
        for b in c.blobs[i].values() {
            out.insert(b.clone(), vec![b.clone()]);
        }
    }
    out.into_iter()
        .filter(|(s, _)| !vis_hay.contains(s.as_str()))
        .collect()
}

fn strings(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => {
            out.push_str(s);
            out.push('\n');
        }
        Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
        Value::Object(o) => o.iter().for_each(|(k, x)| {
            out.push_str(k);
            out.push('\n');
            strings(x, out);
        }),
        _ => {}
    }
}

/// Every object of a successful response that names a `(repo, ref)` names
/// a visible pair, unless it echoes the caller's own ref string (an
/// `unknown_ref` skip carries the pattern as given).
fn rows_visible(v: &Value, visible: &BTreeSet<(String, String)>, asked: &str, ctx: &str) {
    match v {
        Value::Array(a) => a.iter().for_each(|x| rows_visible(x, visible, asked, ctx)),
        Value::Object(o) => {
            if let (Some(Value::String(r)), Some(Value::String(f))) = (o.get("repo"), o.get("ref"))
            {
                let echoed = asked.lines().any(|l| l == f);
                assert!(
                    echoed || visible.contains(&(r.clone(), f.clone())),
                    "{ctx}: a row names {r}@{f}, which is hidden"
                );
            }
            o.values()
                .for_each(|x| rows_visible(x, visible, asked, ctx));
        }
        _ => {}
    }
}

struct Taint {
    set: regex::RegexSet,
    pats: Vec<(String, Vec<String>)>,
    visible: BTreeSet<(String, String)>,
}

impl Taint {
    fn new(c: &Corpus, visible: &[bool]) -> Taint {
        Self::with_history(c, visible, false)
    }

    /// The set for `compare_revisions` (visible history exempt).
    fn with_history(c: &Corpus, visible: &[bool], history: bool) -> Taint {
        let pats = tainted(c, visible, history);
        let set = RegexSetBuilder::new(pats.iter().map(|(s, _)| regex::escape(s)))
            .size_limit(256 << 20)
            .dfa_size_limit(256 << 20)
            .build()
            .unwrap();
        let visible = c
            .pairs
            .iter()
            .zip(visible)
            .filter(|(_, v)| **v)
            .map(|(p, _)| (p.repo.clone(), p.rf.clone()))
            .collect();
        Taint { set, pats, visible }
    }

    fn check(&self, args: &Value, resp: &Value, ctx: &str) {
        let mut asked = String::new();
        strings(args, &mut asked);
        if let Some(ok) = resp.get("ok") {
            rows_visible(ok, &self.visible, &asked, ctx);
        }
        let mut hay = String::new();
        strings(resp, &mut hay);
        let asked = asked.to_lowercase();
        for i in self.set.matches(&hay).iter() {
            let (s, atoms) = &self.pats[i];
            assert!(
                atoms.iter().all(|a| asked.contains(&a.to_lowercase())),
                "{ctx}: the response contains {s:?}, which only hidden refs hold\n{resp}"
            );
        }
    }
}

/// Replace each distinct snapshot token (`T<i>`) and cursor token
/// (`C<i>`) by its first-appearance index, in the envelope and in the text.
fn normalize(seq: &mut [Value]) {
    let mut seen: Vec<String> = Vec::new();
    let mut seen_c: Vec<String> = Vec::new();
    let index = |seen: &mut Vec<String>, t: &str| {
        seen.iter().position(|x| x == t).unwrap_or_else(|| {
            seen.push(t.to_string());
            seen.len() - 1
        })
    };
    for v in seq {
        if let Some(t) = cursor_of(v) {
            let name = format!("C{}", index(&mut seen_c, &t));
            if v["ok"]["results"].get("cursor").is_some() {
                v["ok"]["results"]["cursor"] = json!(name);
            } else {
                v["ok"]["cursor"] = json!(name);
            }
            let text = v["text"].as_str().unwrap().replace(&t, &name);
            v["text"] = json!(text);
        }
        let Some(t) = v["ok"]
            .get("snapshot")
            .and_then(Value::as_str)
            .map(String::from)
        else {
            continue;
        };
        let name = format!("T{}", index(&mut seen, &t));
        v["ok"]["snapshot"] = json!(name);
        let text = v["text"].as_str().unwrap().replace(&t, &name);
        v["text"] = json!(text);
    }
}

#[derive(Debug, Default)]
struct Stats {
    calls: usize,
    oks: usize,
    cuts: usize,
    /// Distinct normalized tokens the target saw (`T0`, `T1`, …).
    tokens: BTreeSet<String>,
    /// Responses with a path-only `skipped[]` entry (LOW 1).
    path_only: usize,
    /// Responses with a path-only entry without a `scope.path`: the
    /// generation's stored per-ref counts of a path-less answer (R114
    /// stage B), compared hidden against absent like every other byte.
    stored_counts: usize,
    /// `where_else` answers (not errors).
    where_oks: usize,
    /// `where_else` answers with at least one row.
    where_rows: usize,
    /// `where_else` answers with a `near` (not exact) row.
    near_rows: usize,
    /// `compare_revisions` answers with at least one change.
    compare_rows: usize,
    /// `compare_revisions` pages reached through a cursor.
    compare_pages: usize,
    /// Cursors replayed right after a publish.
    cursor_replays: usize,
    /// `/api/search` 200 answers with at least one file.
    api_rows: usize,
    /// `/api/search` 422 answers (incomplete).
    api_incomplete: usize,
    /// Disclose-mode `/api/search` 422 answers (a budget stop).
    api_disclose_incomplete: usize,
    /// Disclose-mode `/api/search` 200 answers.
    api_disclose_ok: usize,
    /// Ranked answers with at least one row.
    ranked_rows: usize,
    /// Ranked answers cut by the budget.
    ranked_budget: usize,
    /// `search_code` pages reached through a cursor (lane
    /// `search-cursor`), canonical and ranked.
    search_pages: usize,
    /// `list_tree` pages reached through a cursor (lane
    /// `list-tree-cursor`).
    tree_pages: usize,
    /// `search_code` answers whose rows carry match spans (lane
    /// `list-tree-cursor`).
    span_rows: usize,
    /// Ranked answers whose rows carry match spans.
    ranked_span_rows: usize,
    /// Answers with a row that carries spans on a line cut at the line
    /// budget (the clip path).
    clipped_span_rows: usize,
    /// `list_tree` cursors replayed right after a publish (counted apart
    /// from the other tools' replays in `cursor_replays`).
    tree_replays: usize,
    /// alice's live `list_tree` cursors replayed by the target.
    tree_foreign_replays: usize,
    /// `search_code` pages cut by a byte budget and then by the caps or
    /// `k` (`truncation_reason.kind` `budget` with a non-empty `also`)
    /// that carry a cursor (lane `ranked-cap`, P5§23.7), per budget
    /// configuration of [`budget_configs`].
    budget_also_pages: [usize; 4],
}

fn random_subset(rng: &mut ChaCha8Rng, n: usize) -> Vec<bool> {
    (0..n).map(|_| rng.random_bool(0.5)).collect()
}

/// Publishes during a case's call sequence (design §17.1): at the call
/// `at.0 / at.1` of the way through each budget pass (counted over the
/// whole pass, searches and file tools), A's source publishes `a` and R's
/// source publishes `r` (`None`: R does not change).
struct Publish {
    at: (usize, usize),
    a: APublish,
    r: Option<Arc<dyn IndexSnapshot>>,
}

/// What A publishes.
enum APublish {
    /// A snapshot, into A's swappable source ([`AStart::Swap`]).
    Snap(Arc<dyn IndexSnapshot>),
    /// A real `update` of A's index directory to this manifest, then a
    /// refresh of A's [`CurrentSource`] ([`AStart::Live`]).
    Update(Manifest),
}

/// Where A's generations come from.
enum AStart<'a> {
    /// A swappable source starting at this snapshot.
    Swap(Arc<dyn IndexSnapshot>),
    /// A [`CurrentSource`] over a fresh copy of this index directory for
    /// every pass: the server follows real updates (design
    /// `serving-incremental.md` §5.4).
    Live(&'a Path),
}

/// Copy an index directory (without lock and pin files).
fn copy_index(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let name = e.file_name();
        let n = name.to_string_lossy();
        if n == "pins" || n.ends_with(".lock") {
            continue;
        }
        if e.file_type().unwrap().is_dir() {
            copy_index(&e.path(), &to.join(&name));
        } else {
            std::fs::copy(e.path(), to.join(&name)).unwrap();
        }
    }
}

/// A private-only change for the case: everything it touches is hidden from
/// the target, and it renumbers repo and ref ids.
///
/// - A new repo `fixtures/aaa-private` (sorts first) over alpha's mirror,
///   so every alpha blob gains a hidden occurrence.
/// - A new ref `refs/heads/aaa-private` in alpha (sorts first there).
/// - The first hidden pair's ref moves to another commit of its repo.
/// - The second hidden pair's ref is deleted.
fn private_variant(c: &Corpus, visible: &[bool]) -> Manifest {
    private_variant_with(c, visible, |_| true)
}

/// [`private_variant`], deleting the first hidden pair after the moved one
/// that `can_delete` accepts (a real `update` validates its manifest, so a
/// repo's default branch cannot be deleted while the repo stays).
fn private_variant_with(
    c: &Corpus,
    visible: &[bool],
    can_delete: impl Fn(&Pair) -> bool,
) -> Manifest {
    let mut m = c.manifest.clone();
    let alpha = m.repo("fixtures/alpha").unwrap().clone();
    let main = alpha
        .refs
        .iter()
        .find(|r| r.name == alpha.default_branch)
        .unwrap()
        .clone();
    let mut extra = alpha.clone();
    extra.repo_id = "fixtures/aaa-private".into();
    m.repos.insert(0, extra);
    let a = m
        .repos
        .iter_mut()
        .find(|r| r.repo_id == "fixtures/alpha")
        .unwrap();
    a.refs.insert(
        0,
        RefEntry {
            name: "refs/heads/aaa-private".into(),
            ..main
        },
    );
    let hidden: Vec<&Pair> = c
        .pairs
        .iter()
        .zip(visible)
        .filter(|(_, v)| !**v)
        .map(|(p, _)| p)
        .collect();
    if let Some(h) = hidden.first() {
        let repo = m.repos.iter_mut().find(|r| r.repo_id == h.repo).unwrap();
        let other = repo.refs.iter().find(|r| r.commit != h.commit).cloned();
        if let Some(o) = other {
            let r = repo.refs.iter_mut().find(|r| r.name == h.rf).unwrap();
            r.commit = o.commit;
            r.root_tree = o.root_tree;
        }
    }
    if let Some(h) = hidden.iter().skip(1).find(|p| can_delete(p)) {
        let repo = m.repos.iter_mut().find(|r| r.repo_id == h.repo).unwrap();
        repo.refs.retain(|r| r.name != h.rf);
    }
    m.repos.retain(|r| !r.refs.is_empty());
    m
}

/// Run every battery for one case. `seed` picks eve's subset. A private-only
/// publish (see [`private_variant`]) goes in after a third of each pass and
/// is reverted after five sixths; R does not change, so the target's
/// sequence, its tokens included, must not either.
fn run_case(name: &str, visible: &[bool], seed: u64) -> Stats {
    let c = corpus();
    let pdir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let private = open_snapshot(&private_variant(c, visible), &pdir.path().join("idx"));
    // Passes with the file battery run searches first, then file tools:
    // the private generation is live across that boundary.
    let plan = [
        Publish {
            at: (1, 3),
            a: APublish::Snap(private),
            r: None,
        },
        Publish {
            at: (5, 6),
            a: APublish::Snap(c.snap.clone()),
            r: None,
        },
    ];
    let st = run_sequence(
        name,
        visible,
        seed,
        &AStart::Swap(c.snap.clone()),
        &plan,
        None,
    );
    assert!(
        st.tokens.iter().all(|t| t == "T0"),
        "{name}: a private-only publish minted the target a new token ({:?})",
        st.tokens
    );
    // A cursor taken under the private generation is replayed after the
    // revert, whenever compare produced one.
    assert!(
        st.compare_pages == 0 || st.cursor_replays > 0,
        "{name}: no cursor was replayed across a publish ({st:?})"
    );
    st
}

/// The battery of one case under every budget configuration, with `plan`'s
/// publishes in between. With `r0`, R starts at that snapshot instead of an
/// index of the visible pairs. After the first publish, every fifth call is
/// repeated with the target's first token of the pass.
fn run_sequence(
    name: &str,
    visible: &[bool],
    seed: u64,
    start: &AStart<'_>,
    plan: &[Publish],
    r0: Option<Arc<dyn IndexSnapshot>>,
) -> Stats {
    let c = corpus();
    assert_eq!(visible.len(), c.pairs.len());
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let eve = random_subset(&mut rng, c.pairs.len());

    let rdir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let rsnap =
        r0.unwrap_or_else(|| open_snapshot(&restrict(c, visible), &rdir.path().join("idx")));

    let target_rules = rules_of(c, visible);
    let eve_rules = rules_of(c, &eve);
    let t: Vec<&str> = target_rules.iter().map(String::as_str).collect();
    let e: Vec<&str> = eve_rules.iter().map(String::as_str).collect();
    let alice: &[&str] = &["fixtures/*"];
    let taint = Taint::new(c, visible);
    let taint_cmp = Taint::with_history(c, visible, true);

    let api = api_battery(&c.searches);
    let ranked = ranked_battery(&c.searches);
    let mut st = Stats::default();
    let configs = budget_configs().into_iter().chain([spans_budgets()]);
    for (bi, b) in configs.enumerate() {
        let vis = RefSetVisibility::from_rules(
            [(TARGET, &t[..]), ("eve", &e[..]), ("alice", alice)],
            clock().now(),
        )
        .unwrap();
        let adir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let (asrc, live): (Arc<dyn SnapshotSource>, _) = match start {
            AStart::Swap(s) => {
                let sw = Arc::new(SwappableSource::new(s.clone()));
                (sw.clone(), Err(sw))
            }
            AStart::Live(template) => {
                copy_index(template, &adir.path().join("idx"));
                let cur = Arc::new(CurrentSource::open(&adir.path().join("idx"), None).unwrap());
                (cur.clone(), Ok(cur))
            }
        };
        let rsrc = Arc::new(SwappableSource::new(rsnap.clone()));
        let a = core_on(asrc, Arc::new(vis), b);
        let r = core_on(rsrc.clone(), Arc::new(AllVisible::new(clock().now())), b);
        let mut calls: Vec<(&str, &Value)> =
            c.searches.iter().map(|s| ("search_code", s)).collect();
        calls.extend(ranked.iter().map(|a| ("search_code", a)));
        calls.extend(api.iter().map(|a| ("api_search", a)));
        // The file tools only feel the response cap: all of them under the
        // defaults, a third under the tight cap; and every listing of
        // depth 2 or more under the tight cap, which pages them (lane
        // `list-tree-cursor`).
        match bi {
            0 => calls.extend(c.files.iter().map(|(t, a)| (*t, a))),
            2 => calls.extend(
                c.files
                    .iter()
                    .enumerate()
                    .filter(|(i, (t, a))| {
                        i % 3 == 0 || (*t == "list_tree" && a["depth"].as_u64() >= Some(2))
                    })
                    .map(|(_, (t, a))| (*t, a)),
            ),
            // The spans pass: the searches that ask for spans only.
            4 => calls.retain(|(_, a)| a["spans"] == true),
            _ => {}
        }
        let mut sa = Vec::new();
        let mut sr = Vec::new();
        let mut asked = Vec::new();
        let mut alice_tok = None;
        let mut alice_cur: Option<String> = None;
        let mut tree_replays = 0usize;
        let mut tree_foreign = 0usize;
        let mut first_tok: Option<(String, String)> = None;
        // The first compare page with a cursor on both sides: replayed
        // after each publish (a cursor follows its lease's pin, which a
        // private-only publish moves to a renumbered generation).
        let mut first_cur: Option<(Value, String, String)> = None;
        // And the first search_code page with a cursor (resumed by names
        // on the moved pin).
        let mut first_scur: Option<(Value, String, String)> = None;
        // And the first list_tree page with a cursor (lane
        // `list-tree-cursor`; resumed by its commit and path).
        let mut first_tcur: Option<(Value, String, String)> = None;
        let mut replays = 0usize;
        let mut published = false;
        for (i, (tool, args)) in calls.iter().enumerate() {
            for p in plan.iter().filter(|p| calls.len() * p.at.0 / p.at.1 == i) {
                match (&p.a, &live) {
                    (APublish::Snap(snap), Err(sw)) => sw.publish(snap.clone()),
                    (APublish::Update(m), Ok(cur)) => {
                        SpikeEngine::legacy_d2()
                            .update(m, &adir.path().join("idx"))
                            .unwrap();
                        let r = a.refresh(cur.as_ref()).unwrap();
                        assert!(
                            matches!(
                                r,
                                Refresh::Published {
                                    provenance_changed: false,
                                    ..
                                }
                            ),
                            "{name}: {r:?}"
                        );
                    }
                    _ => panic!("{name}: publish kind does not match A's source"),
                }
                if let Some(rs) = &p.r {
                    rsrc.publish(rs.clone());
                }
                published = true;
                for (t, fc) in [
                    ("compare_revisions", &first_cur),
                    ("search_code", &first_scur),
                    ("list_tree", &first_tcur),
                ] {
                    if let Some((args, ca, cr)) = fc {
                        replays += 1;
                        tree_replays += usize::from(t == "list_tree");
                        let mut x = args.clone();
                        x["cursor"] = json!(ca);
                        sa.push(call(&a, TARGET, t, &x));
                        asked.push(x);
                        let mut y = args.clone();
                        y["cursor"] = json!(cr);
                        sr.push(call(&r, "anyone", t, &y));
                    }
                }
            }
            // Someone else asks first, so shared caches are warm.
            let w = call(&a, "alice", tool, args);
            if let Some(tok) = w["ok"]["snapshot"].as_str() {
                alice_tok = Some(tok.to_string());
            }
            if let Some(c) = cursor_of(&w) {
                alice_cur = Some(c.clone());
                if *tool == "list_tree" {
                    // alice's live listing cursor, replayed by the target
                    // at once, answers like garbage (counted apart).
                    tree_foreign += 1;
                    let mut x = (*args).clone();
                    x["cursor"] = json!(c);
                    sa.push(call(&a, TARGET, tool, &x));
                    asked.push(x);
                    let mut y = (*args).clone();
                    y["cursor"] = json!(GARBAGE_CURSOR);
                    sr.push(call(&r, "anyone", tool, &y));
                }
            }
            call(&a, "eve", tool, args);

            sa.push(call(&a, TARGET, tool, args));
            sr.push(call(&r, "anyone", tool, args));
            asked.push((*args).clone());
            // Follow cursors on both sides (they diverge only if A does).
            let mut pages = 0;
            let max = if *tool == "search_code" {
                MAX_SEARCH_PAGES
            } else {
                MAX_PAGES
            };
            while let (Some(ca), Some(cr)) =
                (cursor_of(sa.last().unwrap()), cursor_of(sr.last().unwrap()))
            {
                let fc = match *tool {
                    "search_code" => &mut first_scur,
                    "list_tree" => &mut first_tcur,
                    _ => &mut first_cur,
                };
                if fc.is_none() {
                    *fc = Some(((*args).clone(), ca.clone(), cr.clone()));
                }
                pages += 1;
                if pages > max {
                    break;
                }
                let mut x = (*args).clone();
                x["cursor"] = json!(ca);
                sa.push(call(&a, TARGET, tool, &x));
                asked.push(x);
                let mut y = (*args).clone();
                y["cursor"] = json!(cr);
                sr.push(call(&r, "anyone", tool, &y));
            }
            let tok_a = sa.last().unwrap()["ok"]["snapshot"]
                .as_str()
                .map(String::from);
            let tok_r = sr.last().unwrap()["ok"]["snapshot"]
                .as_str()
                .map(String::from);
            if let (Some(ta), Some(tr)) = (tok_a, tok_r) {
                if first_tok.is_none() {
                    first_tok = Some((ta.clone(), tr.clone()));
                }
                let mut x = (*args).clone();
                x["snapshot"] = json!(ta);
                sa.push(call(&a, TARGET, tool, &x));
                asked.push(x);
                let mut y = (*args).clone();
                y["snapshot"] = json!(tr);
                sr.push(call(&r, "anyone", tool, &y));
            }
            if published
                && i % 5 == 0
                && let Some((ta, tr)) = &first_tok
            {
                let mut x = (*args).clone();
                x["snapshot"] = json!(ta);
                sa.push(call(&a, TARGET, tool, &x));
                asked.push(x);
                let mut y = (*args).clone();
                y["snapshot"] = json!(tr);
                sr.push(call(&r, "anyone", tool, &y));
            }
            if i % 7 == 0
                && matches!(*tool, "compare_revisions" | "search_code" | "list_tree")
                && let Some(c) = &alice_cur
            {
                // alice's live cursor answers like garbage for the target.
                let mut x = (*args).clone();
                x["cursor"] = json!(c);
                sa.push(call(&a, TARGET, tool, &x));
                asked.push(x);
                let mut y = (*args).clone();
                y["cursor"] = json!(GARBAGE_CURSOR);
                sr.push(call(&r, "anyone", tool, &y));
            }
            if i % 7 == 0
                && let Some(tok) = &alice_tok
            {
                let mut x = (*args).clone();
                x["snapshot"] = json!(tok);
                sa.push(call(&a, TARGET, tool, &x));
                asked.push(x);
                let mut y = (*args).clone();
                y["snapshot"] = json!(GARBAGE_TOKEN);
                sr.push(call(&r, "anyone", tool, &y));
            }
        }
        assert_eq!(sa.len(), sr.len(), "{name}: the call sequences diverged");
        for (i, (x, v)) in asked.iter().zip(&sa).enumerate() {
            // Only compare_revisions takes `base`.
            let t = if x.get("base").is_some() {
                &taint_cmp
            } else {
                &taint
            };
            t.check(x, v, &format!("{name} budgets#{bi} call #{i} args={x}"));
        }
        st.cursor_replays += replays;
        st.tree_replays += tree_replays;
        st.tree_foreign_replays += tree_foreign;
        normalize(&mut sa);
        normalize(&mut sr);
        for (i, ((x, va), vr)) in asked.iter().zip(&sa).zip(&sr).enumerate() {
            assert_eq!(
                va, vr,
                "{name} budgets#{bi} call #{i}: A differs from the visible-only oracle\nargs={x}"
            );
            st.calls += 1;
            st.oks += usize::from(va.get("ok").is_some());
            let kind = &va["ok"]["truncation_reason"]["kind"];
            st.cuts += usize::from(kind == "budget" || kind == "cap");
            if let Some(tok) = va["ok"]["snapshot"].as_str() {
                st.tokens.insert(tok.to_string());
            }
            if x.get("cursor").is_some() && x.get("query").is_some() && va.get("ok").is_some() {
                st.search_pages += 1;
            }
            if kind == "budget"
                && va["ok"]["truncation_reason"]["also"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty())
                && va["ok"].get("cursor").is_some()
                && let Some(n) = st.budget_also_pages.get_mut(bi)
            {
                *n += 1;
            }
            if x.get("cursor").is_some() && va["ok"]["results"]["entries"].is_array() {
                st.tree_pages += 1;
            }
            let spanned = va["ok"]["results"]
                .as_array()
                .is_some_and(|r| r.iter().any(|x| x.get("spans").is_some()));
            st.span_rows += usize::from(spanned);
            st.ranked_span_rows += usize::from(spanned && va["ok"]["order"] == "rank");
            st.clipped_span_rows += usize::from(va["ok"]["results"].as_array().is_some_and(|r| {
                r.iter()
                    .any(|x| x.get("spans").is_some() && x["cut_lines"].as_u64() > Some(0))
            }));
            if let Some(ch) = va["ok"]["results"]["changes"].as_array() {
                st.compare_rows += usize::from(!ch.is_empty());
                st.compare_pages += usize::from(x.get("cursor").is_some());
            }
            if let Some(occ) = va["ok"]["results"]["occurrences"].as_array() {
                st.where_oks += 1;
                st.where_rows += usize::from(!occ.is_empty());
                st.near_rows += usize::from(occ.iter().any(|r| r["match"] == "near"));
            }
            st.api_rows += usize::from(
                va["ok"]["status"] == 200
                    && va["ok"]["rows"].as_array().is_some_and(|r| !r.is_empty()),
            );
            st.api_incomplete += usize::from(va["ok"]["status"] == 422);
            let disclose = x["Opts"]["Lanternfish"]["Partial"] == "disclose";
            st.api_disclose_incomplete += usize::from(disclose && va["ok"]["status"] == 422);
            if disclose && va["ok"]["status"] == 200 {
                st.api_disclose_ok += 1;
                // Static view, no pending state: nothing to disclose.
                assert_eq!(va["ok"]["shards_skipped"], 0, "{name}: {va}");
                assert!(va["ok"]["lanternfish"].is_object(), "{name}: {va}");
            }
            if va["ok"]["order"] == "rank" {
                assert_eq!(va["ok"]["rank"]["profile"], "strict", "{name}: {va}");
                st.ranked_rows += usize::from(
                    va["ok"]["results"]
                        .as_array()
                        .is_some_and(|r| !r.is_empty()),
                );
                st.ranked_budget += usize::from(kind == "budget");
            }
            st.path_only += usize::from(
                va["ok"]["skipped"]
                    .as_array()
                    .is_some_and(|v| v.iter().any(|x| x["reason"] == "binary")),
            );
            st.stored_counts += usize::from(va["ok"]["skipped"].as_array().is_some_and(|v| {
                v.iter()
                    .any(|x| x["reason"] == "binary" && x["scope"]["path"].is_null())
            }));
        }
    }
    st
}

fn pair_index(c: &Corpus, repo: &str, rf: &str) -> usize {
    c.pairs
        .iter()
        .position(|p| p.repo == repo && p.rf == rf)
        .unwrap_or_else(|| panic!("no pair {repo}@{rf}"))
}

/// Visible = every pair except those matching `hide`.
fn hiding(hide: impl Fn(&Pair) -> bool) -> Vec<bool> {
    corpus().pairs.iter().map(|p| !hide(p)).collect()
}

fn showing(show: impl Fn(&Pair) -> bool) -> Vec<bool> {
    corpus().pairs.iter().map(show).collect()
}

fn check(name: &str, visible: Vec<bool>, seed: u64) {
    let t = std::time::Instant::now();
    let st = run_case(name, &visible, seed);
    eprintln!("{name}: {st:?} in {:?}", t.elapsed());
    assert!(
        st.oks > 500,
        "{name}: the battery must succeed often ({st:?})"
    );
    assert!(
        st.cuts > 0,
        "{name}: the battery must exercise cuts ({st:?})"
    );
    if corpus()
        .pairs
        .iter()
        .zip(&visible)
        .any(|(p, v)| *v && p.repo == "fixtures/edge")
    {
        assert!(
            st.path_only > 0,
            "{name}: the battery must exercise path-only skips ({st:?})"
        );
        assert!(
            st.stored_counts > 0,
            "{name}: the battery must exercise stored path-only counts ({st:?})"
        );
    }
    let sees = |repo: &str, rf: &str| {
        corpus()
            .pairs
            .iter()
            .zip(&visible)
            .any(|(p, v)| *v && p.repo == repo && p.rf == rf)
    };
    // The compare battery's heads are each repo's HEAD and release-1.0;
    // its bases are every tip and short name.
    let c = corpus();
    let comparable = c.pairs.iter().zip(&visible).any(|(h, hv)| {
        let default = &c.manifest.repo(&h.repo).unwrap().default_branch;
        *hv && (h.rf == *default || h.rf == "refs/heads/release-1.0")
            && c.pairs
                .iter()
                .zip(&visible)
                .any(|(b, bv)| *bv && b.repo == h.repo && b.tree != h.tree)
    });
    if comparable {
        assert!(
            st.compare_rows > 0,
            "{name}: compare_revisions must list changes ({st:?})"
        );
    }
    assert!(
        st.api_incomplete > 0,
        "{name}: /api/search must answer 422 under some budget ({st:?})"
    );
    assert!(
        st.api_disclose_incomplete > 0 && st.api_disclose_ok > 0,
        "{name}: disclose mode must answer both a budget 422 and a 200 ({st:?})"
    );
    if visible.iter().any(|v| *v) {
        assert!(
            st.api_rows > 0,
            "{name}: /api/search must find something ({st:?})"
        );
        assert!(
            st.where_rows > 0,
            "{name}: where_else must find something ({st:?})"
        );
        assert!(
            st.ranked_rows > 0,
            "{name}: ranked order must find something ({st:?})"
        );
        assert!(
            st.ranked_budget > 0,
            "{name}: ranked order must stop at a budget somewhere ({st:?})"
        );
        assert!(
            st.search_pages > 0,
            "{name}: search_code next pages must be followed ({st:?})"
        );
    }
    // Where the largest repository's tip is visible, its listings page
    // under the tight cap and its searches find lines to mark (lane
    // `list-tree-cursor`); smaller views may have neither.
    if sees("fixtures/alpha", "refs/heads/main") {
        assert!(
            st.tree_pages > 0,
            "{name}: list_tree next pages must be followed ({st:?})"
        );
        assert!(
            st.span_rows > 0,
            "{name}: search answers must carry match spans ({st:?})"
        );
        assert!(
            st.ranked_span_rows > 0,
            "{name}: ranked answers must carry match spans ({st:?})"
        );
        assert!(
            st.clipped_span_rows > 0,
            "{name}: spans must be clipped at a line cut ({st:?})"
        );
        assert!(
            st.tree_replays > 0,
            "{name}: a list_tree cursor must be replayed after a publish ({st:?})"
        );
        assert!(
            st.tree_foreign_replays > 0,
            "{name}: alice's list_tree cursor must be replayed by the target ({st:?})"
        );
        // Budget-plus-cap configurations (verification and response
        // budgets both small): a byte-budget stop the caps cut pages on
        // with a cursor and says both cuts (lane `ranked-cap`).
        for bi in [2, 3] {
            assert!(
                st.budget_also_pages[bi] > 0,
                "{name}: budgets#{bi} must page a budget answer the caps cut ({st:?})"
            );
        }
    }
    if sees("fixtures/alpha", "refs/heads/main") && sees("fixtures/alpha-fork", "refs/heads/main") {
        assert!(
            st.near_rows > 0,
            "{name}: where_else near must find the fork's client ({st:?})"
        );
    }
}

// ------------------------------------------------------------ pinned cases

#[test]
fn case_all_visible() {
    // Sanity: with nothing hidden, R is the full corpus.
    check("all_visible", hiding(|_| false), 1);
}

#[test]
fn case_default_branch_hidden() {
    // §3.3: alpha's default is hidden, its other refs are not.
    check(
        "default_hidden",
        hiding(|p| p.repo == "fixtures/alpha" && p.rf == "refs/heads/main"),
        2,
    );
}

#[test]
fn case_shared_blob_alpha_hidden_vendorer_visible() {
    // The decisive direction: fixtures/alpha sorts first, so any leak of
    // its occurrences shows in top-k selection and order.
    check(
        "alpha_hidden",
        hiding(|p| p.repo == "fixtures/alpha" || p.repo == "fixtures/alpha-fork"),
        3,
    );
}

#[test]
fn case_shared_blob_vendorer_hidden() {
    check(
        "vendorer_hidden",
        hiding(|p| p.repo == "fixtures/vendorer"),
        4,
    );
}

#[test]
fn case_branch_hidden_tag_shadow_visible() {
    // Bare `feature-x` must resolve to the tag silently, never ambiguous.
    check(
        "feature_branch_hidden",
        hiding(|p| p.repo == "fixtures/alpha" && p.rf == "refs/heads/feature-x"),
        5,
    );
}

#[test]
fn case_tag_shadows_hidden() {
    check(
        "shadow_tags_hidden",
        hiding(|p| {
            p.repo == "fixtures/alpha"
                && (p.rf == "refs/tags/feature-x" || p.rf == "refs/tags/v0.9")
        }),
        6,
    );
}

#[test]
fn case_single_shared_commit_ref() {
    // alpha-fork@release-1.0 shares its commit with the hidden
    // alpha@release-1.0 (and with the shadow tag).
    check(
        "single_ref",
        showing(|p| p.repo == "fixtures/alpha-fork" && p.rf == "refs/heads/release-1.0"),
        7,
    );
}

#[test]
fn case_fork_hidden() {
    check(
        "fork_hidden",
        hiding(|p| p.repo == "fixtures/alpha-fork"),
        8,
    );
}

/// R114 review MEDIUM 2: the stored per-ref skip counts of hidden refs.
/// `run_case` does the byte equality and the taint scan; `check`'s
/// coverage floors are not asserted here, because `edge@main` is the
/// listing the tight cap pages and these cases hide it or its repo. What
/// is asserted is that the battery ran and whether stored counts were in
/// the compared answers.
fn check_counts(name: &str, visible: Vec<bool>, seed: u64, counts: bool) {
    let t = std::time::Instant::now();
    let st = run_case(name, &visible, seed);
    eprintln!("{name}: {st:?} in {:?}", t.elapsed());
    assert!(st.oks > 500 && st.cuts > 0, "{name}: {st:?}");
    assert_eq!(st.stored_counts > 0, counts, "{name}: {st:?}");
}

/// Every path-only fixture file is in `fixtures/edge`; hidden whole, no
/// answer carries a stored count (`case_all_visible` is the positive
/// control: there they are listed).
#[test]
fn case_edge_hidden() {
    check_counts(
        "edge_hidden",
        hiding(|p| p.repo == "fixtures/edge"),
        10,
        false,
    );
}

/// Per ref: `edge@mix` (a different path-only mix from `edge@main`)
/// hidden on its own. `main`'s counts are listed and must carry nothing
/// of `mix`'s, neither as entries of their own nor summed into `main`'s.
#[test]
fn case_edge_mix_hidden() {
    check_counts(
        "edge_mix_hidden",
        hiding(|p| p.repo == "fixtures/edge" && p.rf == "refs/heads/mix"),
        11,
        true,
    );
}

/// The other way round: only `edge@mix` of the edge repo is visible.
#[test]
fn case_edge_main_hidden() {
    check_counts(
        "edge_main_hidden",
        hiding(|p| p.repo == "fixtures/edge" && p.rf == "refs/heads/main"),
        12,
        true,
    );
}

#[test]
fn case_nothing_visible() {
    let visible = hiding(|_| true);
    let st = run_case("nothing", &visible, 9);
    assert!(st.calls > 1000, "{st:?}");
}

/// A visible publish: `drop` is a visible pair that the next generation
/// no longer has. A and R publish the same change at the same call; the
/// target gets a new token, its first token still answers from the old
/// generation, and both sequences match.
fn visible_publish(
    name: &str,
    visible: Vec<bool>,
    drop: (&str, &str),
    whole_repo: bool,
    seed: u64,
) {
    let c = corpus();
    let d = pair_index(c, drop.0, drop.1);
    assert!(visible[d], "{name}: the dropped pair must be visible");
    let mut after = visible.clone();
    after[d] = false;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mut m1 = c.manifest.clone();
    for repo in &mut m1.repos {
        if repo.repo_id == drop.0 {
            repo.refs.retain(|r| r.name != drop.1);
        }
    }
    m1.repos.retain(|r| !r.refs.is_empty());
    if whole_repo {
        assert!(
            m1.repo(drop.0).is_none(),
            "{name}: {} has other refs",
            drop.0
        );
    }
    let a1 = open_snapshot(&m1, &dir.path().join("a1"));
    let r0 = open_snapshot(&restrict(c, &visible), &dir.path().join("r0"));
    let r1 = open_snapshot(&restrict(c, &after), &dir.path().join("r1"));
    let plan = [Publish {
        at: (1, 2),
        a: APublish::Snap(a1),
        r: Some(r1),
    }];
    let t = std::time::Instant::now();
    let st = run_sequence(
        name,
        &visible,
        seed,
        &AStart::Swap(c.snap.clone()),
        &plan,
        Some(r0),
    );
    eprintln!("{name}: {st:?} in {:?}", t.elapsed());
    assert!(st.oks > 500, "{name}: {st:?}");
    assert!(
        st.tokens.contains("T0") && st.tokens.contains("T1"),
        "{name}: a visible publish must mint a new token ({:?})",
        st.tokens
    );
}

#[test]
fn visible_publish_fork_hidden() {
    visible_publish(
        "visible_publish_fork_hidden",
        hiding(|p| p.repo == "fixtures/alpha-fork"),
        ("fixtures/alpha", "refs/heads/release-1.0"),
        false,
        21,
    );
}

#[test]
fn visible_publish_drops_a_whole_repo() {
    // vendorer's only ref goes: the repo leaves the view.
    visible_publish(
        "visible_publish_repo",
        hiding(|p| p.repo == "fixtures/alpha" && p.rf == "refs/heads/feature-x"),
        ("fixtures/vendorer", "refs/heads/trunk"),
        true,
        22,
    );
}

// ---------------------------------------------- live generations (§5.4)

/// A's index directory for a live case: `base` indexed, then updated to
/// the full corpus manifest when it differs (A starts as an overlay).
fn live_template(base: &Manifest) -> tempfile::TempDir {
    let c = corpus();
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let dir = t.path().join("idx");
    std::fs::create_dir_all(&dir).unwrap();
    let mut e = SpikeEngine::legacy_d2();
    e.index(base, &dir).unwrap();
    if *base != c.manifest {
        e.update(&c.manifest, &dir).unwrap();
        let rec = lanternfish_index::snapshot::read_record(&dir)
            .unwrap()
            .unwrap();
        assert!(rec.overlay.is_some(), "A must start as an overlay");
    }
    t
}

fn is_default(c: &Corpus, p: &Pair) -> bool {
    c.manifest.repo(&p.repo).unwrap().default_branch == p.rf
}

/// Real private-only updates while serving (design §5.4): A follows them
/// through a [`CurrentSource`] (a new hidden repo that renumbers every id,
/// a hidden default branch moved, a hidden ref deleted), then the revert;
/// R does not change. Byte equality with R, the taint scan, and a single
/// token throughout.
fn live_private_case(name: &str, visible: Vec<bool>, base: &Manifest, seed: u64) -> Stats {
    let c = corpus();
    let t = live_template(base);
    let private = private_variant_with(c, &visible, |p| !is_default(c, p));
    private.validate().unwrap();
    let plan = [
        Publish {
            at: (1, 3),
            a: APublish::Update(private),
            r: None,
        },
        Publish {
            at: (5, 6),
            a: APublish::Update(c.manifest.clone()),
            r: None,
        },
    ];
    let st = run_sequence(
        name,
        &visible,
        seed,
        &AStart::Live(&t.path().join("idx")),
        &plan,
        None,
    );
    assert!(
        st.tokens.iter().all(|t| t == "T0"),
        "{name}: a private-only update minted the target a new token ({:?})",
        st.tokens
    );
    assert!(st.oks > 500 && st.cuts > 0, "{name}: {st:?}");
    st
}

#[test]
fn live_private_only_updates() {
    // Hidden: alpha's default branch (moved by the update), alpha's
    // `v0.9` branch shadow (deleted by it) and the whole edge repo.
    let c = corpus();
    let visible = hiding(|p| {
        (p.repo == "fixtures/alpha" && (p.rf == "refs/heads/main" || p.rf == "refs/heads/v0.9"))
            || p.repo == "fixtures/edge"
    });
    live_private_case("live_private_only", visible, &c.manifest, 31);
}

/// The base manifest of the hidden-default case: the corpus without
/// alpha's `release-1.0`, so the update to the corpus derives it from
/// alpha's (hidden) default branch.
fn without_release(c: &Corpus) -> Manifest {
    let mut m = c.manifest.clone();
    let a = m
        .repos
        .iter_mut()
        .find(|r| r.repo_id == "fixtures/alpha")
        .unwrap();
    a.refs.retain(|r| r.name != "refs/heads/release-1.0");
    m.validate().unwrap();
    m
}

/// Hidden: alpha's `main` and every ref at main's commit or holding its
/// `src/main.go` blob (`feature-x`, the `v0.9` branch shadow, the fork).
/// Visible: alpha's `release-1.0`, derived from the hidden `main` with
/// tombstones, so the docs left only at main's tombstoned paths are in
/// `gone` and must not reach the target's candidates (design §3.3).
fn hidden_default_visible() -> Vec<bool> {
    hiding(|p| {
        (p.repo == "fixtures/alpha"
            && matches!(
                p.rf.as_str(),
                "refs/heads/main" | "refs/heads/feature-x" | "refs/heads/v0.9"
            ))
            || p.repo == "fixtures/alpha-fork"
    })
}

/// The target's visible live refs of `g` and the release ref, checking
/// that `gone` is non-empty for it and that it changes VB.
fn derived_release(snap: &SpikeSnapshot, visible: &[bool]) -> RoaringBitmap {
    let c = corpus();
    let g = snap.generation();
    let mut refs = RoaringBitmap::new();
    let mut release = None;
    for (i, l) in g.live_refs().iter().enumerate() {
        let p = pair_index(c, &l.repo, &l.name);
        if visible[p] {
            refs.insert(i as u32);
        }
        if l.repo == "fixtures/alpha" && l.name == "refs/heads/release-1.0" {
            release = Some(i as u32);
        }
    }
    let release = release.unwrap();
    let gone = g.gone(release).unwrap();
    assert!(
        !gone.is_empty(),
        "the case proves nothing without gone docs"
    );
    let exact = g.docs_of_refs(&refs).unwrap();
    assert!(
        gone.iter().any(|d| !exact.contains(d)),
        "some gone doc must be outside the target's exact VB"
    );
    refs
}

#[test]
fn live_overlay_hidden_default_derived_ref() {
    let c = corpus();
    let visible = hidden_default_visible();
    let base = without_release(c);
    let t = live_template(&base);
    let snap = SpikeSnapshot::open(&c.manifest, &t.path().join("idx"), 1).unwrap();
    derived_release(&snap, &visible);
    drop(snap);
    drop(t);
    let st = live_private_case("live_hidden_default_derived", visible, &base, 32);
    assert!(st.compare_rows > 0, "{st:?}");
}

/// The planted mutant of §3.3: VB as the base walk without `gone`.
#[derive(Debug)]
struct SupersetVb(Arc<SpikeSnapshot>);

impl IndexSnapshot for SupersetVb {
    fn internal_generation(&self) -> u64 {
        self.0.internal_generation()
    }
    fn content_rules(&self) -> &lanternfish_core::SkipRules {
        self.0.content_rules()
    }
    fn repos(&self) -> &[lanternfish_server::snapshot::RepoInfo] {
        self.0.repos()
    }
    fn refs(&self) -> &[lanternfish_server::snapshot::RefInfo] {
        self.0.refs()
    }
    fn repo_by_id(&self, id: &str) -> Option<u32> {
        self.0.repo_by_id(id)
    }
    fn ref_by_name(&self, repo: u32, full: &str) -> Option<u32> {
        self.0.ref_by_name(repo, full)
    }
    fn plan(
        &self,
        q: &lanternfish_core::Query,
    ) -> anyhow::Result<lanternfish_server::snapshot::Plan> {
        self.0.plan(q)
    }
    fn docs_of_refs(&self, refs: &RoaringBitmap) -> anyhow::Result<Arc<RoaringBitmap>> {
        let mut v = (*self.0.docs_of_refs(refs)?).clone();
        for r in refs {
            v |= self.0.generation().gone(r)?;
        }
        Ok(Arc::new(v))
    }
    fn content(&self, doc: u32) -> anyhow::Result<&[u8]> {
        self.0.content(doc)
    }
    fn expander(&self) -> anyhow::Result<Box<dyn lanternfish_server::snapshot::OccExpander + '_>> {
        self.0.expander()
    }
    fn path(&self, path_id: u32) -> anyhow::Result<&str> {
        self.0.path(path_id)
    }
    fn group_order_key(
        &self,
        occ: lanternfish_server::snapshot::Occ,
    ) -> anyhow::Result<(u32, u32)> {
        self.0.group_order_key(occ)
    }
    fn blob_key(&self, doc: u32) -> anyhow::Result<lanternfish_core::BlobKey> {
        self.0.blob_key(doc)
    }
    fn doc_of_blob(&self, key: &lanternfish_core::BlobKey) -> Option<u32> {
        self.0.doc_of_blob(key)
    }
    fn lookup(&self, ref_id: u32, path: &str) -> anyhow::Result<Option<u32>> {
        self.0.lookup(ref_id, path)
    }
}

/// VB by brute force: every doc with an occurrence on one of `refs`.
fn brute_vb(snap: &dyn IndexSnapshot, n_docs: u32, refs: &RoaringBitmap) -> RoaringBitmap {
    let mut ex = snap.expander().unwrap();
    let mut out = RoaringBitmap::new();
    let mut buf = Vec::new();
    for d in 0..n_docs {
        buf.clear();
        ex.occurrences(d, &mut buf).unwrap();
        if buf.iter().any(|o| refs.contains(o.ref_id)) {
            out.insert(d);
        }
    }
    out
}

/// The planted §3.3 mutant (VB as the base walk without `gone`) on the
/// hidden-default overlay generation. The server's VB must equal the
/// brute-force VB for the target's refs (and for each ref alone); the
/// mutant must not. (The core also drops every occurrence outside the
/// request's refs before anything is counted or charged, so a VB superset
/// would only cost expansion time, never change an answer: the byte
/// equality battery cannot see it, and this check is what pins VB exact.)
#[test]
fn planted_vb_superset_is_caught() {
    let c = corpus();
    let visible = hidden_default_visible();
    let t = live_template(&without_release(c));
    let snap = Arc::new(SpikeSnapshot::open(&c.manifest, &t.path().join("idx"), 1).unwrap());
    let refs = derived_release(&snap, &visible);
    let n = snap.generation().n_docs();
    let mutant = SupersetVb(snap.clone());
    let mut sets: Vec<RoaringBitmap> = refs.iter().map(|r| [r].into_iter().collect()).collect();
    sets.push(refs);
    let mut caught = false;
    for r in &sets {
        let brute = brute_vb(snap.as_ref(), n, r);
        assert_eq!(*snap.docs_of_refs(r).unwrap(), brute, "exact VB for {r:?}");
        caught |= *mutant.docs_of_refs(r).unwrap() != brute;
    }
    assert!(caught, "the VB superset mutant went unnoticed");
}

/// Overlay truth with nothing hidden, and M2 at server level (design
/// §5.4): the base lacks the whole vendorer repo and alpha's
/// `release-1.0`, so after the update vendorer is listed in full and its
/// vendored `src/http_client.go` is an add pointing at alpha's *base* doc
/// (a visible repo's doc reached only through another repo's base doc),
/// and `release-1.0` is derived from alpha's default branch. Every tool,
/// every ref, four budget configurations, against a fresh index.
#[test]
fn live_overlay_all_visible_and_cross_repo_adds() {
    let c = corpus();
    let mut base = without_release(c);
    base.repos.retain(|r| r.repo_id != "fixtures/vendorer");
    base.validate().unwrap();
    let t = live_template(&base);
    let snap = SpikeSnapshot::open(&c.manifest, &t.path().join("idx"), 1).unwrap();
    let g = snap.generation();
    let data = g.overlay_data().unwrap();
    let vend = data
        .refs
        .iter()
        .position(|r| r.repo == "fixtures/vendorer")
        .unwrap();
    match &data.refs[vend].source {
        lanternfish_index::snapshot::RefSource::Derived {
            base_ref: None,
            adds,
            ..
        } => assert!(
            adds.iter().any(|a| a.path.ends_with("http_client.go")
                && matches!(a.doc, lanternfish_index::snapshot::DocRef::Base(_))),
            "vendorer's vendored client must be an add of alpha's base doc"
        ),
        other => panic!("vendorer must be listed in full: {other:?}"),
    }
    let one: RoaringBitmap = [vend as u32].into_iter().collect();
    let vb = snap.docs_of_refs(&one).unwrap();
    assert_eq!(*vb, brute_vb(&snap, g.n_docs(), &one));
    assert!(
        vb.iter().any(|d| d < g.n_base_docs()),
        "M2: a base doc in vendorer's VB"
    );
    drop(snap);
    drop(t);
    let st = live_private_case("live_overlay_all_visible", hiding(|_| false), &base, 35);
    assert!(st.where_rows > 0 && st.compare_rows > 0, "{st:?}");
}

#[test]
fn live_visible_ref_deletion() {
    // A visible ref of a repo that stays (alpha's release-1.0) is deleted
    // by a real update on A and by a publish on R; the target gets a new
    // token, and its first token keeps answering from the old generation.
    let c = corpus();
    let visible = hiding(|p| p.repo == "fixtures/alpha-fork");
    let d = pair_index(c, "fixtures/alpha", "refs/heads/release-1.0");
    let mut after = visible.clone();
    after[d] = false;
    let mut m1 = c.manifest.clone();
    m1.repos
        .iter_mut()
        .find(|r| r.repo_id == "fixtures/alpha")
        .unwrap()
        .refs
        .retain(|r| r.name != "refs/heads/release-1.0");
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let r0 = open_snapshot(&restrict(c, &visible), &dir.path().join("r0"));
    let r1 = open_snapshot(&restrict(c, &after), &dir.path().join("r1"));
    let t = live_template(&c.manifest);
    let plan = [Publish {
        at: (1, 2),
        a: APublish::Update(m1),
        r: Some(r1),
    }];
    let st = run_sequence(
        "live_visible_deletion",
        &visible,
        34,
        &AStart::Live(&t.path().join("idx")),
        &plan,
        Some(r0),
    );
    assert!(st.oks > 500, "{st:?}");
    assert!(
        st.tokens.contains("T0") && st.tokens.contains("T1"),
        "a visible deletion must mint a new token ({:?})",
        st.tokens
    );
}

// ------------------------------------------------------------ random cases

fn random_cases(seed: u64, n: usize) {
    let c = corpus();
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    for i in 0..n {
        let visible = random_subset(&mut rng, c.pairs.len());
        let name = format!(
            "random seed={seed:#x} #{i} hidden={:?}",
            c.pairs
                .iter()
                .zip(&visible)
                .filter(|(_, v)| !**v)
                .map(|(p, _)| format!("{}@{}", p.repo, p.rf))
                .collect::<Vec<_>>()
        );
        let st = run_case(&name, &visible, seed ^ i as u64);
        assert!(st.calls > 1000, "{name}: {st:?}");
    }
}

#[test]
fn random_subsets_a() {
    random_cases(0x1ea4_0001, 1);
}

#[test]
fn random_subsets_b() {
    random_cases(0x1ea4_0002, 1);
}

#[test]
fn random_subsets_c() {
    random_cases(0x1ea4_0003, 1);
}

#[test]
fn random_subsets_d() {
    random_cases(0x1ea4_0004, 1);
}

#[test]
#[ignore = "larger random sweep; run with --ignored"]
fn random_subsets_sweep() {
    random_cases(0x1ea4_5eed, 24);
}

// ------------------------------------------- explicit shared-blob checks

/// A line of alpha's `src/http_client.go` that vendorer holds in the same
/// blob, and the vendored path.
fn shared_blob() -> (String, String) {
    let c = corpus();
    let am = pair_index(c, "fixtures/alpha", "refs/heads/main");
    let vt = pair_index(c, "fixtures/vendorer", "refs/heads/trunk");
    let oid = &c.blobs[am]["src/http_client.go"];
    let vpath = c.blobs[vt]
        .iter()
        .find(|(_, o)| *o == oid)
        .map(|(p, _)| p.clone())
        .expect("vendorer vendors alpha's http_client.go byte for byte");
    let g = GitRepo::open(&c.manifest.repo("fixtures/alpha").unwrap().mirror_path).unwrap();
    let body = g.blob_reader().unwrap().read(oid).unwrap().unwrap();
    let line = String::from_utf8(body)
        .unwrap()
        .lines()
        .filter(|l| l.trim().len() >= 12)
        .max_by_key(|l| l.trim().len())
        .unwrap()
        .trim()
        .to_string();
    (line, vpath)
}

fn ref_core(rules: &[&str]) -> Core {
    let vis = RefSetVisibility::from_rules([(TARGET, rules)], clock().now()).unwrap();
    core(&corpus().snap, Arc::new(vis), Budgets::default())
}

fn rows(v: &Value) -> Vec<(String, String, String)> {
    v["ok"]["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| {
            (
                r["repo"].as_str().unwrap().to_string(),
                r["ref"].as_str().unwrap().to_string(),
                r["path"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect()
}

#[test]
fn shared_blob_visible_in_one_repo_hidden_in_the_other() {
    let (line, vpath) = shared_blob();
    let alice = ref_core(&["fixtures/*"]);
    let all = call(
        &alice,
        TARGET,
        "search_code",
        &json!({"query": line, "refs": ["refs/**"], "k": null}),
    );
    let all_repos: BTreeSet<String> = rows(&all).into_iter().map(|r| r.0).collect();
    assert!(all_repos.contains("fixtures/alpha") && all_repos.contains("fixtures/vendorer"));

    // Visible in vendorer only: top-1 is vendorer's row, though alpha's
    // occurrence of the same doc sorts first canonically.
    let v = ref_core(&["fixtures/vendorer"]);
    let top = call(&v, TARGET, "search_code", &json!({"query": line, "k": 1}));
    assert_eq!(
        rows(&top),
        vec![(
            "fixtures/vendorer".to_string(),
            "refs/heads/trunk".to_string(),
            vpath.clone()
        )]
    );
    assert_eq!(top["ok"]["complete"], json!(true), "{top}");
    let every = call(
        &v,
        TARGET,
        "search_code",
        &json!({"query": line, "refs": ["refs/**"], "k": null}),
    );
    assert!(
        rows(&every).iter().all(|r| r.0 == "fixtures/vendorer"),
        "{every}"
    );
    let counts = call(
        &v,
        TARGET,
        "search_code",
        &json!({"query": line, "mode": "repo_counts", "refs": ["refs/**"]}),
    );
    let crows: Vec<&Value> = counts["ok"]["results"].as_array().unwrap().iter().collect();
    assert_eq!(crows.len(), 1, "{counts}");
    assert_eq!(crows[0]["repo"], "fixtures/vendorer");
    assert_eq!(crows[0]["file_count"], json!(1));
    let ex = call(
        &v,
        TARGET,
        "explain_query",
        &json!({"query": line, "refs": ["refs/**"]}),
    );
    assert_eq!(ex["ok"]["results"]["candidates"]["docs"], json!(1), "{ex}");
    // The hidden side, by path, answers exactly as a nonexistent repo.
    let hidden = call(
        &v,
        TARGET,
        "read_file",
        &json!({"repo": "fixtures/alpha", "path": "src/http_client.go"}),
    );
    let nope = call(
        &v,
        TARGET,
        "read_file",
        &json!({"repo": "fixtures/nope", "path": "src/http_client.go"}),
    );
    assert_eq!(
        hidden["err"]["error"]["code"], nope["err"]["error"]["code"],
        "{hidden} vs {nope}"
    );
    assert_eq!(
        hidden["text"]
            .as_str()
            .unwrap()
            .replace("fixtures/alpha", "R"),
        nope["text"].as_str().unwrap().replace("fixtures/nope", "R")
    );

    // The other direction: alpha main visible, vendorer hidden.
    let a = ref_core(&["fixtures/alpha@refs/heads/main"]);
    let every = call(
        &a,
        TARGET,
        "search_code",
        &json!({"query": line, "refs": ["refs/**"], "k": null}),
    );
    assert_eq!(
        rows(&every),
        vec![(
            "fixtures/alpha".to_string(),
            "refs/heads/main".to_string(),
            "src/http_client.go".to_string()
        )]
    );
    let g = call(
        &a,
        TARGET,
        "glob",
        &json!({"pattern": "**/http_client.go", "refs": ["refs/**"]}),
    );
    assert!(rows(&g).iter().all(|r| r.0 == "fixtures/alpha"), "{g}");
    assert!(!g.to_string().contains(&vpath), "{g}");
}

/// The §4.2 shadow: bare `feature-x` is ambiguous only when both sides are
/// visible; with one side hidden it resolves silently to the other.
#[test]
fn short_name_shadow_never_reveals_the_hidden_side() {
    let args = json!({"repo": "fixtures/alpha", "ref": "feature-x", "path": "README.md"});
    let both = ref_core(&["fixtures/alpha"]);
    let v = call(&both, TARGET, "read_file", &args);
    assert_eq!(v["err"]["error"]["code"], "ambiguous_ref", "{v}");
    // The same through `search_code`'s `refs`, and through `rev:` in the
    // query (D63 item 8): an error, and the same one.
    let by_refs = call(
        &both,
        TARGET,
        "search_code",
        &json!({"query": "e", "syntax": "zoekt", "refs": ["feature-x"],
                "scope": {"repos": ["fixtures/alpha"]}}),
    );
    assert_eq!(
        by_refs["err"]["error"]["code"], "ambiguous_ref",
        "{by_refs}"
    );
    let by_rev = call(
        &both,
        TARGET,
        "search_code",
        &json!({"query": "rev:feature-x e", "syntax": "zoekt",
                "scope": {"repos": ["fixtures/alpha"]}}),
    );
    assert_eq!(by_rev, by_refs);
    for (rules, want) in [
        (
            ["fixtures/alpha@refs/heads/feature-x"],
            "refs/heads/feature-x",
        ),
        (
            ["fixtures/alpha@refs/tags/feature-x"],
            "refs/tags/feature-x",
        ),
    ] {
        let c = ref_core(&rules);
        let v = call(&c, TARGET, "read_file", &args);
        assert!(v.get("ok").is_some(), "{v}");
        assert_eq!(v["ok"]["results"]["ref"], want, "{v}");
        assert!(!v.to_string().contains("ambiguous"), "{v}");
    }
}

/// The operator README's visibility example parses, and means what it says.
#[test]
fn readme_visibility_example_parses() {
    let readme = include_str!("../README.md");
    let start = readme.find("```json\n").expect("a json block") + 8;
    let end = start + readme[start..].find("```").unwrap();
    let vis = RefSetVisibility::from_json_str(&readme[start..end], clock().now()).unwrap();
    let c = corpus();
    for (who, n) in [
        ("operator@example.test", c.pairs.len()),
        ("reader@example.test", 0),
    ] {
        let v = vis.view(&Principal::user(who), c.snap.as_ref()).unwrap();
        assert_eq!(v.ref_ids().len() as usize, n, "{who}");
    }
}

/// The taint scan bites: alice's answer about the hidden fork's diverged
/// file, checked as if the target had received it, must be rejected.
#[test]
fn taint_scan_rejects_a_hidden_answer() {
    let c = corpus();
    let visible = hiding(|p| p.repo == "fixtures/alpha-fork");
    let taint = Taint::new(c, &visible);
    assert!(!taint.pats.is_empty());
    let alice = ref_core(&["fixtures/*"]);
    // The full ref name, so the (repo, ref) row check passes on the echo and
    // only the content scan can reject the answer.
    let args = json!({"repo": "fixtures/alpha-fork", "ref": "refs/heads/main", "path": "src/http_client.go"});
    let leaked = call(&alice, TARGET, "read_file", &args);
    assert!(leaked.get("ok").is_some(), "{leaked}");
    let caught = std::panic::catch_unwind(|| taint.check(&args, &leaked, "planted"))
        .expect_err("the scan must reject hidden-only content");
    let msg = caught
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| caught.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        msg.contains("which only hidden refs hold"),
        "rejected by the wrong check: {msg}"
    );
    // And the honest answer passes.
    let honest = call(&ref_core(&[]), TARGET, "read_file", &args);
    taint.check(&args, &honest, "honest");
}

// ------------------------------------------------------------ web UI pages

#[path = "support/web.rs"]
mod web;

/// The UI search pages of a case (design `web-ui.md` §8, items 14 and 15,
/// search half): page URLs built from the search battery's D8 strings and
/// rare lines, with the refs, k and lpf variants a browser can send.
fn ui_battery(c: &Corpus) -> Vec<String> {
    let mut qs: Vec<String> = Vec::new();
    for s in &c.searches {
        if s["syntax"] == "zoekt" && s["refs"] == json!(["refs/**"]) {
            qs.push(s["query"].as_str().unwrap().to_string());
        }
    }
    for l in rare_lines(&c.pairs, &c.lines).into_iter().take(12) {
        qs.push(format!(
            "\"{}\"",
            regex::escape(&l).replace('\\', "\\\\").replace('"', "\\\"")
        ));
    }
    let variants: [&str; 9] = [
        "",
        "&refs=refs%2F**",
        "&k=1&refs=refs%2F**",
        "&lpf=all&refs=refs%2F**",
        "&refs=feature-x&refs=refs%2Ftags%2F*",
        "&refs=main&refs=nope",
        "&k=2",
        "&ctx=5&refs=refs%2F**",
        "&ctx=0&lpf=1&refs=refs%2F**",
    ];
    let mut out = Vec::new();
    for (i, q) in qs.iter().enumerate() {
        // Every string with the exhaustive and default variants, and one
        // rotating variant, to keep a pass short.
        for v in [variants[0], variants[1], variants[2 + i % 7]] {
            out.push(format!("/search?q={}{v}", web::enc(q)));
        }
    }
    out.push("/search".into());
    out.push("/search?q=%22%3Cno+such%22".into());
    out
}

fn ui_case(name: &str, visible: &[bool], seed: u64) -> usize {
    ui_case_with(name, visible, seed, &ui_battery(corpus()))
}

/// The UI file pages of a case (design `web-ui.md` §8, items 14–16, file
/// half): every ref of every repo, visible or not, by short and full
/// name; paths that exist on some refs and not others; line ranges, a
/// `from`, a `from` past the end; and commit-pinned links at the ref's
/// own tip (also in upper case), at another ref's tip of the same repo
/// (hidden or not), at a commit that does not exist, and at `feature-x`'s
/// tip for a path only that ref has.
fn ui_file_battery(c: &Corpus) -> Vec<String> {
    let nowhere = "0123456789abcdef0123456789abcdef01234567";
    let fx = &c
        .pairs
        .iter()
        .find(|p| p.repo == "fixtures/alpha" && p.rf == "refs/heads/feature-x")
        .unwrap()
        .commit;
    let e = web::enc;
    let mut out = Vec::new();
    for (i, p) in c.pairs.iter().enumerate() {
        let same: Vec<&Pair> = c.pairs.iter().filter(|q| q.repo == p.repo).collect();
        let other = same[(same.iter().position(|q| q.rf == p.rf).unwrap() + 1) % same.len()];
        let (r, f) = (e(&p.repo), e(&p.rf));
        out.push(format!(
            "/file?repo={r}&ref={}&path=README.md",
            e(short(&p.rf))
        ));
        out.push(format!(
            "/file?repo={r}&ref={f}&path=src%2Ffeature_x.go&lines=2-3"
        ));
        out.push(format!(
            "/file?repo={r}&ref={f}&path=README.md&at={}",
            p.commit
        ));
        out.push(format!(
            "/file?repo={r}&ref={f}&path=README.md&at={}&lines=1",
            other.commit
        ));
        out.push(format!(
            "/file?repo={r}&ref={f}&path=src%2Ffeature_x.go&at={fx}"
        ));
        let rot = match i % 3 {
            0 => format!(
                "/file?repo={r}&ref={f}&path=README.md&at={}",
                p.commit.to_uppercase()
            ),
            1 => format!("/file?repo={r}&ref={f}&path=README.md&at={nowhere}"),
            _ => format!(
                "/file?repo={r}&ref={f}&path=src%2Fhttp_client.go&at={}",
                other.commit
            ),
        };
        out.push(rot);
    }
    for repo in c
        .manifest
        .repos
        .iter()
        .map(|r| r.repo_id.as_str())
        .chain(["fixtures/nope"])
    {
        let r = e(repo);
        out.push(format!("/file?repo={r}&path=README.md"));
        out.push(format!("/file?repo={r}&path=README.md&from=2"));
        out.push(format!("/file?repo={r}&path=README.md&from=999"));
        out.push(format!("/file?repo={r}&path=nope.go"));
        out.push(format!("/file?repo={r}&path=src%2Fmain.go&lines=999"));
    }
    out
}

fn ui_case_with(name: &str, visible: &[bool], seed: u64, urls: &[String]) -> usize {
    ui_case_in(name, visible, seed, urls, Order::Canonical)
}

/// [`ui_case_with`] with both servers' `default_order` set: under
/// `Order::Rank` every page's call is ranked (strict on both sides, see
/// [`core_in`]), next pages follow ranked cursors, and some page must say
/// so.
fn ui_case_in(name: &str, visible: &[bool], seed: u64, urls: &[String], order: Order) -> usize {
    let c = corpus();
    let mut ranked_pages = 0usize;
    // Pages whose order link marks ranked as current.
    let mut order_links = 0usize;
    // Pages whose order link marks canonical as current.
    let mut canonical_links = 0usize;
    // Repo-counts tables compared, each row with its commit cell
    // (rank-ui step 2).
    let mut count_tables = 0usize;
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let eve = random_subset(&mut rng, c.pairs.len());
    let rdir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let rsnap = open_snapshot(&restrict(c, visible), &rdir.path().join("idx"));
    let pdir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let private = open_snapshot(&private_variant(c, visible), &pdir.path().join("idx"));
    let target_rules = rules_of(c, visible);
    let eve_rules = rules_of(c, &eve);
    let t: Vec<&str> = target_rules.iter().map(String::as_str).collect();
    let e: Vec<&str> = eve_rules.iter().map(String::as_str).collect();
    let alice: &[&str] = &["fixtures/*"];
    let taint = Taint::new(c, visible);
    // One explicit public URL for both servers, so cookie names and every
    // origin-derived byte are equal.
    let public = "http://127.0.0.1:7";
    let who = [
        ("tok-target-0000", TARGET, "target@example.test"),
        ("tok-alice-0000", "alice", "alice@example.test"),
        ("tok-eve-0000", "eve", "eve@example.test"),
    ];
    let mut pages = 0;
    // Next pages followed on both sides (lane `search-cursor`).
    let mut next_pages = 0usize;
    for (bi, b) in budget_configs().into_iter().enumerate() {
        let vis = RefSetVisibility::from_rules(
            [(TARGET, &t[..]), ("eve", &e[..]), ("alice", alice)],
            clock().now(),
        )
        .unwrap();
        let asrc = Arc::new(SwappableSource::new(c.snap.clone()));
        let a = core_in(asrc.clone(), Arc::new(vis), b, order);
        let r = core_in(
            Arc::new(StaticSource::new(rsnap.clone())),
            Arc::new(AllVisible::new(clock().now())),
            b,
            order,
        );
        let sa = web::serve(a, web::tokens_for(&who), Some(public), |_| {});
        let sr = web::serve(r, web::tokens_for(&who[..1]), Some(public), |_| {});
        let ca = sa.sign_in(who[0].0);
        let cr = sr.sign_in(who[0].0);
        let others = [sa.sign_in(who[1].0), sa.sign_in(who[2].0)];
        for (i, u) in urls.iter().enumerate() {
            // A private-only publish is live from a third to five sixths of
            // the pass (§17.1).
            if i == urls.len() / 3 {
                asrc.publish(private.clone());
            }
            if i == urls.len() * 5 / 6 {
                asrc.publish(c.snap.clone());
            }
            // Someone else warms A's caches with the same page first.
            sa.get(u, Some(&others[i % 2]), &[]);
            let pa = sa.get(u, Some(&ca), &[]);
            let pr = sr.get(u, Some(&cr), &[]);
            let ctx = format!("{name} budget {bi} {u}");
            assert_eq!(pa.status, pr.status, "{ctx}");
            assert_eq!(pa.header("location"), pr.header("location"), "{ctx}");
            let (ta, tr) = (
                mask_cursors(&web::mask_csrf(&pa.text())),
                mask_cursors(&web::mask_csrf(&pr.text())),
            );
            assert!(ta == tr, "{ctx}: A and R pages differ\nA: {ta}\nR: {tr}");
            // A ranked page names its profile in the panel and marks
            // ranked as its order (rank-ui step 2); both sides are strict,
            // so the byte comparison above covers that text.
            if ta.contains(", ranked (") {
                assert!(ta.contains(", ranked (strict, weights "), "{ctx}: {ta}");
                ranked_pages += 1;
            }
            if ta.contains("<strong aria-current=\"true\">ranked</strong>") {
                order_links += 1;
            }
            if ta.contains("<strong aria-current=\"true\">canonical</strong>") {
                canonical_links += 1;
            }
            if ta.contains("<th scope=\"col\">commit</th>") {
                assert!(
                    ta.contains("<td><span class=\"commit\" title=\""),
                    "{ctx}: {ta}"
                );
                count_tables += 1;
            }
            // The next page (lane `search-cursor`), followed on both sides.
            if let (Some(na), Some(nr)) = (next_link(&pa.text()), next_link(&pr.text())) {
                let (qa, qr) = (sa.get(&na, Some(&ca), &[]), sr.get(&nr, Some(&cr), &[]));
                assert_eq!(qa.status, qr.status, "{ctx} next page");
                let (ta, tr) = (
                    mask_cursors(&web::mask_csrf(&qa.text())),
                    mask_cursors(&web::mask_csrf(&qr.text())),
                );
                assert!(
                    ta == tr,
                    "{ctx}: A and R next pages differ\nA: {ta}\nR: {tr}"
                );
                taint.check(
                    &json!({"url": web::page_text(&web::unescape(u))}),
                    &json!({"page": web::page_text(&qa.text())}),
                    &format!("{ctx} next page"),
                );
                next_pages += 1;
            }
            // Taint scan over the decoded page text: the request's own
            // strings are exempt, as for the JSON tools.
            let asked = web::page_text(&web::unescape(u));
            let q = web::raw_query(u);
            taint.check(
                &json!({"url": asked, "q": q}),
                &json!({"page": web::page_text(&pa.text())}),
                &ctx,
            );
            pages += 1;
        }
    }
    if urls
        .iter()
        .any(|u| u.starts_with("/search?") && u.contains("k=1"))
    {
        assert!(next_pages > 0, "{name}: no next page was followed");
    }
    if urls
        .iter()
        .any(|u| u.starts_with("/search?") && u.contains("select%3Arepo"))
    {
        assert!(
            count_tables > 0,
            "{name}: no repo-counts table was compared"
        );
    }
    match order {
        Order::Rank => {
            assert!(ranked_pages > 0, "{name}: no ranked page");
            assert!(order_links > 0, "{name}: no order link marks ranked");
            assert_eq!(canonical_links, 0, "{name}: an order link marks canonical");
            // The ranked cursor path is the point of the ranked pass.
            assert!(next_pages > 0, "{name}: no ranked next page was followed");
        }
        Order::Canonical => {
            assert_eq!(ranked_pages, 0, "{name}: a ranked page");
            assert_eq!(order_links, 0, "{name}: an order link marks ranked");
            if urls.iter().any(|u| u.starts_with("/search?")) {
                assert!(canonical_links > 0, "{name}: no order link marks canonical");
            }
        }
    }
    pages
}

/// Replace every `cursor=lfc1.…` in a page by `cursor=C` (cursors are
/// random tokens).
fn mask_cursors(html: &str) -> String {
    let pat = "cursor=lfc1.";
    let mut out = String::new();
    let mut rest = html;
    while let Some(i) = rest.find(pat) {
        out.push_str(&rest[..i]);
        out.push_str("cursor=C");
        rest = &rest[i + pat.len() + 22..];
    }
    out.push_str(rest);
    out
}

/// The href of a page's "Next page" link, unescaped.
fn next_link(html: &str) -> Option<String> {
    let pat = "<a rel=\"next\" href=\"";
    let i = html.find(pat)? + pat.len();
    let e = html[i..].find('"')?;
    Some(html[i..i + e].replace("&amp;", "&"))
}

#[test]
fn ui_search_pages_equal_the_oracle() {
    let c = corpus();
    let mut n = 0;
    n += ui_case(
        "ui_default_hidden",
        &hiding(|p| p.repo == "fixtures/alpha" && p.rf == "refs/heads/main"),
        11,
    );
    n += ui_case(
        "ui_fork_hidden",
        &hiding(|p| p.repo == "fixtures/alpha-fork"),
        12,
    );
    n += ui_case(
        "ui_shared_blob_vendorer_hidden",
        &hiding(|p| p.repo == "fixtures/vendorer"),
        13,
    );
    let mut rng = ChaCha8Rng::seed_from_u64(0x00ee_0001);
    let mut v = random_subset(&mut rng, c.pairs.len());
    v[0] = true;
    n += ui_case("ui_random", &v, 14);
    // 32 search strings x 3 variants + 2 = 98 page pairs per pass.
    assert_eq!(n, 98 * 4 * 4, "page pairs: 4 budgets x 4 cases");
}

/// B7 (D83): the same UI search battery with both servers'
/// `default_order = "rank"`, so every page's call is ranked on the UI
/// transport (no `budget_cap`, no `text_args`), and its next pages follow
/// ranked cursors. Strict on both sides (`core_in`): a ranked page must be
/// a function of visible content only.
#[test]
fn ui_ranked_search_pages_equal_the_oracle() {
    let c = corpus();
    let urls = ui_battery(c);
    let mut n = 0;
    n += ui_case_in(
        "ui_ranked_default_hidden",
        &hiding(|p| p.repo == "fixtures/alpha" && p.rf == "refs/heads/main"),
        31,
        &urls,
        Order::Rank,
    );
    n += ui_case_in(
        "ui_ranked_fork_hidden",
        &hiding(|p| p.repo == "fixtures/alpha-fork"),
        32,
        &urls,
        Order::Rank,
    );
    n += ui_case_in(
        "ui_ranked_shared_blob_vendorer_hidden",
        &hiding(|p| p.repo == "fixtures/vendorer"),
        33,
        &urls,
        Order::Rank,
    );
    let mut rng = ChaCha8Rng::seed_from_u64(0x00ee_0003);
    let mut v = random_subset(&mut rng, c.pairs.len());
    v[0] = true;
    n += ui_case_in("ui_ranked_random", &v, 34, &urls, Order::Rank);
    assert_eq!(n, 98 * 4 * 4, "page pairs: 4 budgets x 4 cases");
}

#[test]
fn ui_file_pages_equal_the_oracle() {
    let c = corpus();
    let urls = ui_file_battery(c);
    let per = urls.len();
    let mut n = 0;
    n += ui_case_with(
        "ui_file_default_hidden",
        &hiding(|p| p.repo == "fixtures/alpha" && p.rf == "refs/heads/main"),
        21,
        &urls,
    );
    n += ui_case_with(
        "ui_file_feature_hidden",
        &hiding(|p| p.repo == "fixtures/alpha" && p.rf == "refs/heads/feature-x"),
        22,
        &urls,
    );
    n += ui_case_with(
        "ui_file_fork_hidden",
        &hiding(|p| p.repo == "fixtures/alpha-fork"),
        23,
        &urls,
    );
    let mut rng = ChaCha8Rng::seed_from_u64(0x00ee_0002);
    let mut v = random_subset(&mut rng, c.pairs.len());
    v[0] = true;
    n += ui_case_with("ui_file_random", &v, 24, &urls);
    assert_eq!(n, per * 4 * 4, "page pairs: 4 budgets x 4 cases");
    assert!(per > 80, "{per} file URLs per pass");
}

/// The UI browse pages of a case (design `web-ui.md` §15.6): the
/// repository list with filters, hosts and cursors naming readable,
/// hidden and absent repos; and the directory view of every repo (and one
/// that does not exist) at every ref by short and full name, at no ref,
/// at a ref that does not exist, at the root, a directory, a missing
/// path, a file and a directory only `feature-x` has.
fn ui_browse_battery(c: &Corpus) -> Vec<String> {
    let e = web::enc;
    let mut out: Vec<String> = [
        "/repos",
        "/repos?q=alpha",
        "/repos?q=FORK",
        "/repos?q=nope",
        "/repos?host=fixtures",
        "/repos?host=fixtures&q=e",
        "/repos?host=nope",
        "/repos?after=fixtures%2Falpha",
        "/repos?after=fixtures%2Falpha-fork",
        "/repos?after=fixtures%2Falpha-forj",
        "/repos?after=fixtures%2Fedge",
        "/repos?after=fixtures%2Fnope",
        "/repos?after=a",
        "/repos?q=a&after=fixtures%2Fb",
    ]
    .map(String::from)
    .to_vec();
    let mut repos: Vec<&str> = c
        .manifest
        .repos
        .iter()
        .map(|r| r.repo_id.as_str())
        .collect();
    repos.push("fixtures/nope");
    for repo in repos {
        let r = e(repo);
        let mut refs: Vec<String> = vec![String::new(), "&ref=nope".into()];
        for p in c.pairs.iter().filter(|p| p.repo == repo) {
            refs.push(format!("&ref={}", e(short(&p.rf))));
            refs.push(format!("&ref={}", e(&p.rf)));
        }
        for (i, rf) in refs.iter().enumerate() {
            out.push(format!("/tree?repo={r}{rf}"));
            out.push(format!("/tree?repo={r}{rf}&path=src"));
            // A rotating second path, to keep a pass short.
            let path = ["nope", "README.md", "src%2Fnope", "vendor"][i % 4];
            out.push(format!("/tree?repo={r}{rf}&path={path}"));
        }
        // Slash spellings (redirected before any call) and pins: the
        // commit of every pair of the repo, hidden ones included, and one
        // that exists nowhere (LOW-4).
        out.push(format!("/tree?repo={r}&ref=&path=src"));
        out.push(format!("/tree?repo={r}&path=src%2F"));
        out.push(format!("/tree?repo={r}&path=%2Fsrc"));
        let mut pins: Vec<&str> = c
            .pairs
            .iter()
            .filter(|p| p.repo == repo)
            .map(|p| p.commit.as_str())
            .collect();
        pins.push("0123456789abcdef0123456789abcdef01234567");
        for at in pins {
            out.push(format!("/tree?repo={r}&path=src&at={at}"));
        }
    }
    out
}

#[test]
fn ui_browse_pages_equal_the_oracle() {
    let c = corpus();
    let mut urls = ui_browse_battery(c);
    // R20's compare page: refs by name, and every commit of the corpus
    // (hidden ones and the fork's included) and one that exists nowhere,
    // in each slot. The oracle's index has no hidden ref, so a hidden
    // commit there is as absent as the made-up id.
    let mut ids: Vec<&str> = c.pairs.iter().map(|p| p.commit.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    ids.push("0123456789abcdef0123456789abcdef01234567");
    for repo in ["fixtures/alpha", "fixtures/alpha-fork", "fixtures/nope"] {
        let repo = web::enc(repo);
        for head in ["main", "feature-x", "v1.0"] {
            let comparison = format!("/compare?repo={repo}&base=v0.9&head={head}");
            urls.push(format!("{comparison}&path=src%2Fmain.go"));
            urls.push(comparison);
        }
        for id in &ids {
            urls.push(format!("/compare?repo={repo}&base={id}&head=main"));
            urls.push(format!(
                "/compare?repo={repo}&base=main&head={id}&path=src%2Fmain.go"
            ));
        }
    }
    let per = urls.len();
    let mut n = 0;
    n += ui_case_with(
        "ui_browse_default_hidden",
        &hiding(|p| p.repo == "fixtures/alpha" && p.rf == "refs/heads/main"),
        31,
        &urls,
    );
    n += ui_case_with(
        "ui_browse_feature_hidden",
        &hiding(|p| p.repo == "fixtures/alpha" && p.rf == "refs/heads/feature-x"),
        32,
        &urls,
    );
    n += ui_case_with(
        "ui_browse_fork_hidden",
        &hiding(|p| p.repo == "fixtures/alpha-fork"),
        33,
        &urls,
    );
    n += ui_case_with("ui_browse_nothing", &hiding(|_| true), 34, &urls);
    let mut rng = ChaCha8Rng::seed_from_u64(0x00ee_0003);
    let mut v = random_subset(&mut rng, c.pairs.len());
    v[0] = true;
    n += ui_case_with("ui_browse_random", &v, 35, &urls);
    assert_eq!(n, per * 4 * 5, "page pairs: 4 budgets x 5 cases");
    assert!(per > 60, "{per} browse URLs per pass");
}
