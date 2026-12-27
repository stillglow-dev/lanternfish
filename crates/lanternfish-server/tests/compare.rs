//! `compare_revisions` end to end on the synthetic fixtures (design §17.5).
//!
//! This test's own copy of the fixtures adds:
//! - `fixtures/edge@refs/heads/next`, a commit over edge's `main` that
//!   changes every kind of entry (binary, too large, symlink, gitlink, mode
//!   only, type change, file to directory, a non-UTF-8 path, a long line, a
//!   1,000-line file);
//! - **fork-shared objects**: `objects/info/alternates` in both directions
//!   between `alpha` and `alpha-fork`, as a code host's fork network does,
//!   so each mirror "has" the other's private commits;
//! - a dangling commit in alpha that no ref names (pushed and deleted).
//!
//! Truth is computed independently from `ls-tree -r` of both trees.
//! Leak checks: hidden-only, fork-shared, dangling, tag, tree, blob and
//! random ids answer alike; the restricted oracle (bob's whole battery on
//! the full index equals an index of only his refs); foreign, expired and
//! garbage cursors answer alike; a revocation applies between pages.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use lanternfish_core::git::git_cmd;
use lanternfish_core::{Engine, EntryMode, GitRepo, Manifest, RefEntry, SkipRules, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::diff::{MirrorDiff, RevisionDiff, TreeDiff};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, RepoInfo, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::trees::reason_name;
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility, VisibleView};
use serde_json::{Value, json};

const BOB: &[&str] = &[
    "fixtures/*",
    "!fixtures/alpha-fork",
    "!fixtures/alpha@refs/heads/feature-x",
];
const CAROL: &[&str] = &["fixtures/alpha@refs/heads/main"];
const ALICE: &[&str] = &["fixtures/*"];
const RANDOM: &str = "0123456789abcdef0123456789abcdef01234567";

fn bob_sees(repo: &str, rf: &str) -> bool {
    repo.starts_with("fixtures/")
        && repo != "fixtures/alpha-fork"
        && !(repo == "fixtures/alpha" && rf == "refs/heads/feature-x")
}

struct Fixture {
    _dir: tempfile::TempDir,
    m: Manifest,
    full: Arc<dyn IndexSnapshot>,
    bob: Arc<dyn IndexSnapshot>,
    /// A commit in alpha's object store that no ref names.
    dangling: String,
}

