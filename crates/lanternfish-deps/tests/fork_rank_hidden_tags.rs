//! R44: refs a caller cannot see must not move the fork rank they read.
//!
//! The fork rank ([`lanternfish_deps::resolve::upstream_order`]) decides
//! which member of a fork cluster is "the upstream"; clustering unions
//! repos on pinned commits and first-parent roots. Before R44 both were
//! computed once, corpus-wide, from every mirror tag and every pinned ref,
//! and only filtered at query time. Now only pinned refs count, and the
//! graph recomputes the clusters over the refs each caller sees
//! (`query::fork_view`).
//!
//! Corpus: `h/z-up` (upstream) and `h/a-fork` (cloned from it after
//! `v1.0.0`) both publish `npm:dup`; `h/app` depends on it. The repo ids
//! make the last tiebreak favour the fork, so only tag signals keep the
//! upstream first. The caller sees every main branch, the shared
//! `v1.0.0` of both forks and `h/z-up`'s `release-z`.
//!
//! Base: rule 1 ties (both oldest pinned tags are the shared `v1.0.0`),
//! rule 2 ties (`release-z` is not a version), rule 3 favours `h/z-up`
//! (two pinned tags to one). Each variant adds one ref the caller cannot
//! see, and nothing else:
//!
//! 1. `old_mirror_tag`: an unpinned annotated tag on the fork dated 2001
//!    (rule 1);
//! 2. `old_pinned_hidden_tag`: the same tag, pinned but hidden (rule 1);
//! 3. `pinned_hidden_tag`: a pinned hidden `refs/tags/v9.0.0` on the fork
//!    (rule 2);
//! 4. `many_mirror_tags`: three unpinned tags on the fork (rule 3);
//! 5. `many_pinned_hidden_tags`: the same three, pinned but hidden
//!    (rule 3);
//! 6. `hidden_branch`: a pinned hidden `refs/heads/secret` of `h/app` at
//!    the upstream's main commit (clustering on pinned commits).
//!
//! Every answer the caller can get (resolve, dependents, dependencies,
//! publishes, impact; Ok or Err) must be byte-identical to base, and no
//! string of the hidden ref may appear. Both build modes are checked:
//! default branch only, and `--all-refs`.
//!
//! A+/A-: a caller who sees every pinned ref through `Visible::Refs`
//! (the recomputed view) gets exactly the `Visible::All` answer (the
//! stored, build-time view), in every variant; and under `Visible::All`
//! the pinned variants do move the rank, so the signals still work for a
//! caller who can see them.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use lanternfish_core::git::{git_cmd, hardened_git};
use lanternfish_core::{HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_deps::query::{self, Filters, IMPACT_DEFAULT_SCOPES, Visible, parse_coordinate};
use lanternfish_deps::{EcosystemParser, ExtractCache, Limits, resolve, store};
use rusqlite::Connection;

const UP: &str = "h/z-up";
const FORK: &str = "h/a-fork";
const APP: &str = "h/app";

const Y2001: u32 = 978_307_200;
const Y2010: u32 = 1_262_304_000;
const Y2011: u32 = 1_293_840_000;
const Y2012: u32 = 1_325_376_000;
const Y2015: u32 = 1_420_070_400;
const Y2020: u32 = 1_577_836_800;

fn git(dir: &Path, date: u32, args: &[&str], input: &[u8]) -> String {
    let mut cmd = git_cmd(dir);
    let when = format!("@{date} +0000");
    cmd.args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.test")
        .env("GIT_AUTHOR_DATE", &when)
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.test")
        .env("GIT_COMMITTER_DATE", &when)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn init(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    let mut cmd = hardened_git();
    cmd.args(["init", "-q", "--bare"]).arg(dir);
    assert!(cmd.status().unwrap().success());
}

/// A commit holding one `package.json`, on `parent`, at `date`.
fn commit(dir: &Path, date: u32, package_json: &str, parent: Option<&str>) -> String {
    let blob = git(
        dir,
        0,
        &["hash-object", "-w", "--stdin"],
        package_json.as_bytes(),
    );
    let tree = git(
        dir,
        0,
        &["mktree", "-z"],
        format!("100644 blob {blob}\tpackage.json\0").as_bytes(),
    );
    let mut args = vec!["commit-tree", tree.as_str(), "-m", "c"];
    if let Some(p) = parent {
        args.extend(["-p", p]);
    }
    git(dir, date, &args, b"")
}

fn tag(dir: &Path, date: u32, name: &str, commit: &str) {
    git(dir, date, &["tag", "-a", name, "-m", name, commit], b"");
}

fn entry(dir: &Path, name: &str, commit: &str) -> RefEntry {
    RefEntry {
        name: name.into(),
        commit: commit.into(),
        root_tree: git(dir, 0, &["rev-parse", &format!("{commit}^{{tree}}")], b""),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Variant {
    Base,
    OldMirrorTag,
    PinnedHiddenTag,
    ManyMirrorTags,
    HiddenBranch,
    OldPinnedHiddenTag,
    ManyPinnedHiddenTags,
}

const VARIANTS: [Variant; 6] = [
    Variant::OldMirrorTag,
    Variant::OldPinnedHiddenTag,
    Variant::PinnedHiddenTag,
    Variant::ManyMirrorTags,
    Variant::ManyPinnedHiddenTags,
    Variant::HiddenBranch,
];

/// Strings that belong only to the hidden tags of the variants.
const TAINT: &[&str] = &[
    "secret-ancient",
    "v9.0.0",
    "9.0.0",
    "hidden-many",
    "heads/secret",
    "978307200",
    "1577836800",
    "1420070400",
];

struct Built {
    root: PathBuf,
    manifest: Manifest,
}

impl Drop for Built {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn build(v: Variant) -> Built {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("lf-r44-{v:?}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    // Upstream: c0 tagged v1.0.0 (2010).
    let up = root.join("up.git");
    init(&up);
    let c0 = commit(&up, Y2010, r#"{"name": "dup", "version": "1.0.0"}"#, None);
    git(&up, 0, &["update-ref", "refs/heads/main", &c0], b"");
    tag(&up, Y2010, "v1.0.0", &c0);

    // The fork: a mirror clone after v1.0.0, then its own commit.
    let fork = root.join("fork.git");
    let mut cmd = hardened_git();
    cmd.args([
        "-c",
        "protocol.file.allow=always",
        "clone",
        "-q",
        "--mirror",
    ])
    .arg(&up)
    .arg(&fork);
    assert!(cmd.status().unwrap().success());
    let c1f = commit(
        &fork,
        Y2011,
        r#"{"name": "dup", "version": "1.1.0"}"#,
        Some(&c0),
    );
    git(&fork, 0, &["update-ref", "refs/heads/main", &c1f], b"");

    // Upstream moves on: c1u with a pinned, visible, non-version tag (2012).
    let c1u = commit(
        &up,
        Y2012,
        r#"{"name": "dup", "version": "2.0.0"}"#,
        Some(&c0),
    );
    git(&up, 0, &["update-ref", "refs/heads/main", &c1u], b"");
    tag(&up, Y2012, "release-z", &c1u);

    // A dependent.
    let app = root.join("app.git");
    init(&app);
    let a0 = commit(
        &app,
        Y2010,
        r#"{"name": "app", "version": "1.0.0", "dependencies": {"dup": "^1"}}"#,
        None,
    );
    git(&app, 0, &["update-ref", "refs/heads/main", &a0], b"");

    let mut fork_refs = vec![
        entry(&fork, "refs/heads/main", &c1f),
        entry(&fork, "refs/tags/v1.0.0", &c0),
    ];
    match v {
        Variant::Base | Variant::HiddenBranch => {}
        Variant::OldMirrorTag => tag(&fork, Y2001, "secret-ancient", &c0),
        Variant::OldPinnedHiddenTag => {
            tag(&fork, Y2001, "secret-ancient", &c0);
            fork_refs.push(entry(&fork, "refs/tags/secret-ancient", &c0));
        }
        Variant::ManyPinnedHiddenTags => {
            for i in 1..=3 {
                let name = format!("hidden-many-{i}");
                tag(&fork, Y2015, &name, &c1f);
                fork_refs.push(entry(&fork, &format!("refs/tags/{name}"), &c1f));
            }
        }
        Variant::PinnedHiddenTag => {
            tag(&fork, Y2020, "v9.0.0", &c1f);
            fork_refs.push(entry(&fork, "refs/tags/v9.0.0", &c1f));
        }
        Variant::ManyMirrorTags => {
            for i in 1..=3 {
                tag(&fork, Y2015, &format!("hidden-many-{i}"), &c1f);
            }
        }
    }
    fork_refs.sort_by(|a, b| a.name.cmp(&b.name));
    let mut app_refs = vec![entry(&app, "refs/heads/main", &a0)];
    if v == Variant::HiddenBranch {
        // A hidden branch of h/app pinning the upstream's main commit.
        let mut cmd = hardened_git();
        cmd.arg("-C")
            .arg(&app)
            .args(["-c", "protocol.file.allow=always", "fetch", "-q"])
            .arg(&up)
            .arg("refs/heads/main:refs/heads/secret");
        assert!(cmd.status().unwrap().success());
        app_refs.push(entry(&app, "refs/heads/secret", &c1u));
    }

    let repo = |id: &str, dir: &Path, refs: Vec<RefEntry>| RepoEntry {
        repo_id: id.into(),
        host: "h".into(),
        clone_url: format!("https://{id}.git"),
        mirror_path: dir.to_path_buf(),
        hash_algo: HashAlgo::Sha1,
        default_branch: "refs/heads/main".into(),
        refs,
    };
    let manifest = Manifest {
        format_version: 1,
        tier: "r44".into(),
        repos: vec![
            repo(APP, &app, app_refs),
            repo(FORK, &fork, fork_refs),
            repo(
                UP,
                &up,
                vec![
                    entry(&up, "refs/heads/main", &c1u),
                    entry(&up, "refs/tags/release-z", &c1u),
                    entry(&up, "refs/tags/v1.0.0", &c0),
                ],
            ),
        ],
    };
    manifest.validate().unwrap();
    Built { root, manifest }
}

fn graph(m: &Manifest, all_refs: bool) -> Connection {
    let (conn, trouble) = graph_with_trouble(m, all_refs);
    assert!(trouble.is_empty(), "{trouble:?}");
    conn
}

/// The graph, and of which repos some history could not be read.
fn graph_with_trouble(m: &Manifest, all_refs: bool) -> (Connection, Vec<String>) {
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut cache = ExtractCache::default();
    let mut corpus = lanternfish_deps::extract_corpus_with(
        m,
        &[],
        &parsers,
        &Limits::DEFAULT,
        all_refs.then_some(&mut cache),
        |_| {},
    )
    .unwrap();
    let trouble = corpus.history_unavailable.iter();
    let trouble = trouble
        .map(|(repo, why)| format!("{repo}: {why}"))
        .collect();
    let resolved = resolve::resolve(&mut corpus);
    let mut conn = Connection::open_in_memory().unwrap();
    store::write_conn(&mut conn, &corpus, &resolved, &[]).unwrap();
    (conn, trouble)
}

/// The caller: every branch, and the shared `v1.0.0` of both forks.
fn caller() -> Visible {
    Visible::Refs(
        [
            (APP, "refs/heads/main"),
            (FORK, "refs/heads/main"),
            (FORK, "refs/tags/v1.0.0"),
            (UP, "refs/heads/main"),
            (UP, "refs/tags/release-z"),
            (UP, "refs/tags/v1.0.0"),
        ]
        .into_iter()
        .map(|(r, f)| (r.to_string(), f.to_string()))
        .collect::<HashSet<_>>(),
    )
}

fn show<T: serde::Serialize>(r: anyhow::Result<T>) -> String {
    match r {
        Ok(v) => serde_json::to_string(&v).unwrap(),
        Err(e) => format!("ERR {e:#}"),
    }
}

/// A caller who sees every pinned ref of `m`, through `Visible::Refs`.
fn sees_everything(m: &Manifest) -> Visible {
    Visible::Refs(
        m.repos
            .iter()
            .flat_map(|r| r.refs.iter().map(|f| (r.repo_id.clone(), f.name.clone())))
            .collect(),
    )
}

/// The `npm:dup` candidates as `vis` sees them: `(repo, is_fork)`, best
/// first, and the fork clusters.
fn dup_rank(conn: &Connection, vis: &Visible) -> (Vec<(String, bool)>, serde_json::Value) {
    let r: serde_json::Value = serde_json::from_str(&show(query::resolve(
        conn,
        &parse_coordinate("npm:dup").unwrap(),
        vis,
    )))
    .unwrap();
    let c = r["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["repo"].as_str().unwrap().to_string(),
                c["is_fork"].as_bool().unwrap(),
            )
        })
        .collect();
    (c, r["fork_clusters"].clone())
}

/// Every answer the caller can get, labelled.
fn answers(conn: &Connection, vis: &Visible) -> Vec<(String, String)> {
    let dup = parse_coordinate("npm:dup").unwrap();
    let f = Filters::default();
    let mut out = vec![
        (
            "resolve npm:dup".into(),
            show(query::resolve(conn, &dup, vis)),
        ),
        (
            "dependents npm:dup".into(),
            show(query::dependents(conn, &dup, None, &f, vis)),
        ),
    ];
    for r in [APP, FORK, UP] {
        out.push((
            format!("dependencies {r}"),
            show(query::dependencies(conn, r, &f, vis)),
        ));
        out.push((
            format!("publishes {r}"),
            show(query::publishes(conn, r, &f, vis)),
        ));
        out.push((
            format!("impact {r}"),
            show(query::impact(conn, r, &IMPACT_DEFAULT_SCOPES, 8, &f, vis)),
        ));
    }
    out
}

/// Fork-cluster order as stored (corpus-wide), for the positive control.
fn stored_cluster(conn: &Connection) -> Vec<String> {
    let mut st = conn
        .prepare("SELECT repo_id FROM fork_cluster ORDER BY cluster, rank")
        .unwrap();
    st.query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn base_fixture_clusters_with_the_upstream_first() {
    let b = build(Variant::Base);
    for all_refs in [false, true] {
        let conn = graph(&b.manifest, all_refs);
        assert_eq!(stored_cluster(&conn), [UP, FORK], "all_refs={all_refs}");
        for vis in [caller(), Visible::All] {
            let (c, clusters) = dup_rank(&conn, &vis);
            assert_eq!(
                c,
                [(UP.to_string(), false), (FORK.to_string(), true)],
                "all_refs={all_refs}"
            );
            assert_eq!(
                clusters,
                serde_json::json!([[UP, FORK]]),
                "all_refs={all_refs}"
            );
        }
    }
}

/// A+/A-: the recomputed view of a caller who sees every pinned ref equals
/// the stored build-time view (`Visible::All`), in every variant, and the
/// pinned signals still decide for a caller who sees them.
#[test]
fn a_caller_who_sees_every_ref_gets_the_stored_answer() {
    let up_first = vec![(UP.to_string(), false), (FORK.to_string(), true)];
    let fork_first = vec![(FORK.to_string(), false), (UP.to_string(), true)];
    for v in std::iter::once(Variant::Base).chain(VARIANTS) {
        let b = build(v);
        for all_refs in [false, true] {
            let conn = graph(&b.manifest, all_refs);
            let everything = sees_everything(&b.manifest);
            let a = answers(&conn, &Visible::All);
            let r = answers(&conn, &everything);
            for ((label, x), (_, y)) in a.iter().zip(&r) {
                assert_eq!(x, y, "{v:?} all_refs={all_refs}: {label}");
            }
            // Unpinned tags never count; pinned ones do, for whoever sees them.
            let (c, clusters) = dup_rank(&conn, &Visible::All);
            let (want, want_clusters) = match v {
                Variant::Base | Variant::OldMirrorTag | Variant::ManyMirrorTags => {
                    (&up_first, serde_json::json!([[UP, FORK]]))
                }
                Variant::OldPinnedHiddenTag
                | Variant::PinnedHiddenTag
                | Variant::ManyPinnedHiddenTags => (&fork_first, serde_json::json!([[FORK, UP]])),
                Variant::HiddenBranch => (&up_first, serde_json::json!([[UP, FORK, APP]])),
            };
            // With --all-refs, h/app's hidden branch publishes `dup` too
            // (it pins an upstream commit), so it is a third candidate.
            assert_eq!(&c[..2], &want[..], "{v:?} all_refs={all_refs}");
            assert_eq!(clusters, want_clusters, "{v:?} all_refs={all_refs}");
        }
    }
}

fn check(v: Variant) {
    let base = build(Variant::Base);
    let var = build(v);
    let vis = caller();
    let mut failures = Vec::new();
    for all_refs in [false, true] {
        let a = answers(&graph(&base.manifest, all_refs), &vis);
        let b = answers(&graph(&var.manifest, all_refs), &vis);
        for ((label, x), (_, y)) in a.iter().zip(&b) {
            if x != y {
                failures.push(format!(
                    "{v:?} all_refs={all_refs}: {label} differs\n  base:    {x}\n  variant: {y}"
                ));
            }
            for t in TAINT {
                if y.contains(t) {
                    failures.push(format!(
                        "{v:?} all_refs={all_refs}: {label} contains hidden {t:?}: {y}"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn hidden_old_mirror_tag_does_not_move_fork_rank() {
    check(Variant::OldMirrorTag);
}

#[test]
fn hidden_old_pinned_tag_does_not_move_fork_rank() {
    check(Variant::OldPinnedHiddenTag);
}

#[test]
fn pinned_hidden_tag_does_not_move_fork_rank() {
    check(Variant::PinnedHiddenTag);
}

#[test]
fn hidden_mirror_tag_count_does_not_move_fork_rank() {
    check(Variant::ManyMirrorTags);
}

#[test]
fn hidden_pinned_tag_count_does_not_move_fork_rank() {
    check(Variant::ManyPinnedHiddenTags);
}

#[test]
fn hidden_branch_does_not_move_fork_clusters() {
    check(Variant::HiddenBranch);
}

/// Two repos linked **only** by their default branches' first-parent root
/// (no pinned commit in common). The caller sees each repo's `dev` branch
/// (an unrelated orphan that publishes `npm:x`) but neither `main`. With
/// `shared_root`, the two mains descend from one root; without it, each
/// has its own.
fn build_root_pair(shared_root: bool) -> Built {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "lf-r44-root-{shared_root}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let pkg = |v: &str| format!(r#"{{"name": "x", "version": "{v}"}}"#);
    let mut repos = Vec::new();
    for (i, id) in ["h/r1", "h/r2"].into_iter().enumerate() {
        let dir = root.join(format!("r{i}.git"));
        init(&dir);
        // The same root commit (same tree, date and message) in both
        // mirrors, or a different one per repo.
        let r0_date = if shared_root { Y2010 } else { Y2010 + i as u32 };
        let r0 = commit(&dir, r0_date, &pkg("0.0.1"), None);
        let main = commit(&dir, Y2011 + i as u32, &pkg("0.1.0"), Some(&r0));
        let dev = commit(&dir, Y2012 + i as u32, &pkg(&format!("1.{i}.0")), None);
        git(&dir, 0, &["update-ref", "refs/heads/main", &main], b"");
        git(&dir, 0, &["update-ref", "refs/heads/dev", &dev], b"");
        repos.push(RepoEntry {
            repo_id: id.into(),
            host: "h".into(),
            clone_url: format!("https://{id}.git"),
            mirror_path: dir.clone(),
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs: vec![
                entry(&dir, "refs/heads/dev", &dev),
                entry(&dir, "refs/heads/main", &main),
            ],
        });
    }
    let manifest = Manifest {
        format_version: 1,
        tier: "r44-root".into(),
        repos,
    };
    manifest.validate().unwrap();
    Built { root, manifest }
}

/// The first-parent root is read from the default branch, so it counts
/// only for a caller who sees that branch: a caller who sees only `dev`
/// gets the same answers whether or not the hidden mains share a root.
#[test]
fn a_hidden_default_branch_root_does_not_cluster() {
    let shared = build_root_pair(true);
    let apart = build_root_pair(false);
    let dev_only = Visible::Refs(
        [("h/r1", "refs/heads/dev"), ("h/r2", "refs/heads/dev")]
            .into_iter()
            .map(|(r, f)| (r.to_string(), f.to_string()))
            .collect(),
    );
    let x = parse_coordinate("npm:x").unwrap();
    for all_refs in [false, true] {
        let s = graph(&shared.manifest, all_refs);
        let a = graph(&apart.manifest, all_refs);
        // Positive control: with every ref visible, the shared root
        // clusters the two (and the separate roots do not).
        let all_s = show(query::resolve(&s, &x, &Visible::All));
        let all_a = show(query::resolve(&a, &x, &Visible::All));
        assert!(
            all_s.contains(r#""fork_clusters":[["h/r1","h/r2"]]"#),
            "{all_s}"
        );
        assert!(!all_a.contains("fork_clusters"), "{all_a}");
        let everything = sees_everything(&shared.manifest);
        assert_eq!(show(query::resolve(&s, &x, &everything)), all_s);
        if !all_refs {
            // Only default branches are extracted: `dev` publishes nothing.
            continue;
        }
        let on_s = show(query::resolve(&s, &x, &dev_only));
        let on_a = show(query::resolve(&a, &x, &dev_only));
        assert!(on_s.contains(r#""repo":"h/r2""#), "{on_s}");
        assert_eq!(
            on_s, on_a,
            "a hidden default branch's root clustered the repos"
        );
        assert!(
            !on_s.contains("fork_clusters") && !on_s.contains(r#""is_fork":true"#),
            "{on_s}"
        );
    }
}

/// What is told if a ref cannot be read of which the ranking makes use.
const NOTE: &str = "fork_rank_incomplete";

/// The object `id` of `dir`, no longer there or no longer readable.
fn damage(dir: &Path, id: &str, missing: bool) {
    let file = dir.join("objects").join(&id[..2]).join(&id[2..]);
    std::fs::remove_file(&file).unwrap();
    if !missing {
        std::fs::write(&file, b"no object").unwrap();
    }
}

/// Commit `id` of the upstream's ref `name`.
fn upstream_commit(b: &Built, name: &str) -> String {
    let refs = &b.manifest.repos[2].refs;
    refs.iter().find(|r| r.name == name).unwrap().commit.clone()
}

/// The base with one more pinned tag of the upstream, `refs/tags/other`.
fn with_a_tag(kind: &str) -> Built {
    let mut b = build(Variant::Base);
    let up = b.root.join("up.git");
    let main = upstream_commit(&b, "refs/heads/main");
    let json = r#"{"name": "dup", "version": "3.0.0"}"#;
    let mut id = commit(&up, Y2015, json, Some(&main));
    let odd = |id: &str, tag: &str| {
        let tree = git(&up, 0, &["rev-parse", &format!("{id}^{{tree}}")], b"");
        let tag = git(&up, 0, &["rev-parse", tag], b"");
        let who = format!("t <t@example.test> {Y2015} +0000");
        let text = format!("tree {tree}\nparent {tag}\nauthor {who}\ncommitter {who}\n\nc\n");
        let args = ["hash-object", "-t", "commit", "-w", "--stdin"];
        git(&up, 0, &args, text.as_bytes())
    };
    if kind == "together" {
        id = odd(&id, "refs/tags/v1.0.0");
    }
    if kind.contains("tag") {
        tag(&up, Y2015, "other", &id);
    } else {
        git(&up, 0, &["update-ref", "refs/tags/other", &id], b"");
    }
    let refs = &mut b.manifest.repos[2].refs;
    refs.push(entry(&up, "refs/tags/other", &id));
    refs.sort_by(|a, b| a.name.cmp(&b.name));
    if kind == "gone" {
        git(&up, 0, &["update-ref", "-d", "refs/tags/other"], b"");
        tag(&up, Y2015, "other/a", &id);
        let below = odd(&id, "refs/tags/other/a");
        git(&up, 0, &["update-ref", "refs/tags/other/b", &below], b"");
    } else if kind != "together" {
        let object = match kind.starts_with("tag") {
            true => git(&up, 0, &["rev-parse", "refs/tags/other"], b""),
            false => id,
        };
        damage(&up, &object, kind.ends_with("missing"));
    }
    b
}

/// Each tag counts by itself. One that cannot be read changes nothing for who
/// does not see it; who sees it is told that the ranking is not certain, and the
/// other tags count as before.
#[test]
fn a_tag_that_cannot_be_read_changes_only_what_is_told_of_it() {
    let base = build(Variant::Base);
    for all_refs in [false, true] {
        let absent = answers(&graph(&base.manifest, all_refs), &caller());
        for kind in [
            "commit missing",
            "commit corrupt",
            "commit of a tag object missing",
            "commit of a tag object corrupt",
            "tag object missing",
            "tag object corrupt",
            "together",
            "gone",
        ] {
            let b = with_a_tag(kind);
            let (conn, trouble) = graph_with_trouble(&b.manifest, all_refs);
            let hidden = answers(&conn, &caller());
            for (h, a) in hidden.iter().zip(&absent) {
                assert_eq!(h, a, "a hidden tag, {kind}, all refs: {all_refs}");
            }
            assert!(hidden.iter().all(|(_, a)| !a.contains(NOTE)));

            let unread = !["together", "gone"].contains(&kind);
            let named = |t: &String| t.starts_with(UP) && t.contains("refs/tags/other");
            assert_eq!(
                trouble.iter().filter(|t| named(t)).count(),
                usize::from(unread)
            );
            assert_eq!(trouble.len(), usize::from(unread), "{trouble:?}");
            for vis in [Visible::All, sees_everything(&b.manifest)] {
                let (rank, _) = dup_rank(&conn, &vis);
                let want = [(UP.to_string(), false), (FORK.to_string(), true)];
                assert_eq!(rank, want, "{kind}");
                for (what, answer) in answers(&conn, &vis) {
                    let ranked = [
                        "resolve npm:dup",
                        "dependents npm:dup",
                        "dependencies h/app",
                    ];
                    let told = unread && ranked.contains(&what.as_str());
                    assert_eq!(answer.contains(NOTE), told, "{kind} {what}: {answer}");
                }
            }
        }
    }
}

/// A default branch whose root cannot be read takes nothing from the tags of its
/// repository, and is told of only to who sees it.
#[test]
fn a_default_branch_that_cannot_be_read_changes_only_what_is_told_of_it() {
    let made = |missing: bool| {
        let mut b = build(Variant::Base);
        let up = b.root.join("up.git");
        let main = upstream_commit(&b, "refs/heads/main");
        let json = r#"{"name": "dup", "version": "2.0.0"}"#;
        let below = commit(&up, Y2015, json, Some(&main));
        let top = commit(&up, Y2020, json, Some(&below));
        git(&up, 0, &["update-ref", "refs/heads/main", &top], b"");
        let refs = &mut b.manifest.repos[2].refs;
        let main = refs.iter_mut().find(|r| r.name == "refs/heads/main");
        *main.unwrap() = entry(&up, "refs/heads/main", &top);
        if missing {
            damage(&up, &below, true);
        }
        b
    };
    let (whole, broken) = (made(false), made(true));
    let before = graph(&whole.manifest, true);
    let (after, trouble) = graph_with_trouble(&broken.manifest, true);
    assert_eq!(trouble.len(), 1, "{trouble:?}");
    let Visible::Refs(mut refs) = caller() else {
        unreachable!()
    };
    refs.remove(&(UP.to_string(), "refs/heads/main".to_string()));
    let vis = Visible::Refs(refs);
    let (hidden, want) = (answers(&after, &vis), answers(&before, &vis));
    for (h, w) in hidden.iter().zip(&want) {
        assert_eq!(h, w);
        assert!(!h.1.contains(NOTE), "{h:?}");
    }
    let (rank, _) = dup_rank(&after, &vis);
    assert_eq!(rank[0], (UP.to_string(), false));
    for vis in [Visible::All, caller()] {
        let told = answers(&after, &vis);
        assert!(told[0].1.contains(NOTE), "{:?}", told[0]);
    }
}

/// A default branch that cannot be read can belong to any group: who sees it is
/// told so with each candidate, also of repositories that share no pinned commit
/// with it. Who does not see it gets the answers of a graph without it.
#[test]
fn who_sees_a_default_branch_that_cannot_be_read_is_told_with_each_candidate() {
    let mut b = build(Variant::Base);
    let up = b.root.join("up.git");
    let main = upstream_commit(&b, "refs/heads/main");
    let json = r#"{"name": "else", "version": "2.0.0"}"#;
    let below = commit(&up, Y2015, json, Some(&main));
    let top = commit(&up, Y2020, json, Some(&below));
    git(&up, 0, &["update-ref", "refs/heads/main", &top], b"");
    b.manifest.repos[2].refs = vec![entry(&up, "refs/heads/main", &top)];
    let mut absent = b.manifest.clone();
    absent.repos.truncate(2);
    damage(&up, &below, true);
    let sees = |repos: &[&str]| {
        let main = |r: &&str| (r.to_string(), "refs/heads/main".to_string());
        Visible::Refs(repos.iter().map(main).collect())
    };
    for all_refs in [false, true] {
        let (conn, trouble) = graph_with_trouble(&b.manifest, all_refs);
        assert_eq!(trouble.len(), 1, "{trouble:?}");
        for vis in [Visible::All, sees(&[FORK, UP])] {
            let (rank, _) = dup_rank(&conn, &vis);
            assert!(!rank.is_empty() && rank.iter().all(|(repo, _)| repo != UP));
            let told = answers(&conn, &vis);
            assert!(told[0].1.contains(NOTE), "{:?}", told[0]);
        }
        let vis = sees(&[FORK]);
        let want = answers(&graph(&absent, all_refs), &vis);
        for (h, w) in answers(&conn, &vis).iter().zip(&want) {
            assert_eq!(h, w, "all refs: {all_refs}");
            assert!(!h.1.contains(NOTE), "{h:?}");
        }
    }
}

/// A graph that has lost a table of the fork ranking is not answered from as one
/// without forks: every answer that would read the table is an error, for a
/// caller of some refs and for one who sees all. A graph of an older layout is
/// refused when it is opened, so here the table goes away under an open graph.
#[test]
fn a_graph_without_a_table_of_the_ranking_is_not_answered_from() {
    let b = build(Variant::Base);
    for table in ["fork_ref", "fork_repo"] {
        let conn = graph(&b.manifest, false);
        conn.execute_batch(&format!("DROP TABLE {table};")).unwrap();
        for vis in [caller(), Visible::All] {
            let told = answers(&conn, &vis);
            assert!(
                told[0].1.starts_with("ERR ") && told[0].1.contains(table),
                "without {table}: {:?}",
                told[0]
            );
            for (what, a) in &told {
                assert!(
                    a.starts_with("ERR ") || !a.contains("\"candidates\""),
                    "without {table}, {what}: {a}"
                );
            }
        }
    }
}