/// Run git in `dir` with optional stdin and extra env; stdout.
fn git(dir: &Path, args: &[&OsStr], input: Option<&[u8]>, env: &[(&str, &OsStr)]) -> Vec<u8> {
    let mut cmd = git_cmd(dir);
    cmd.args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    if let Some(i) = input {
        use std::io::Write;
        child.stdin.take().unwrap().write_all(i).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn s(x: &str) -> &OsStr {
    OsStr::new(x)
}

fn trimmed(v: Vec<u8>) -> String {
    String::from_utf8(v).unwrap().trim().to_string()
}

fn ident() -> Vec<(&'static str, &'static OsStr)> {
    vec![
        ("GIT_AUTHOR_NAME", s("T")),
        ("GIT_AUTHOR_EMAIL", s("t@example.test")),
        ("GIT_AUTHOR_DATE", s("@1700000000 +0000")),
        ("GIT_COMMITTER_NAME", s("T")),
        ("GIT_COMMITTER_EMAIL", s("t@example.test")),
        ("GIT_COMMITTER_DATE", s("@1700000000 +0000")),
    ]
}

/// `(path, Some((mode, content)))`, or `(path, None)` to delete.
type Edit<'a> = (&'a [u8], Option<(&'a str, Vec<u8>)>);

/// Commit `edits` over `parent` in `dir` and point `name` at it. An edit
/// is `(path, Some((mode, content)))` or `(path, None)` to delete; a
/// gitlink's content is its commit id.
fn commit_edits(dir: &Path, parent: &str, name: &str, edits: &[Edit<'_>]) -> RefEntry {
    let index = dir.join(format!("tmp-{}.index", name.replace('/', "-")));
    // update-index wants a work tree; an empty one is never read.
    let wt = dir.join(format!("tmp-{}.wt", name.replace('/', "-")));
    std::fs::create_dir_all(&wt).unwrap();
    let ienv = [
        ("GIT_INDEX_FILE", index.as_os_str()),
        ("GIT_WORK_TREE", wt.as_os_str()),
    ];
    git(dir, &[s("read-tree"), s(parent)], None, &ienv);
    for (path, e) in edits {
        let p = OsStr::from_bytes(path);
        match e {
            None => {
                git(
                    dir,
                    &[s("update-index"), s("--force-remove"), s("--"), p],
                    None,
                    &ienv,
                );
            }
            Some((mode, content)) => {
                let oid = if *mode == "160000" {
                    String::from_utf8(content.clone()).unwrap()
                } else {
                    trimmed(git(
                        dir,
                        &[s("hash-object"), s("-w"), s("--stdin")],
                        Some(content),
                        &[],
                    ))
                };
                let mut info = format!("{mode},{oid},").into_bytes();
                info.extend_from_slice(path);
                git(
                    dir,
                    &[
                        s("update-index"),
                        s("--add"),
                        s("--cacheinfo"),
                        OsStr::from_bytes(&info),
                    ],
                    None,
                    &ienv,
                );
            }
        }
    }
    let tree = trimmed(git(dir, &[s("write-tree")], None, &ienv));
    std::fs::remove_file(&index).unwrap();
    std::fs::remove_dir(&wt).unwrap();
    let commit = trimmed(git(
        dir,
        &[
            s("commit-tree"),
            s(&tree),
            s("-p"),
            s(parent),
            s("-m"),
            s(name),
        ],
        None,
        &ident(),
    ));
    git(dir, &[s("update-ref"), s(name), s(&commit)], None, &[]);
    RefEntry {
        name: name.to_string(),
        commit,
        root_tree: tree,
    }
}

fn mirror<'a>(m: &'a Manifest, repo: &str) -> &'a Path {
    &m.repo(repo).unwrap().mirror_path
}

fn tip(m: &Manifest, repo: &str, rf: &str) -> RefEntry {
    m.repo(repo)
        .unwrap()
        .refs
        .iter()
        .find(|r| r.name == rf)
        .unwrap()
        .clone()
}

fn restrict(m: &Manifest, keep: fn(&str, &str) -> bool) -> Manifest {
    let mut r = m.clone();
    for repo in &mut r.repos {
        let id = repo.repo_id.clone();
        repo.refs.retain(|rf| keep(&id, &rf.name));
    }
    r.repos.retain(|repo| !repo.refs.is_empty());
    r.validate().unwrap();
    r
}

fn build(m: &Manifest, dir: &Path) -> Arc<dyn IndexSnapshot> {
    std::fs::create_dir_all(dir).unwrap();
    SpikeEngine::legacy_d2().index(m, dir).unwrap();
    Arc::new(SpikeSnapshot::open(m, dir, 1).unwrap())
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let mut m = fixtures::build(&dir.path().join("fixtures")).unwrap();

        // edge@next: every kind of change.
        let edge = mirror(&m, "fixtures/edge").to_path_buf();
        let main = tip(&m, "fixtures/edge", "refs/heads/main");
        let big: String = (0..1000).map(|i| format!("line {i}\n")).collect();
        let mut long = vec![b'x'; 100_000];
        long.extend_from_slice(b"\nappended\n");
        let edits: Vec<Edit<'_>> = vec![
            (
                b"binary.bin",
                Some(("100644", b"\x00\x01changed\x00".to_vec())),
            ),
            (
                b"too_large.txt",
                Some(("100644", vec![b'y'; (1 << 20) + 5])),
            ),
            (
                b"crlf.txt",
                Some(("100644", b"one\r\nTWO\r\nthree\r\n".to_vec())),
            ),
            (
                b"literal/{a,b}*.patch",
                Some(("100644", b"chosen file\n".to_vec())),
            ),
            (
                b"literal/another.patch",
                Some(("100644", b"sibling file\n".to_vec())),
            ),
            (b"dangling_link", Some(("120000", b"elsewhere".to_vec()))),
            (
                b"script.sh",
                Some(("100644", {
                    let g = GitRepo::open(&edge).unwrap();
                    let e = g.ls_tree(&main.root_tree).unwrap();
                    let oid = &e.iter().find(|x| x.path == b"script.sh").unwrap().oid;
                    g.blob_reader().unwrap().read(oid).unwrap().unwrap()
                })),
            ),
            (
                b"no_trailing_newline.txt",
                Some(("100644", b"now it ends\n".to_vec())),
            ),
            (b"empty.txt", None),
            (
                b"added/new.go",
                Some(("100644", b"package added\n\nfunc New() {}\n".to_vec())),
            ),
            (
                b"vendor/submodule",
                Some((
                    "160000",
                    b"2222222222222222222222222222222222222222".to_vec(),
                )),
            ),
            (b"link_to_crlf", Some(("100644", b"now a file\n".to_vec()))),
            (b"bad-\xff.txt", Some(("100644", b"still bad\n".to_vec()))),
            (b"long_line.txt", Some(("100644", long))),
            (b"punct.go", None),
            (
                b"punct.go/inner.txt",
                Some(("100644", b"a dir now\n".to_vec())),
            ),
            (b"big.txt", Some(("100644", big.into_bytes()))),
            (
                "ünï/ć.txt".as_bytes(),
                Some(("100644", b"unicode path\n".to_vec())),
            ),
        ];
        let next = commit_edits(&edge, &main.commit, "refs/heads/next", &edits);
        let r = m
            .repos
            .iter_mut()
            .find(|r| r.repo_id == "fixtures/edge")
            .unwrap();
        r.refs.push(next);
        r.refs.sort_by(|a, b| a.name.cmp(&b.name));

        // A commit pushed to alpha and deleted again: only its objects stay.
        let alpha = mirror(&m, "fixtures/alpha").to_path_buf();
        let amain = tip(&m, "fixtures/alpha", "refs/heads/main");
        let dangling = trimmed(git(
            &alpha,
            &[
                s("commit-tree"),
                s(&amain.root_tree),
                s("-p"),
                s(&amain.commit),
                s("-m"),
                s("secret"),
            ],
            None,
            &ident(),
        ));

        // Fork-shared objects, both directions.
        let fork = mirror(&m, "fixtures/alpha-fork").to_path_buf();
        for (a, b) in [(&alpha, &fork), (&fork, &alpha)] {
            let objs = std::fs::canonicalize(b.join("objects")).unwrap();
            std::fs::create_dir_all(a.join("objects/info")).unwrap();
            std::fs::write(
                a.join("objects/info/alternates"),
                format!("{}\n", objs.display()),
            )
            .unwrap();
        }
        m.validate().unwrap();
        Fixture {
            full: build(&m, &dir.path().join("full")),
            bob: build(&restrict(&m, bob_sees), &dir.path().join("bob")),
            m,
            dangling,
            _dir: dir,
        }
    })
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::fixed())
}

fn rules() -> RefSetVisibility {
    RefSetVisibility::from_rules(
        [("alice", ALICE), ("bob", BOB), ("carol", CAROL)],
        clock().now(),
    )
    .unwrap()
}

fn core_with(
    snap: &Arc<dyn IndexSnapshot>,
    vis: Arc<dyn Visibility>,
    budgets: Budgets,
    clock: Arc<ManualClock>,
) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        vis,
        clock,
        CoreConfig {
            budgets,
            ..Default::default()
        },
    )
}

fn ref_sets(budgets: Budgets) -> Core {
    core_with(&fixture().full, Arc::new(rules()), budgets, clock())
}

fn call(core: &Core, who: &str, args: &Value) -> Value {
    match tools::call(
        core,
        &Principal::user(who),
        "compare_revisions",
        args,
        CancelToken::new(),
    ) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

fn ok(v: &Value) -> &Value {
    assert!(v.get("ok").is_some(), "expected success, got {v}");
    &v["ok"]
}

fn err_code(v: &Value) -> &str {
    v["err"]["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an error, got {v}"))
}

/// Follow cursors from `args` to the end; every page.
fn pages(core: &Core, who: &str, args: &Value) -> Vec<Value> {
    let mut out = vec![call(core, who, args)];
    while let Some(c) = out.last().unwrap()["ok"]["results"]["cursor"].as_str() {
        assert!(out.len() < 10_000, "no progress");
        let mut a = args.clone();
        a["cursor"] = json!(c);
        out.push(call(core, who, &a));
    }
    out
}

/// One change, as the tool and as the truth spell it.
type Change = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn change_of(row: &Value) -> Change {
    let o = |k: &str| row[k].as_str().map(String::from);
    (
        row["path"].as_str().unwrap().to_string(),
        row["status"].as_str().unwrap().to_string(),
        o("old_mode"),
        o("new_mode"),
        o("old_blob"),
        o("new_blob"),
    )
}

fn ls(dir: &Path, tree: &str) -> BTreeMap<Vec<u8>, (String, String)> {
    let g = GitRepo::open(dir).unwrap();
    g.ls_tree(tree)
        .unwrap()
        .into_iter()
        .map(|e| {
            let mode = match e.mode {
                EntryMode::Regular => "100644".to_string(),
                EntryMode::Executable => "100755".to_string(),
                EntryMode::Symlink => "120000".to_string(),
                EntryMode::Gitlink => "160000".to_string(),
                other => panic!("unexpected mode {other:?}"),
            };
            (e.path, (mode, e.oid))
        })
        .collect()
}

fn mode_type(m: &str) -> &str {
    match m {
        "100644" | "100755" => "file",
        other => other,
    }
}

/// `(UTF-8 changes in bytewise order, non-UTF-8 count)` from two `ls-tree
/// -r` listings.
fn truth(dir: &Path, base: &str, head: &str) -> (Vec<Change>, u64) {
    let (a, b) = (ls(dir, base), ls(dir, head));
    let paths: BTreeSet<&Vec<u8>> = a.keys().chain(b.keys()).collect();
    let mut out = Vec::new();
    let mut non_utf8 = 0;
    for p in paths {
        let (o, n) = (a.get(p), b.get(p));
        if o == n {
            continue;
        }
        let status = match (o, n) {
            (None, Some(_)) => "A",
            (Some(_), None) => "D",
            (Some(x), Some(y)) if mode_type(&x.0) == mode_type(&y.0) => "M",
            _ => "T",
        };
        let Ok(path) = String::from_utf8(p.clone()) else {
            non_utf8 += 1;
            continue;
        };
        out.push((
            path,
            status.to_string(),
            o.map(|x| x.0.clone()),
            n.map(|x| x.0.clone()),
            o.map(|x| x.1.clone()),
            n.map(|x| x.1.clone()),
        ));
    }
    (out, non_utf8)
}

fn skip_count(env: &Value, reason: &str) -> u64 {
    env["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == reason)
        .map(|s| s["count"].as_u64().unwrap_or(0))
        .sum()
}

#[test]
fn diff_equals_ls_tree_for_every_pair_of_visible_tips() {
    let f = fixture();
    let c = ref_sets(Budgets::default());
    let mut seen_statuses = BTreeSet::new();
    for repo in &f.m.repos {
        for b in &repo.refs {
            for h in &repo.refs {
                let (want, non_utf8) = truth(&repo.mirror_path, &b.root_tree, &h.root_tree);
                for (bs, hs) in [(&b.name, &h.name), (&b.commit, &h.commit)] {
                    let v = call(
                        &c,
                        "alice",
                        &json!({"repo": repo.repo_id, "base": bs, "head": hs, "k": 10_000}),
                    );
                    let env = ok(&v);
                    let r = &env["results"];
                    let got: Vec<Change> = r["changes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(change_of)
                        .collect();
                    assert_eq!(got, want, "{} {bs}..{hs}", repo.repo_id);
                    assert_eq!(r["change_count"], json!(want.len()));
                    assert_eq!(r["base"]["commit"], json!(b.commit));
                    assert_eq!(r["head"]["commit"], json!(h.commit));
                    assert_eq!(r["base"].get("ref").is_some(), bs == &b.name);
                    assert!(r.get("cursor").is_none());
                    assert_eq!(skip_count(env, "non_utf8_path"), non_utf8);
                    assert_eq!(env["complete"], json!(non_utf8 == 0), "{v}");
                    seen_statuses.extend(got.iter().map(|g| g.1.clone()));
                }
            }
        }
    }
    let all: BTreeSet<String> = ["A", "D", "M", "T"].map(String::from).into();
    assert_eq!(seen_statuses, all);
}

/// Apply a unified patch (hunks only, as the tool writes it) to `old`.
fn apply(old: &[u8], patch: &str) -> Vec<u8> {
    const NO_NL: &str = "\\ No newline at end of file";
    let a: Vec<&[u8]> = old.split_inclusive(|&c| c == b'\n').collect();
    let mut out: Vec<u8> = Vec::new();
    let mut pos = 0usize;
    let pl: Vec<&str> = patch.split('\n').filter(|l| !l.is_empty()).collect();
    let mut i = 0;
    while i < pl.len() {
        let h = pl[i];
        assert!(h.starts_with("@@ -") && h.ends_with(" @@"), "{h}");
        let old_range = h[4..].split(' ').next().unwrap();
        let (start, len) = match old_range.split_once(',') {
            Some((s, l)) => (s.parse::<usize>().unwrap(), l.parse::<usize>().unwrap()),
            None => (old_range.parse().unwrap(), 1),
        };
        let first = if len == 0 { start } else { start - 1 };
        assert!(first >= pos, "hunks out of order");
        while pos < first {
            out.extend_from_slice(a[pos]);
            pos += 1;
        }
        i += 1;
        while i < pl.len() && !pl[i].starts_with("@@ ") {
            let l = pl[i];
            let nonl = pl.get(i + 1) == Some(&NO_NL);
            let body = &l[1..];
            match &l[..1] {
                " " | "-" => {
                    let want = a[pos];
                    assert_eq!(want.strip_suffix(b"\n").unwrap_or(want), body.as_bytes());
                    assert_eq!(nonl, !want.ends_with(b"\n"));
                    if l.starts_with(' ') {
                        out.extend_from_slice(want);
                    }
                    pos += 1;
                }
                "+" => {
                    out.extend_from_slice(body.as_bytes());
                    if !nonl {
                        out.push(b'\n');
                    }
                }
                other => panic!("bad patch line {other:?}"),
            }
            i += if nonl { 2 } else { 1 };
        }
    }
    while pos < a.len() {
        out.extend_from_slice(a[pos]);
        pos += 1;
    }
    out
}

fn kind_reason(mode: &str) -> Option<&'static str> {
    match mode {
        "100644" | "100755" => None,
        "120000" => Some("symlink"),
        "160000" => Some("submodule"),
        _ => Some("unsupported_mode"),
    }
}

#[test]
fn patches_apply_and_path_only_sides_say_why() {
    let f = fixture();
    let c = ref_sets(Budgets::default());
    let mut reasons: BTreeMap<String, u64> = BTreeMap::new();
    let (mut applied, mut cut, mut cut_bytes) = (0, 0, 0);
    let pairs = [
        ("fixtures/edge", "main", "next"),
        ("fixtures/edge", "next", "main"),
        ("fixtures/alpha", "v0.9", "feature-x"),
        ("fixtures/alpha", "release-1.0", "main"),
        ("fixtures/alpha-fork", "release-1.0", "main"),
    ];
    for (repo, b, h) in pairs {
        let dir = mirror(&f.m, repo);
        let g = GitRepo::open(dir).unwrap();
        let mut rd = g.blob_reader().unwrap();
        let v = call(
            &c,
            "alice",
            &json!({"repo": repo, "base": b, "head": h, "patch": true, "k": 10_000}),
        );
        let env = ok(&v);
        let mut page_reasons: BTreeMap<String, u64> = BTreeMap::new();
        for row in env["results"]["changes"].as_array().unwrap() {
            let path = row["path"].as_str().unwrap();
            let side = |m: &str, o: &str| -> (String, Option<String>) {
                (
                    row[m].as_str().unwrap_or("").to_string(),
                    row[o].as_str().map(String::from),
                )
            };
            let sides = [side("old_mode", "old_blob"), side("new_mode", "new_blob")];
            let mut want: Option<&'static str> = None;
            for (mode, oid) in &sides {
                if oid.is_some() && want.is_none() {
                    want = kind_reason(mode);
                }
            }
            let mut content = Vec::new();
            for (mode, oid) in &sides {
                content.push(match oid {
                    Some(o) if kind_reason(mode).is_none() => rd.read(o).unwrap().unwrap(),
                    _ => Vec::new(),
                });
            }
            // Sizes settle it first (a too-large side is never read), then
            // content, each side in order.
            let present = || sides.iter().zip(&content).filter(|((_, o), _)| o.is_some());
            for ((mode, _), bytes) in present() {
                if want.is_none() {
                    want = SkipRules::LEGACY_D2
                        .pre_classify(
                            EntryMode::from_octal(mode).unwrap(),
                            bytes.len() as u64,
                            path.as_bytes(),
                        )
                        .and_then(|v| v.reason())
                        .map(reason_name);
                }
            }
            for ((mode, _), bytes) in present() {
                if want.is_none() {
                    want = SkipRules::LEGACY_D2
                        .classify(
                            EntryMode::from_octal(mode).unwrap(),
                            bytes.len() as u64,
                            path.as_bytes(),
                            bytes,
                        )
                        .reason()
                        .map(reason_name);
                }
            }
            assert_eq!(row["reason"].as_str(), want, "{repo} {b}..{h} {path}");
            match want {
                Some(r) => {
                    assert_eq!(row["patch"], Value::Null, "{path}");
                    *reasons.entry(r.to_string()).or_default() += 1;
                    *page_reasons.entry(r.to_string()).or_default() += 1;
                }
                None => {
                    let p = row["patch"].as_str().unwrap();
                    let lines = row["cut_lines"].as_u64().unwrap_or(0);
                    let long = row["cut_line_bytes"].as_u64().unwrap_or(0);
                    cut += usize::from(lines > 0);
                    cut_bytes += usize::from(long > 0);
                    if lines == 0 && long == 0 {
                        assert_eq!(apply(&content[0], p), content[1], "{path}\n{p}");
                        applied += 1;
                    } else {
                        assert!(p.lines().count() <= 400);
                    }
                }
            }
        }
        for (r, n) in page_reasons {
            assert_eq!(skip_count(env, &r), n, "{repo} {b}..{h} {r}");
        }
    }
    for r in ["binary", "file_too_large", "symlink", "submodule"] {
        assert!(
            reasons.get(r).is_some_and(|n| *n > 0),
            "no {r} row: {reasons:?}"
        );
    }
    assert!(
        applied >= 8 && cut > 0 && cut_bytes > 0,
        "{applied} {cut} {cut_bytes}"
    );
    let v = call(
        &c,
        "alice",
        &json!({"repo": "fixtures/edge", "base": "main", "head": "next", "patch": true, "path_glob": "big.txt"}),
    );
    let row = &ok(&v)["results"]["changes"][0];
    assert_eq!(row["cut_lines"], json!(1001 - 400));
    assert!(v["text"].as_str().unwrap().contains("+line 0\n"));
    // A patch line cut at the line byte budget is said so in the concise
    // text, as search_code and read_file say it (review finding).
    let v = call(
        &c,
        "alice",
        &json!({"repo": "fixtures/edge", "base": "main", "head": "next", "patch": true, "path_glob": "long_line.txt"}),
    );
    let row = &ok(&v)["results"]["changes"][0];
    // Both sides of the changed long line are cut.
    assert_eq!(row["cut_line_bytes"], json!(2), "{row}");
    assert!(
        v["text"]
            .as_str()
            .unwrap()
            .contains("… 2 of these patch lines cut at the line byte budget"),
        "{}",
        v["text"]
    );
}

#[test]
fn ui_compare_file_selects_one_literal_path() {
    let core = ref_sets(Budgets::default());
    let path = "literal/{a,b}*.patch";
    let mut args =
        json!({"repo":"fixtures/edge","base":"main","head":"next","path":path,"patch":true});
    let ui = |args: &Value| {
        tools::call_as(
            &core,
            &Principal::user("alice"),
            "compare_revisions",
            args,
            CancelToken::new(),
            true,
        )
    };
    let out = ui(&args).unwrap().structured;
    assert_eq!(out["complete"], true);
    assert_eq!(out["results"]["change_count"], 1);
    let rows = out["results"]["changes"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["path"], path);
    assert!(rows[0]["patch"].as_str().unwrap().contains("+chosen file"));
    assert_eq!(err_code(&call(&core, "alice", &args)), "invalid_argument");

    args["path"] = json!("literal/*.patch");
    assert_eq!(ui(&args).unwrap().structured["results"]["change_count"], 0);
    args["path_glob"] = json!("**");
    assert!(ui(&args).is_err());
    args.as_object_mut().unwrap().remove("path_glob");
    args["unexpected"] = json!(true);
    assert!(ui(&args).is_err());
}

#[test]
fn pages_cover_the_diff_exactly_once() {
    let c = ref_sets(Budgets::default());
    for patch in [false, true] {
        let base = json!({"repo": "fixtures/edge", "base": "main", "head": "next", "patch": patch, "k": 10_000});
        let full = ok(&call(&c, "alice", &base))["results"]["changes"].clone();
        let n = full.as_array().unwrap().len();
        assert!(n > 10);
        for k in 1..=n + 1 {
            let mut a = base.clone();
            a["k"] = json!(k);
            let ps = pages(&c, "alice", &a);
            assert_eq!(ps.len(), n.div_ceil(k).max(1), "k={k}");
            let mut rows = Vec::new();
            for (i, p) in ps.iter().enumerate() {
                let env = ok(p);
                let last = i + 1 == ps.len();
                let got = env["results"]["changes"].as_array().unwrap();
                rows.extend(got.iter().cloned());
                assert_eq!(env["results"]["change_count"], json!(n));
                if last {
                    assert!(env["results"].get("cursor").is_none());
                    assert_eq!(env["truncation_reason"], Value::Null);
                } else {
                    assert_eq!(got.len(), k);
                    assert_eq!(env["complete"], json!(false));
                    assert_eq!(env["truncation_reason"]["kind"], "k_limit");
                    let cur = env["results"]["cursor"].as_str().unwrap();
                    assert!(cur.starts_with("lfc1."));
                    assert!(
                        p["text"]
                            .as_str()
                            .unwrap()
                            .starts_with("fixtures/edge: refs/heads/main")
                    );
                    assert!(
                        p["text"]
                            .as_str()
                            .unwrap()
                            .contains(&format!("cursor: {cur}"))
                    );
                }
                // One non-UTF-8 path in this diff, on every page.
                assert_eq!(skip_count(env, "non_utf8_path"), 1);
            }
            assert_eq!(Value::Array(rows), full, "k={k} patch={patch}");
        }
    }
}

#[test]
fn budget_and_cap_cuts_end_pages_with_a_cursor() {
    let full_c = ref_sets(Budgets::default());
    let a = json!({"repo": "fixtures/edge", "base": "main", "head": "next", "patch": true});
    let full = ok(&call(&full_c, "alice", &a))["results"]["changes"].clone();
    let paths = |rows: &[Value]| -> Vec<String> {
        rows.iter()
            .map(|r| r["path"].as_str().unwrap().to_string())
            .collect()
    };
    let want = paths(full.as_array().unwrap());
    for (b, kind) in [
        (
            Budgets {
                verify_bytes_batch: 120_000,
                ..Budgets::default()
            },
            "budget",
        ),
        (
            Budgets {
                response_bytes: 1500,
                ..Budgets::default()
            },
            "cap",
        ),
    ] {
        let c = ref_sets(b);
        let ps = pages(&c, "alice", &a);
        assert!(ps.len() > 1, "{kind}: no cut");
        let mut rows = Vec::new();
        let mut kinds = BTreeSet::new();
        for p in &ps {
            let env = ok(p);
            rows.extend(
                env["results"]["changes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .cloned(),
            );
            if env["results"].get("cursor").is_some() {
                kinds.insert(
                    env["truncation_reason"]["kind"]
                        .as_str()
                        .unwrap()
                        .to_string(),
                );
                assert_eq!(env["complete"], json!(false));
            }
            // A patch left out by the budget is said, and never complete.
            let nulls = env["results"]["changes"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["reason"] == "budget")
                .count() as u64;
            if nulls > 0 {
                assert_eq!(env["complete"], json!(false));
                assert!(skip_count(env, "budget") >= nulls);
            }
        }
        assert!(kinds.contains(kind), "{kind}: {kinds:?}");
        assert_eq!(paths(&rows), want, "{kind}");
        // Rows that kept their patch have the full answer's patch.
        for (r, f) in rows.iter().zip(full.as_array().unwrap()) {
            if r["reason"] != "budget" {
                assert_eq!(r, f);
            }
        }
    }
}

/// The error of `args` with `id` written as `<ID>`.
fn uniform(v: &Value, id: &str) -> String {
    v.to_string().replace(id, "<ID>")
}

#[test]
fn unusable_commits_answer_alike() {
    let f = fixture();
    let m = &f.m;
    let c = ref_sets(Budgets::default());
    let alpha = mirror(m, "fixtures/alpha");
    let fx = tip(m, "fixtures/alpha", "refs/heads/feature-x");
    let fork_main = tip(m, "fixtures/alpha-fork", "refs/heads/main");
    let amain = tip(m, "fixtures/alpha", "refs/heads/main");
    // Preconditions: the fork's private commit and the dangling commit
    // exist in alpha's object store (alternates), and v1.0 is a tag object.
    for id in [&fork_main.commit, &f.dangling, &fx.commit] {
        git(
            alpha,
            &[s("cat-file"), s("-e"), s(&format!("{id}^{{commit}}"))],
            None,
            &[],
        );
    }
    let tag_obj = trimmed(git(
        alpha,
        &[s("rev-parse"), s("refs/tags/v1.0")],
        None,
        &[],
    ));
    assert_ne!(tag_obj, tip(m, "fixtures/alpha", "refs/tags/v1.0").commit);
    let blob = GitRepo::open(alpha)
        .unwrap()
        .ls_tree(&amain.root_tree)
        .unwrap()[0]
        .oid
        .clone();
    let subtree = trimmed(git(
        alpha,
        &[s("rev-parse"), s(&format!("{}:src", amain.commit))],
        None,
        &[],
    ));

    let unusable_for = |who: &str| -> Vec<String> {
        let mut v = vec![
            fork_main.commit.clone(),
            f.dangling.clone(),
            tag_obj.clone(),
            amain.root_tree.clone(),
            subtree.clone(),
            blob.clone(),
            RANDOM.to_string(),
            RANDOM.to_uppercase(),
        ];
        if who != "alice" {
            v.push(fx.commit.clone());
        }
        if who == "carol" {
            v.push(tip(m, "fixtures/alpha", "refs/heads/release-1.0").commit);
        }
        v
    };
    for who in ["alice", "bob", "carol"] {
        for slot in ["base", "head"] {
            let mut want: Option<String> = None;
            for id in unusable_for(who) {
                let mut a = json!({"repo": "fixtures/alpha", "base": "main", "head": "main"});
                a[slot] = json!(id);
                for patch in [false, true] {
                    a["patch"] = json!(patch);
                    let v = call(&c, who, &a);
                    assert_eq!(err_code(&v), "unknown_commit", "{who} {slot} {id}");
                    let u = uniform(&v, &id.to_lowercase());
                    match &want {
                        None => want = Some(u),
                        Some(w) => assert_eq!(&u, w, "{who} {slot} {id}"),
                    }
                }
            }
        }
    }
    // The fork's commit is usable in the fork (for alice), and alpha's
    // hidden branch tip is not usable there, though the fork's store has it.
    let v = call(
        &c,
        "alice",
        &json!({"repo": "fixtures/alpha-fork", "base": fx.commit, "head": "main"}),
    );
    assert_eq!(err_code(&v), "unknown_commit");
    let w = call(
        &c,
        "alice",
        &json!({"repo": "fixtures/alpha-fork", "base": RANDOM, "head": "main"}),
    );
    assert_eq!(uniform(&v, &fx.commit), uniform(&w, RANDOM));
    let v = call(
        &c,
        "alice",
        &json!({"repo": "fixtures/alpha-fork", "base": "release-1.0", "head": fork_main.commit}),
    );
    ok(&v);
    // A reachable non-tip commit is usable: carol sees only alpha main, and
    // v0.9's commit is its ancestor. Upper case is the same commit.
    let v09 = tip(m, "fixtures/alpha", "refs/tags/v0.9");
    let v = call(
        &c,
        "carol",
        &json!({"repo": "fixtures/alpha", "base": v09.commit.to_uppercase(), "head": "main"}),
    );
    let (want, _) = truth(alpha, &v09.root_tree, &amain.root_tree);
    let got: Vec<Change> = ok(&v)["results"]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(change_of)
        .collect();
    assert_eq!(got, want);
    assert!(!got.is_empty());
    // Hidden refs by name are unknown_ref, like absent ones; a short hex
    // is a ref name, never a prefix lookup.
    for who in ["bob", "carol"] {
        let a = call(
            &c,
            who,
            &json!({"repo": "fixtures/alpha", "base": "feature-x", "head": "main"}),
        );
        let b = call(
            &c,
            who,
            &json!({"repo": "fixtures/alpha", "base": "nope-x", "head": "main"}),
        );
        assert_eq!(err_code(&a), "unknown_ref");
        assert_eq!(uniform(&a, "feature-x"), uniform(&b, "nope-x"));
        let a = call(
            &c,
            who,
            &json!({"repo": "fixtures/alpha", "base": &fx.commit[..12], "head": "main"}),
        );
        let b = call(
            &c,
            who,
            &json!({"repo": "fixtures/alpha", "base": &RANDOM[..12], "head": "main"}),
        );
        assert_eq!(uniform(&a, &fx.commit[..12]), uniform(&b, &RANDOM[..12]));
    }
    // A 64-hex id in a SHA-1 repo is a syntax error, for every id.
    let v = call(
        &c,
        "bob",
        &json!({"repo": "fixtures/alpha", "base": "a".repeat(64), "head": "main"}),
    );
    assert_eq!(err_code(&v), "invalid_commit");
}

#[test]
fn argument_errors_come_before_any_lease() {
    let c = ref_sets(Budgets::default());
    for (a, code) in [
        (
            json!({"repo": "fixtures/alpha", "base": "main"}),
            "invalid_argument",
        ),
        (
            json!({"repo": "fixtures/alpha", "base": "main", "head": "x", "k": 0}),
            "invalid_argument",
        ),
        (
            json!({"repo": "fixtures/alpha", "base": "main", "head": "x", "k": 10_001}),
            "invalid_argument",
        ),
        (
            json!({"repo": "fixtures/alpha", "base": "main", "head": "a..b"}),
            "invalid_ref",
        ),
        (
            json!({"repo": "fixtures/alpha", "base": "refs/pull/1/head", "head": "main"}),
            "invalid_ref",
        ),
        (
            json!({"repo": "fixtures/alpha", "base": "main", "head": "main", "path_glob": "/src"}),
            "invalid_glob",
        ),
        (
            json!({"repo": "fixtures/alpha/", "base": "main", "head": "main"}),
            "invalid_repo",
        ),
        (
            json!({"repo": "fixtures/alpha", "base": "main", "head": "main", "bogus": 1}),
            "invalid_argument",
        ),
        (
            json!({"repo": "fixtures/nope", "base": "main", "head": "main"}),
            "unknown_repo",
        ),
        (
            json!({"repo": "fixtures/alpha-fork", "base": "main", "head": "main"}),
            "unknown_repo",
        ),
    ] {
        let v = call(&c, "bob", &a);
        assert_eq!(err_code(&v), code, "{a}");
    }
    // Hidden and absent repos answer alike.
    let a = call(
        &c,
        "bob",
        &json!({"repo": "fixtures/alpha-fork", "base": "main", "head": "main"}),
    );
    let b = call(
        &c,
        "bob",
        &json!({"repo": "fixtures/nopenope", "base": "main", "head": "main"}),
    );
    assert_eq!(uniform(&a, "alpha-fork"), uniform(&b, "nopenope"));
}

#[test]
fn cursor_errors_are_uniform() {
    let ck = clock();
    let c = core_with(
        &fixture().full,
        Arc::new(rules()),
        Budgets::default(),
        ck.clone(),
    );
    let a = json!({"repo": "fixtures/edge", "base": "main", "head": "next", "k": 2});
    let first = call(&c, "bob", &a);
    let cur = ok(&first)["results"]["cursor"]
        .as_str()
        .unwrap()
        .to_string();
    let tok = ok(&first)["snapshot"].as_str().unwrap().to_string();
    let with = |extra: Value| {
        let mut x = a.clone();
        for (k, v) in extra.as_object().unwrap() {
            x[k] = v.clone();
        }
        x
    };
    let garbage = call(
        &c,
        "bob",
        &with(json!({"cursor": "lfc1.AAAAAAAAAAAAAAAAAAAAAA"})),
    );
    assert_eq!(err_code(&garbage), "snapshot_expired");
    for junk in ["", "x", "lfs1.AAAAAAAAAAAAAAAAAAAAAA", &tok] {
        assert_eq!(call(&c, "bob", &with(json!({"cursor": junk}))), garbage);
    }
    // alice's live cursor is garbage to bob, and stays alice's.
    let alice = call(&c, "alice", &a);
    let acur = ok(&alice)["results"]["cursor"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(call(&c, "bob", &with(json!({"cursor": acur}))), garbage);
    ok(&call(&c, "alice", &with(json!({"cursor": acur}))));
    // Owner, other arguments: invalid_argument; other k and its own
    // snapshot: fine; another lease's snapshot: invalid_argument.
    for x in [
        json!({"cursor": cur, "patch": true}),
        json!({"cursor": cur, "path_glob": "**"}),
        json!({"cursor": cur, "head": "refs/heads/next"}),
        json!({"cursor": cur, "snapshot": "lfs1.AAAAAAAAAAAAAAAAAAAAAA"}),
    ] {
        assert_eq!(
            err_code(&call(&c, "bob", &with(x.clone()))),
            "invalid_argument",
            "{x}"
        );
    }
    let p2 = call(&c, "bob", &with(json!({"cursor": cur, "k": 3})));
    assert_eq!(ok(&p2)["snapshot"], json!(tok));
    assert_eq!(ok(&p2)["results"]["changes"].as_array().unwrap().len(), 3);
    ok(&call(
        &c,
        "bob",
        &with(json!({"cursor": cur, "snapshot": tok})),
    ));
    // Replaying a cursor gives the same page (with a fresh next cursor).
    let p3 = call(&c, "bob", &with(json!({"cursor": cur, "k": 3})));
    assert_eq!(ok(&p3)["results"]["changes"], ok(&p2)["results"]["changes"]);
    // Expired with its lease: the same as garbage.
    ck.advance(Duration::from_secs(31 * 60));
    assert_eq!(call(&c, "bob", &with(json!({"cursor": cur}))), garbage);
}

/// Alice sees everything until `revoked`; then edge `next` is hidden.
#[derive(Debug)]
struct Revocable {
    revoked: AtomicBool,
    all: RefSetVisibility,
    some: RefSetVisibility,
}

impl Visibility for Revocable {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        if self.revoked.load(Ordering::SeqCst) {
            self.some.view(p, snap)
        } else {
            self.all.view(p, snap)
        }
    }
}

#[test]
fn a_revocation_applies_between_pages() {
    let f = fixture();
    let next = tip(&f.m, "fixtures/edge", "refs/heads/next");
    let vis = Arc::new(Revocable {
        revoked: AtomicBool::new(false),
        all: RefSetVisibility::from_rules([("alice", ALICE)], clock().now()).unwrap(),
        some: RefSetVisibility::from_rules(
            [(
                "alice",
                &["fixtures/*", "!fixtures/edge@refs/heads/next"][..],
            )],
            clock().now(),
        )
        .unwrap(),
    });
    let c = core_with(&f.full, vis.clone(), Budgets::default(), clock());
    for head in ["next", next.commit.as_str()] {
        vis.revoked.store(false, Ordering::SeqCst);
        let a = json!({"repo": "fixtures/edge", "base": "main", "head": head, "k": 2});
        let first = call(&c, "alice", &a);
        let cur = ok(&first)["results"]["cursor"]
            .as_str()
            .unwrap()
            .to_string();
        vis.revoked.store(true, Ordering::SeqCst);
        let mut x = a.clone();
        x["cursor"] = json!(cur);
        let v = call(&c, "alice", &x);
        let fresh = call(&c, "alice", &a);
        assert_eq!(v["err"], fresh["err"], "{head}");
        assert_eq!(
            err_code(&v),
            if head == "next" {
                "unknown_ref"
            } else {
                "unknown_commit"
            }
        );
    }
}

/// Replace snapshot and cursor tokens by first-appearance names.
fn normalize(seq: &mut [Value]) {
    let mut seen: Vec<String> = Vec::new();
    let mut name = |t: &str| {
        let i = seen.iter().position(|x| x == t).unwrap_or_else(|| {
            seen.push(t.to_string());
            seen.len() - 1
        });
        format!("TOKEN{i}")
    };
    for v in seq {
        let mut toks = Vec::new();
        if let Some(t) = v["ok"]["snapshot"].as_str() {
            toks.push(t.to_string());
        }
        if let Some(t) = v["ok"]["results"]["cursor"].as_str() {
            toks.push(t.to_string());
        }
        let mut s = v.to_string();
        for t in toks {
            s = s.replace(&t, &name(&t));
        }
        *v = serde_json::from_str(&s).unwrap();
    }
}

#[test]
fn restricted_oracle_bob() {
    let f = fixture();
    let a = ref_sets(Budgets::default());
    let r = core_with(
        &f.bob,
        Arc::new(AllVisible::new(clock().now())),
        Budgets::default(),
        clock(),
    );
    // Shared spellings, then each repo's own refs and tips plus every
    // hidden or foreign tip (alpha feature-x, the fork's main, the
    // dangling commit) and a random id.
    let common: Vec<String> = ["HEAD", "main", "v1.0", "feature-x", "nope"]
        .map(String::from)
        .into();
    let foreign = [
        tip(&f.m, "fixtures/alpha", "refs/heads/feature-x").commit,
        tip(&f.m, "fixtures/alpha-fork", "refs/heads/main").commit,
        f.dangling.clone(),
        RANDOM.to_string(),
    ];
    let mut sa = Vec::new();
    let mut sr = Vec::new();
    let mut n = 0usize;
    for repo in [
        "fixtures/alpha",
        "fixtures/alpha-fork",
        "fixtures/edge",
        "fixtures/vendorer",
        "alpha",
    ] {
        let mut revs: BTreeSet<String> = common.iter().cloned().collect();
        revs.extend(foreign.iter().cloned());
        if let Some(r) = f.m.repo(repo) {
            for rf in &r.refs {
                revs.insert(rf.name.clone());
                revs.insert(rf.commit.clone());
            }
        }
        let revs: Vec<String> = revs.into_iter().collect();
        for (i, b) in revs.iter().enumerate() {
            for (j, h) in revs.iter().enumerate() {
                // Half of the pairs, both orders.
                if (i + j) % 2 != 0 {
                    continue;
                }
                n += 1;
                let mut args = json!({"repo": repo, "base": b, "head": h});
                match n % 4 {
                    0 => args["k"] = json!(1),
                    1 => args["patch"] = json!(true),
                    2 => args["path_glob"] = json!("src/**"),
                    _ => {
                        args["k"] = json!(3);
                        args["patch"] = json!(true);
                        args["response_format"] = json!("detailed");
                    }
                }
                call(&a, "alice", &args);
                let pa = pages(&a, "bob", &args);
                let pr = pages(&r, "anyone", &args);
                assert_eq!(pa.len(), pr.len(), "{args}");
                sa.extend(pa);
                sr.extend(pr);
            }
        }
    }
    assert_eq!(sa.len(), sr.len());
    let oks = sa.iter().filter(|v| v.get("ok").is_some()).count();
    assert!(
        oks > 60 && sa.len() > oks + 200,
        "{oks} answers of {}",
        sa.len()
    );
    normalize(&mut sa);
    normalize(&mut sr);
    for (x, y) in sa.iter().zip(&sr) {
        assert_eq!(x, y);
    }
}

/// A page that ends on `k` or the caps and holds a patch the budget left
/// out names both cuts; a page with one cut has no `also`.
#[test]
fn a_page_with_a_patch_left_out_names_the_budget_too() {
    let a = json!({"repo": "fixtures/edge", "base": "main", "head": "next", "patch": true, "k": 1});
    let c = ref_sets(Budgets {
        verify_bytes_batch: 1,
        ..Budgets::default()
    });
    let (mut both, mut one) = (0, 0);
    for p in pages(&c, "alice", &a) {
        let env = ok(&p);
        let t = &env["truncation_reason"];
        let short = skip_count(env, "budget") > 0;
        if t["kind"] == "k_limit" {
            assert_eq!(t.get("also"), short.then_some(&json!(["budget"])), "{env}");
            if short {
                both += 1;
            } else {
                one += 1;
            }
        } else {
            assert!(t.get("also").is_none(), "{env}");
        }
    }
    assert!(both > 0, "no page had both cuts");
    let full = ref_sets(Budgets::default());
    for p in pages(&full, "alice", &a) {
        assert!(ok(&p)["truncation_reason"].get("also").is_none(), "{p}");
        one += 1;
    }
    assert!(one > 0);
}

/// The mirrors' diffs, each marked as cut at the entry limit.
#[derive(Debug, Default)]
struct CutDiff(MirrorDiff);

impl RevisionDiff for CutDiff {
    fn diff(&self, repo: &RepoInfo, base: &str, head: &str) -> anyhow::Result<Arc<TreeDiff>> {
        Ok(Arc::new(TreeDiff {
            entries: self.0.diff(repo, base, head)?.entries.clone(),
            truncated: true,
            stopped_early: false,
        }))
    }

    fn commit_tree(&self, repo: &RepoInfo, commit: &str) -> anyhow::Result<String> {
        self.0.commit_tree(repo, commit)
    }

    fn blob_sizes(&self, repo: &RepoInfo, oids: &[&str]) -> anyhow::Result<Vec<Option<u64>>> {
        self.0.blob_sizes(repo, oids)
    }

    fn read_blobs(&self, repo: &RepoInfo, oids: &[&str]) -> anyhow::Result<Vec<Option<Vec<u8>>>> {
        self.0.read_blobs(repo, oids)
    }
}

/// A diff cut at its entry limit is a budget cut of every page: one that
/// ends on `k` or the caps names it too, with no patch left out.
#[test]
fn a_page_of_a_cut_diff_names_the_budget_too() {
    let a = json!({"repo": "fixtures/edge", "base": "main", "head": "next"});
    for (k, response_bytes, end) in [(3, 256 << 10, "k_limit"), (10_000, 900, "cap")] {
        let c = Core::with_config(
            Arc::new(StaticSource::new(fixture().full.clone())),
            Arc::new(rules()),
            clock(),
            CoreConfig {
                diff: Some(Arc::new(CutDiff::default())),
                budgets: Budgets {
                    response_bytes,
                    ..Budgets::default()
                },
                ..Default::default()
            },
        );
        let mut a = a.clone();
        a["k"] = json!(k);
        let all = pages(&c, "alice", &a);
        let (last, paged) = all.split_last().unwrap();
        assert!(!paged.is_empty(), "{last}");
        for p in paged {
            let t = &ok(p)["truncation_reason"];
            assert_eq!(t["kind"], end, "{p}");
            assert_eq!(t["also"], json!(["budget"]), "{p}");
        }
        let t = &ok(last)["truncation_reason"];
        assert_eq!(t["kind"], "budget", "{last}");
        assert!(t.get("also").is_none(), "{last}");
    }
}
