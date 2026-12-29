//! The history tools at the server level (design `history.md` §8, slice
//! S2): `file_history`, `blame` and `line_history` over
//! `lanternfish_core::fixtures::history`.
//!
//! The leak suite (R44) builds the same visible history under every
//! [`Hidden`] variant: no hidden ref, a hidden branch, the branch moved,
//! more hidden refs and tags, a hidden `HEAD` with `.mailmap` and
//! `.gitattributes` and hostile repo config, grafts, a replace ref, and
//! more hostile config. The hidden branches are also served refs that bob
//! cannot see, so hidden state varies at the mirror and at the view. Bob's
//! whole transcript (every tool, cursors followed to the end, errors,
//! concise and detailed text) must be byte-identical across all of them,
//! and equal to a caller who sees everything of a repo with no hidden ref.

#[path = "support/cached.rs"]
mod cached;
#[path = "support/ticks.rs"]
mod ticks;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use lanternfish_core::fixtures::history::{self as hfx, Hidden, HistoryFixture};
use lanternfish_core::git::hardened_git;
use lanternfish_core::git::history::SpawnHook;
use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_index::SpikeEngine;
use lanternfish_oracle::history::ORange;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::history::{HistoryConfig, K_NULL, UNUSABLE};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::Toolset;
use lanternfish_server::visibility::{
    PendingView, RefSetVisibility, Unavailable, Visibility, VisibleView,
};
use serde_json::{Value, json};

const REPO: &str = "fixtures/history";
const BOB: &[&str] = &[
    "fixtures/history@refs/heads/main",
    "fixtures/history@refs/tags/v1",
];
const ALICE: &[&str] = &["fixtures/*"];
const DAVE: &[&str] = &["fixtures/elsewhere"];
const RANDOM: &str = "0123456789abcdef0123456789abcdef01234567";

const VARIANTS: [Hidden; 8] = [
    Hidden::None,
    Hidden::Base,
    Hidden::Moved,
    Hidden::Added,
    Hidden::HiddenHead,
    Hidden::Grafts,
    Hidden::Replace,
    Hidden::HiddenConfig,
];

struct Built {
    _dir: Option<tempfile::TempDir>,
    fx: HistoryFixture,
    snap: Arc<dyn IndexSnapshot>,
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = hardened_git()
        .arg("--git-dir")
        .arg(dir)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn manifest(fx: &HistoryFixture, serve_tags: bool) -> Manifest {
    let mut refs = vec![
        ("refs/heads/main".to_owned(), fx.main.clone()),
        ("refs/tags/v1".to_owned(), fx.v1.clone()),
    ];
    // Hidden branches are served too, and hidden from bob by his rules.
    for h in ["hidden", "hidden2"] {
        if let Some(c) = fx.commits.get(h) {
            refs.push((format!("refs/heads/{h}"), c.clone()));
        }
    }
    // View-level hidden tags (LOW 3): the annotated tags the mirror holds,
    // served peeled, hidden from bob.
    if serve_tags {
        for t in ["hidden-annotated", "hidden-on-visible"] {
            let name = format!("refs/tags/{t}");
            let peeled = git_out(&fx.git_dir, &["rev-parse", &format!("{name}^{{commit}}")]);
            refs.push((name, peeled));
        }
    }
    refs.sort();
    let refs = refs
        .into_iter()
        .map(|(name, commit)| RefEntry {
            root_tree: git_out(&fx.git_dir, &["rev-parse", &format!("{commit}^{{tree}}")]),
            name,
            commit,
        })
        .collect();
    let m = Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "fixtures".into(),
        repos: vec![RepoEntry {
            repo_id: REPO.into(),
            host: "fixtures.local".into(),
            clone_url: String::new(),
            mirror_path: fx.git_dir.clone(),
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs,
        }],
    };
    m.validate().unwrap();
    m
}

/// A build of its own, for a test that writes to it.
fn build(v: Hidden) -> Built {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let fx = hfx::build(&dir.path().join("repo"), HashAlgo::Sha1, v).unwrap();
    let m = manifest(&fx, false);
    let idx = dir.path().join("index");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
    Built {
        _dir: Some(dir),
        fx,
        snap,
    }
}

/// One build per variant for the whole binary, shared by the tests that
/// only read.
fn built(v: Hidden) -> &'static Built {
    built_with(v, false)
}

fn built_with(v: Hidden, serve_tags: bool) -> &'static Built {
    type Cache = Mutex<Vec<((Hidden, bool), &'static Built)>>;
    static B: OnceLock<Cache> = OnceLock::new();
    let v = (v, serve_tags);
    let m = B.get_or_init(|| Mutex::new(Vec::new()));
    let mut g = m.lock().unwrap();
    if let Some((_, b)) = g.iter().find(|(h, _)| *h == v) {
        return b;
    }
    let fx = cached::history(v.0);
    let m = manifest(&fx, v.1);
    let snap = SpikeSnapshot::open(&m, &cached::index(&m), 1).unwrap();
    let b: &'static Built = Box::leak(Box::new(Built {
        _dir: None,
        fx,
        snap: Arc::new(snap),
    }));
    g.push((v, b));
    b
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::fixed())
}

fn rules() -> RefSetVisibility {
    RefSetVisibility::from_rules(
        [("alice", ALICE), ("bob", BOB), ("dave", DAVE)],
        clock().now(),
    )
    .unwrap()
}

/// Every spawn's arguments and stdin.
#[derive(Default)]
struct Rec(Mutex<Vec<(Vec<OsString>, Vec<u8>)>>);

impl SpawnHook for Rec {
    fn before_spawn(&self, args: &[OsString], stdin: &[u8]) {
        self.0.lock().unwrap().push((args.to_vec(), stdin.to_vec()));
    }
}

impl Rec {
    fn take(&self) -> Vec<(Vec<OsString>, Vec<u8>)> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

fn core_on(
    snap: &Arc<dyn IndexSnapshot>,
    vis: Arc<dyn Visibility>,
    show_emails: bool,
    hook: Option<Arc<Rec>>,
) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        vis,
        clock(),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            history: HistoryConfig {
                show_emails,
                hook: hook.map(|h| h as Arc<dyn SpawnHook>),
                ..Default::default()
            },
            ..Default::default()
        },
    )
}

fn call(core: &Core, who: &str, tool: &str, args: &Value) -> Value {
    match tools::call(core, &Principal::user(who), tool, args, CancelToken::new()) {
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
fn pages(core: &Core, who: &str, tool: &str, args: &Value) -> Vec<Value> {
    let mut out = vec![call(core, who, tool, args)];
    while let Some(c) = out.last().and_then(|v| {
        v["ok"]["cursor"]
            .as_str()
            .or_else(|| v["ok"]["results"]["cursor"].as_str())
    }) {
        assert!(out.len() < 1000, "no progress");
        let mut a = args.clone();
        a["cursor"] = json!(c);
        out.push(call(core, who, tool, &a));
    }
    out
}

/// Replace snapshot and cursor strings by first-appearance
/// names (they are opaque handles).
fn normalize(seq: &mut [Value]) {
    let mut seen: Vec<String> = Vec::new();
    for v in seq.iter_mut() {
        let mut toks = Vec::new();
        if let Some(t) = v["ok"]["snapshot"].as_str() {
            toks.push(t.to_string());
        }
        if let Some(t) = v["ok"]["cursor"]
            .as_str()
            .or_else(|| v["ok"]["results"]["cursor"].as_str())
        {
            toks.push(t.to_string());
        }
        let mut s = v.to_string();
        for t in toks {
            let i = seen.iter().position(|x| *x == t).unwrap_or_else(|| {
                seen.push(t.clone());
                seen.len() - 1
            });
            s = s.replace(&t, &format!("TOKEN{i}"));
        }
        *v = serde_json::from_str(&s).unwrap();
    }
}

/// Every id the R44 variants hold that bob cannot use (S4, H3): the hidden
/// branches' commits, `forge_target`, and the annotated tag objects (one
/// on a hidden commit, one on the visible `c10`), from every variant,
/// sorted. The same list goes into every transcript, so a request list
/// never differs between variants.
fn hidden_ids() -> &'static Vec<String> {
    static IDS: OnceLock<Vec<String>> = OnceLock::new();
    IDS.get_or_init(|| {
        let mut ids = BTreeSet::new();
        for v in VARIANTS {
            let b = built(v);
            for name in ["hidden", "hidden2", "forge_target"] {
                if let Some(c) = b.fx.commits.get(name) {
                    ids.insert(c.clone());
                }
            }
            for t in ["hidden-annotated", "hidden-on-visible"] {
                let out = hardened_git()
                    .arg("--git-dir")
                    .arg(&b.fx.git_dir)
                    .args(["rev-parse", "--verify", "-q", &format!("refs/tags/{t}")])
                    .stderr(Stdio::null())
                    .output()
                    .unwrap();
                if out.status.success() {
                    ids.insert(String::from_utf8(out.stdout).unwrap().trim().to_owned());
                }
            }
        }
        assert!(ids.len() >= 5, "{ids:?}");
        ids.into_iter().collect()
    })
}

/// The requests of a transcript: (tool, args, paged).
fn requests(fx: &HistoryFixture) -> Vec<(&'static str, Value)> {
    let mut v: Vec<(&'static str, Value)> = Vec::new();
    for path in [
        "src/b.rs",
        "src/a.rs",
        "src",
        "data/bin.dat",
        "docs/ünï.txt",
        ":(glob)*.md",
        ":!README.md",
        "lit/*",
        "lit/a",
        "secret/key.pem",
        "hidden-forge.txt",
        "forge/log.txt",
        ".mailmap",
        ".gitattributes",
        "nope.txt",
    ] {
        v.push(("file_history", json!({"repo": REPO, "path": path, "k": 4})));
    }
    v.push((
        "file_history",
        json!({"repo": REPO, "ref": "v1", "path": "src", "k": 7}),
    ));
    for path in [
        "src/b.rs",
        "data/bin.dat",
        "lit/*",
        ":(glob)*.md",
        "docs/ünï.txt",
        ".mailmap",
        "nope",
        "src",
    ] {
        v.push(("blame", json!({"repo": REPO, "path": path})));
    }
    v.push((
        "blame",
        json!({"repo": REPO, "path": "src/b.rs", "start_line": 2, "end_line": 4}),
    ));
    v.push((
        "blame",
        json!({"repo": REPO, "ref": "v1", "path": "data/bin.dat"}),
    ));
    v.push((
        "line_history",
        json!({"repo": REPO, "ref": "v1", "path": "data/bin.dat", "start_line": 1, "end_line": 1}),
    ));
    v.push((
        "blame",
        json!({"repo": REPO, "ref": "v1", "path": "src/a.rs", "start_line": 3}),
    ));
    v.push((
        "line_history",
        json!({"repo": REPO, "path": "src/b.rs", "start_line": 1, "end_line": 3, "k": 2}),
    ));
    v.push((
        "line_history",
        json!({"repo": REPO, "path": "src/b.rs", "start_line": 5, "end_line": 9}),
    ));
    v.push((
        "line_history",
        json!({"repo": REPO, "path": "data/bin.dat", "start_line": 1, "end_line": 1}),
    ));
    // S4: list_commits and read_commit.
    for a in [
        json!({"repo": REPO, "k": 9}),
        json!({"repo": REPO, "ref": "v1", "k": 50}),
        json!({"repo": REPO, "author": "bob", "k": 7}),
        json!({"repo": REPO, "author": "example\\.com"}),
        json!({"repo": REPO, "author": "mallory|hidden"}),
        json!({"repo": REPO, "after": "2023-11-14T22:20:00Z", "before": "2023-11-15", "k": 4}),
        json!({"repo": REPO, "path": "src/b.rs", "k": 3}),
        json!({"repo": REPO, "path": "secret/key.pem"}),
        json!({"repo": REPO, "path": "nope.txt"}),
    ] {
        v.push(("list_commits", a));
    }
    for name in [
        "root",
        "c1",
        "c5",
        "c10",
        "c18",
        "merge",
        "rename",
        "needle_add",
        "delete",
        "skew",
        "signed",
    ] {
        for patch in [false, true] {
            v.push((
                "read_commit",
                json!({"repo": REPO, "commit": fx.id(name), "patch": patch, "k": 3}),
            ));
        }
    }
    // Refs the caller cannot see, ids, and repos: uniform refusals; a
    // visible tip and a reachable commit by id answer (S4).
    let upper = fx.id("c10").to_ascii_uppercase();
    let long = "ab".repeat(32);
    let mut refs: Vec<&str> = vec![
        "hidden",
        "refs/heads/hidden",
        "hidden2",
        "forge-target",
        "HEAD",
        RANDOM,
        fx.main.as_str(),
        fx.id("c10"),
        upper.as_str(),
        long.as_str(),
    ];
    refs.extend(hidden_ids().iter().map(String::as_str));
    for r in refs {
        v.push((
            "file_history",
            json!({"repo": REPO, "ref": r, "path": "src"}),
        ));
        v.push(("blame", json!({"repo": REPO, "ref": r, "path": "src/b.rs"})));
        v.push((
            "line_history",
            json!({"repo": REPO, "ref": r, "path": "src/b.rs", "start_line": 1, "end_line": 2}),
        ));
        v.push(("list_commits", json!({"repo": REPO, "ref": r, "k": 5})));
        v.push(("read_commit", json!({"repo": REPO, "commit": r})));
    }
    v.push((
        "file_history",
        json!({"repo": "fixtures/nope", "path": "src"}),
    ));
    v
}

/// Commit metadata search (review S2): no `refs`, visible, hidden and
/// absent refs, repo scopes, `rev:`, author and date filters and paging,
/// and the explanation. Kept out of [`requests`], whose every entry takes a
/// `repo` (`history_empty_visible_set_spawns_no_git` rewrites it).
fn search_requests() -> Vec<(&'static str, Value)> {
    let base = json!({"query": "type:commit", "syntax": "zoekt", "k": 9});
    let mut v: Vec<(&'static str, Value)> = Vec::new();
    for (key, value) in [
        ("", json!(null)),
        ("refs", json!(["refs/heads/main"])),
        ("refs", json!(["refs/heads/hidden"])),
        ("refs", json!(["refs/heads/hidden2"])),
        ("refs", json!(["refs/heads/forge-target"])),
        ("refs", json!(["refs/heads/nope"])),
        ("refs", json!(["refs/tags/hidden-annotated"])),
        (
            "refs",
            json!(["refs/heads/main", "refs/heads/hidden", "refs/tags/v1"]),
        ),
        ("refs", json!(["refs/**"])),
        ("scope", json!({"repos": [REPO]})),
        ("scope", json!({"repos": ["fixtures/nope"]})),
        ("author", json!("mallory|hidden")),
    ] {
        let mut a = base.clone();
        if !key.is_empty() {
            a[key] = value;
        }
        v.push(("search_code", a));
    }
    for (q, k) in [
        ("type:commit author:bob", 5),
        ("type:commit author:example\\.com", 50),
        ("type:commit rev:hidden", 9),
        ("type:commit rev:main before:2023-11-15", 9),
        ("type:commit after:2023-11-14T22:20:00Z", 4),
        ("type:commit repo:history", 50),
    ] {
        v.push((
            "search_code",
            json!({"query": q, "syntax": "zoekt", "k": k}),
        ));
    }
    v.push((
        "search_code",
        json!({"query": "", "history": "commits", "author": "alice", "k": 4}),
    ));
    v.push((
        "explain_query",
        json!({"query": "type:commit author:bob", "syntax": "zoekt"}),
    ));
    v
}

fn transcript(core: &Core, who: &str, fx: &HistoryFixture) -> Vec<Value> {
    let mut out = Vec::new();
    for (tool, args) in requests(fx).into_iter().chain(search_requests()) {
        for fmt in ["concise", "detailed"] {
            let mut a = args.clone();
            a["response_format"] = json!(fmt);
            let mut p = pages(core, who, tool, &a);
            normalize(&mut p);
            out.push(json!({"tool": tool, "args": args, "pages": p}));
        }
    }
    out
}

// ---------------------------------------------------------------- tests

/// R44, H1, H2, H5 (no mailmap), H6, H9 (grafts, replace, config): bob's
/// transcript is the same bytes whatever is hidden, at the mirror or in
/// the served view, and equal to a caller who sees everything of a repo
/// with nothing hidden.
#[test]
fn history_same_bytes_whatever_is_hidden() {
    let base = built(Hidden::None);
    let rec = Arc::new(Rec::default());
    let alice = core_on(&base.snap, Arc::new(rules()), true, Some(rec.clone()));
    let want = transcript(&alice, "alice", &base.fx);
    // Review S2: the git spawn sequence is pinned too, not only the bytes.
    let want_spawns = shape(&rec.take());
    // Sanity: the transcript has real rows, pages and refusals.
    let text = serde_json::to_string(&want).unwrap();
    assert!(
        text.contains("\"subject\":\"rename a.rs to b.rs\""),
        "{text:.2000}"
    );
    assert!(text.contains("TOKEN1"), "no cursor was followed");
    assert!(text.contains(UNUSABLE));
    assert!(text.contains("\"diff_against\":\"empty tree\""));
    assert!(text.contains("\"diff_against\":\"first parent\""));
    assert!(text.contains("\"not_text\""));
    // Commit search really ran, paged and filtered (review S2).
    assert!(text.contains("\"order\":\"history\""));
    assert!(text.contains("\"commits_in_scope\""));
    // Every mirror-level variant, plus `Added` with its annotated tags
    // served (view-level hidden tags, LOW 3).
    let all = VARIANTS
        .iter()
        .map(|v| (*v, false))
        .chain([(Hidden::Added, true)]);
    for v in all {
        let b = built_with(v.0, v.1);
        if v.1 {
            let names: Vec<String> = b.snap.refs().iter().map(|r| r.name.clone()).collect();
            assert!(
                names.contains(&"refs/tags/hidden-annotated".to_owned()),
                "{names:?}"
            );
        }
        let core = core_on(&b.snap, Arc::new(rules()), true, Some(rec.clone()));
        let got = transcript(&core, "bob", &b.fx);
        for (w, g) in want.iter().zip(&got) {
            assert_eq!(g, w, "{v:?}");
        }
        assert_eq!(got.len(), want.len());
        assert_eq!(shape(&rec.take()), want_spawns, "{v:?}: spawn sequences");
        let s = serde_json::to_string(&got).unwrap();
        // `refs/heads/hidden` is in it only as bob's own argument.
        for leak in ["Mallory", "hidden.example", "HIDDEN-ONLY"] {
            assert!(!s.contains(leak), "{v:?}: {leak}");
        }
    }
}

/// H1: every walk starts from bob's visible tips, given by id, or (S4) from
/// a commit id the same call proved usable first: a `merge-base
/// --is-ancestor <id> <visible tip>` ran before the walk. No ref name,
/// `HEAD` or glob reaches git.
#[test]
fn history_walks_start_at_visible_tips() {
    for v in [Hidden::Added, Hidden::HiddenHead, Hidden::HiddenConfig] {
        let b = built(v);
        let rec = Arc::new(Rec::default());
        let core = core_on(&b.snap, Arc::new(rules()), true, Some(rec.clone()));
        let tips: BTreeSet<&str> = [b.fx.main.as_str(), b.fx.v1.as_str()].into();
        let _ = transcript(&core, "bob", &b.fx);
        let spawns = rec.take();
        assert!(spawns.len() > 20, "{v:?}: {}", spawns.len());
        let mut walks = 0;
        let mut from_ids = 0;
        // Candidates `merge-base` has checked against a visible tip so far.
        let mut checked: BTreeSet<String> = BTreeSet::new();
        // The one reachable non-tip id the transcript gives: a walk may
        // start there only after the check ran on it.
        let c10 = b.fx.id("c10");
        let started = |id: &str, checked: &BTreeSet<String>| {
            tips.contains(id) || (id == c10 && checked.contains(id))
        };
        for (args, stdin) in &spawns {
            if args[0] == "merge-base" {
                let a: Vec<String> = args
                    .iter()
                    .map(|x| x.to_string_lossy().into_owned())
                    .collect();
                assert_eq!(a[1], "--is-ancestor", "{v:?}: {a:?}");
                assert!(tips.contains(a[3].as_str()), "{v:?}: {a:?}");
                checked.insert(a[2].clone());
            }
            let a: Vec<String> = args
                .iter()
                .map(|x| x.to_string_lossy().into_owned())
                .collect();
            let s = String::from_utf8_lossy(stdin);
            // Before `--`: options and ids only; after it, the caller's path.
            let opts = a.iter().take_while(|x| *x != "--");
            for t in opts {
                assert!(
                    !t.contains("refs/") && !t.contains("HEAD") && !t.contains("hidden"),
                    "{v:?}: {a:?}"
                );
            }
            // Stdin: object ids only (a `^` marks the negated tip).
            for l in s.lines() {
                let id = l.strip_prefix('^').unwrap_or(l);
                assert!(
                    id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                    "{v:?}: {a:?} {l:?}"
                );
            }
            match a[0].as_str() {
                "rev-list" | "log" if !a.iter().any(|x| x == "--max-count=1") => {
                    walks += 1;
                    let pos: Vec<&str> = s.lines().filter(|l| !l.starts_with('^')).collect();
                    assert!(!pos.is_empty(), "{v:?}: {a:?}");
                    for id in pos {
                        assert!(
                            started(id, &checked),
                            "{v:?}: {id} is not a visible tip or a proved id"
                        );
                        from_ids += usize::from(!tips.contains(id));
                    }
                }
                "blame" => {
                    walks += 1;
                    let id = &a[a.iter().position(|x| x == "--").unwrap() - 1];
                    assert!(started(id, &checked), "{v:?}: {a:?}");
                    from_ids += usize::from(!tips.contains(id.as_str()));
                }
                _ => {}
            }
        }
        assert!(walks > 10, "{v:?}");
        assert!(from_ids > 0, "{v:?}: no walk from a commit id");
    }
}

/// H1: a caller who sees none of the repo's refs spawns no git, and gets
/// the answer of a repo that does not exist.
#[test]
fn history_empty_visible_set_spawns_no_git() {
    let b = built(Hidden::Base);
    let rec = Arc::new(Rec::default());
    let core = core_on(&b.snap, Arc::new(rules()), true, Some(rec.clone()));
    for (tool, args) in requests(&b.fx) {
        let here = call(&core, "dave", tool, &args);
        let mut elsewhere = args.clone();
        elsewhere["repo"] = json!("fixtures/nope");
        let there = call(&core, "dave", tool, &elsewhere);
        let norm = |v: &Value| {
            v.to_string()
                .replace(REPO, "R")
                .replace("fixtures/nope", "R")
        };
        assert_eq!(norm(&here), norm(&there), "{tool} {args}");
        assert_eq!(err_code(&here), "unknown_repo", "{tool} {args}");
    }
    // Commit search over a view with no ref of any repo spawns nothing
    // either (review S2).
    for (tool, args) in search_requests() {
        call(&core, "dave", tool, &args);
    }
    assert!(rec.take().is_empty(), "dave's calls spawned git");
    // A refused ref name spawns nothing either. (A commit id, S4, runs
    // the type check and one merge-base per visible tip, whatever it is:
    // `history_unusable_commit_equals_absent`.)
    for r in ["hidden", "refs/heads/nope"] {
        call(
            &core,
            "bob",
            "file_history",
            &json!({"repo": REPO, "ref": r, "path": "src"}),
        );
    }
    assert!(rec.take().is_empty());
}

/// The shape of a spawn sequence (H3): each spawn's subcommand, its
/// argument count and its standard input's line count.
type Shape = Vec<(String, usize, usize)>;

fn shape(spawns: &[(Vec<OsString>, Vec<u8>)]) -> Shape {
    spawns
        .iter()
        .map(|(a, i)| {
            (
                a[0].to_string_lossy().into_owned(),
                a.len(),
                i.split(|&b| b == b'\n').filter(|l| !l.is_empty()).count(),
            )
        })
        .collect()
}

/// Every id-taking request of the S4 surface for one id: a commit id in
/// `ref` of the five history tools, and `read_commit`'s `commit`.
fn id_requests(id: &str) -> Vec<(&'static str, Value)> {
    vec![
        (
            "file_history",
            json!({"repo": REPO, "ref": id, "path": "src/b.rs"}),
        ),
        (
            "blame",
            json!({"repo": REPO, "ref": id, "path": "src/b.rs"}),
        ),
        (
            "line_history",
            json!({"repo": REPO, "ref": id, "path": "src/b.rs", "start_line": 1, "end_line": 1}),
        ),
        ("list_commits", json!({"repo": REPO, "ref": id})),
        ("read_commit", json!({"repo": REPO, "commit": id})),
        (
            "read_commit",
            json!({"repo": REPO, "commit": id, "patch": true}),
        ),
    ]
}

/// H3 (S4): a hidden commit, an absent id, a blob, a tree, an annotated
/// tag (on a hidden commit, and on the visible `c10`: never peeled), a
/// 64-hex id in this SHA-1 repo, and the uppercase spelling of a hidden
/// commit, each answer every id-taking request with the same bytes and
/// the same spawn sequence; a visible tip and a reachable commit answer.
#[test]
fn history_unusable_commit_equals_absent() {
    let b = built_with(Hidden::Added, true);
    let rec = Arc::new(Rec::default());
    let core = core_on(&b.snap, Arc::new(rules()), true, Some(rec.clone()));
    let tag = |t: &str| git_out(&b.fx.git_dir, &["rev-parse", &format!("refs/tags/{t}")]);
    let tree = git_out(
        &b.fx.git_dir,
        &["rev-parse", &format!("{}^{{tree}}", b.fx.main)],
    );
    let blob = git_out(
        &b.fx.git_dir,
        &["rev-parse", &format!("{}:src/b.rs", b.fx.main)],
    );
    let on_visible = tag("hidden-on-visible");
    // The tag object on c10 peels to a usable commit: plain git calls it
    // an ancestor of main (the case the walker must not peel).
    assert_eq!(
        git_out(
            &b.fx.git_dir,
            &["rev-parse", &format!("{on_visible}^{{commit}}")]
        ),
        b.fx.id("c10")
    );
    let upper = b.fx.id("hidden").to_ascii_uppercase();
    let long = "ab".repeat(32);
    let bad = [
        ("hidden", b.fx.id("hidden").to_owned()),
        ("hidden2", b.fx.id("hidden2").to_owned()),
        ("forge_target", b.fx.id("forge_target").to_owned()),
        ("absent", RANDOM.to_owned()),
        ("blob", blob),
        ("tree", tree),
        ("tag on hidden", tag("hidden-annotated")),
        ("tag on visible", on_visible),
        ("sha256 length", long),
        ("uppercase hidden", upper),
    ];
    for (i, (tool, _)) in id_requests(RANDOM).into_iter().enumerate() {
        let mut want: Option<(String, Shape)> = None;
        for (case, id) in &bad {
            let (_, args) = id_requests(id).swap_remove(i);
            rec.take();
            let v = call(&core, "bob", tool, &args);
            let spawns = shape(&rec.take());
            assert_eq!(err_code(&v), "unknown_commit", "{tool} {case}: {v}");
            assert!(v.to_string().contains(UNUSABLE), "{tool} {case}");
            assert!(
                !v.to_string().contains(id.as_str()),
                "{tool} {case}: echoes the id"
            );
            assert!(
                spawns.iter().filter(|s| s.0 == "merge-base").count() == 2,
                "{tool} {case}: one merge-base per visible tip: {spawns:?}"
            );
            let got = (v.to_string(), spawns);
            match &want {
                None => want = Some(got),
                Some(w) => assert_eq!(&got, w, "{tool} {case}"),
            }
        }
        // Usable ids answer.
        for id in [b.fx.main.as_str(), b.fx.id("c10"), b.fx.id("c5")] {
            let (_, args) = id_requests(id).swap_remove(i);
            let v = call(&core, "bob", tool, &args);
            // c5 predates src/b.rs (the rename): blame and line history
            // answer unknown_path there, as read_file would.
            assert!(
                v.get("ok").is_some() || err_code(&v) == "unknown_path",
                "{tool} {id}: {v}"
            );
        }
    }
    // Alice sees the hidden branch: its commit is usable for her.
    let v = call(
        &core,
        "alice",
        "read_commit",
        &json!({"repo": REPO, "commit": b.fx.id("hidden")}),
    );
    assert!(v.get("ok").is_some(), "{v}");
}

/// H4: blame refuses a path-only file exactly as read_file does.
#[test]
fn history_blame_refuses_like_read_file() {
    let b = built(Hidden::Base);
    let core = core_on(&b.snap, Arc::new(rules()), true, None);
    for (rf, path) in [
        ("v1", "data/bin.dat"),
        ("main", "nope.txt"),
        ("main", "src"),
    ] {
        let read = call(
            &core,
            "bob",
            "read_file",
            &json!({"repo": REPO, "ref": rf, "path": path}),
        );
        let bl = call(
            &core,
            "bob",
            "blame",
            &json!({"repo": REPO, "ref": rf, "path": path}),
        );
        let lh = call(
            &core,
            "bob",
            "line_history",
            &json!({"repo": REPO, "ref": rf, "path": path, "start_line": 1, "end_line": 1}),
        );
        assert!(read.get("err").is_some(), "{path}: {read}");
        assert_eq!(bl["err"], read["err"], "{path}");
        assert_eq!(lh["err"], read["err"], "{path}");
    }
    let v = call(
        &core,
        "bob",
        "blame",
        &json!({"repo": REPO, "ref": "v1", "path": "data/bin.dat"}),
    );
    assert_eq!(err_code(&v), "not_text");
}

/// H5: with `show_emails = false` no email is served, a trailer keeps its
/// name only, and the answers are otherwise those with emails shown.
#[test]
fn history_redacted_emails() {
    let b = built(Hidden::Base);
    let shown = core_on(&b.snap, Arc::new(rules()), true, None);
    let hidden = core_on(&b.snap, Arc::new(rules()), false, None);
    let a = json!({"repo": REPO, "path": "src", "k": 200, "response_format": "detailed"});
    let s = ok(&call(&shown, "bob", "file_history", &a)).to_string();
    assert!(s.contains("alice@example.com"), "{s:.400}");
    // Every answer, whole (text included): no email. The structured
    // results (no `repo@ref` formatting there): no at sign of H5's set.
    let (mut whole, mut results) = (String::new(), String::new());
    for (tool, args) in requests(&b.fx) {
        for fmt in ["concise", "detailed"] {
            let mut x = args.clone();
            x["response_format"] = json!(fmt);
            for mut p in pages(&hidden, "bob", tool, &x) {
                // read_commit's file changes are content, under the
                // content rules, not identity (H5 covers identities and
                // trailers): left out of this check.
                if tool == "read_commit" {
                    if let Some(r) = p["ok"]["results"].as_object_mut() {
                        r.remove("changes");
                    }
                    p["text"] = Value::Null;
                }
                whole.push_str(&p.to_string());
                results.push_str(&p["ok"]["results"].to_string());
            }
        }
    }
    assert!(results.len() > 10_000);
    for leak in ["example.com", "alice@", "bob@"] {
        assert!(!whole.contains(leak), "{leak:?} served");
    }
    for at in ["@", "\u{fe6b}", "\u{ff20}", "\u{e0040}"] {
        assert!(!results.contains(at), "{at:?} served");
    }
    let r = ok(&call(&hidden, "bob", "file_history", &a))["results"].clone();
    for c in r["commits"].as_array().unwrap() {
        assert_eq!(c["author"]["email"], "");
        assert_eq!(c["committer"]["email"], "");
    }
    // Names are kept (they hold no at sign).
    assert!(r.to_string().contains("Alice Example"));
}

/// Switchable visibility: H8 tests change the view between pages.
#[derive(Debug)]
struct Switch {
    after: AtomicBool,
    before_v: RefSetVisibility,
    after_v: RefSetVisibility,
}

impl Visibility for Switch {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        if self.after.load(Ordering::SeqCst) {
            self.after_v.view(p, snap)
        } else {
            self.before_v.view(p, snap)
        }
    }
}

fn switch(before: &'static [&'static str], after: &'static [&'static str]) -> Arc<Switch> {
    Arc::new(Switch {
        after: AtomicBool::new(false),
        before_v: RefSetVisibility::from_rules([("bob", before)], clock().now()).unwrap(),
        after_v: RefSetVisibility::from_rules([("bob", after)], clock().now()).unwrap(),
    })
}

fn second_page(core: &Core, sw: &Switch, tool: &str, args: &Value) -> Value {
    sw.after.store(false, Ordering::SeqCst);
    let first = call(core, "bob", tool, args);
    let cur = ok(&first)["results"]["cursor"]
        .as_str()
        .unwrap_or_else(|| panic!("a cursor: {first}"))
        .to_owned();
    sw.after.store(true, Ordering::SeqCst);
    let mut a = args.clone();
    a["cursor"] = json!(cur);
    call(core, "bob", tool, &a)
}

/// H8: a visible ref revoked or granted between pages refuses the page
/// with one text that names no ref.
#[test]
fn history_cursor_refused_when_visible_tips_change() {
    let b = built(Hidden::Base);
    const MAIN: &[&str] = &["fixtures/history@refs/heads/main"];
    const MORE: &[&str] = &[
        "fixtures/history@refs/heads/main",
        "fixtures/history@refs/tags/v1",
        "fixtures/history@refs/heads/hidden",
    ];
    let mut texts = BTreeSet::new();
    for (before, after) in [(BOB, MAIN), (BOB, MORE)] {
        let sw = switch(before, after);
        let core = core_on(&b.snap, sw.clone(), true, None);
        for (tool, args) in [
            ("file_history", json!({"repo": REPO, "path": "src", "k": 3})),
            (
                "line_history",
                json!({"repo": REPO, "ref": "v1", "path": "src/a.rs", "start_line": 1, "end_line": 100, "k": 1}),
            ),
            ("list_commits", json!({"repo": REPO, "k": 3})),
            (
                "list_commits",
                json!({"repo": REPO, "ref": b.fx.id("c10"), "k": 3}),
            ),
            (
                "read_commit",
                json!({"repo": REPO, "commit": b.fx.id("root"), "k": 1}),
            ),
        ] {
            let v = second_page(&core, &sw, tool, &args);
            assert_eq!(err_code(&v), "snapshot_expired", "{tool}: {v}");
            let t = v.to_string();
            assert!(
                !t.contains("refs/") && !t.contains("hidden") && !t.contains("v1"),
                "{t}"
            );
            texts.insert(v["err"].to_string());
        }
    }
    assert_eq!(texts.len(), 1, "{texts:?}");
    // The same views with no change continue.
    let sw = switch(BOB, BOB);
    let core = core_on(&b.snap, sw.clone(), true, None);
    let v = second_page(
        &core,
        &sw,
        "file_history",
        &json!({"repo": REPO, "path": "src", "k": 3}),
    );
    assert!(ok(&v)["results"]["before"] == json!(3));
}

/// H8, H6: a hidden ref moved in the mirror between pages changes nothing.
#[test]
fn history_cursor_survives_hidden_ref_move() {
    let b = build(Hidden::Base);
    let core = core_on(&b.snap, Arc::new(rules()), true, None);
    let args = json!({"repo": REPO, "path": "src", "k": 3, "response_format": "detailed"});
    let mut want = pages(&core, "bob", "file_history", &args);
    normalize(&mut want);
    let first = call(&core, "bob", "file_history", &args);
    let cur = ok(&first)["results"]["cursor"].as_str().unwrap().to_owned();
    git_out(
        &b.fx.git_dir,
        &["update-ref", "refs/heads/hidden", b.fx.id("c3")],
    );
    git_out(
        &b.fx.git_dir,
        &["update-ref", "refs/heads/extra", b.fx.id("hidden")],
    );
    let mut a = args.clone();
    a["cursor"] = json!(cur);
    let mut got = vec![first];
    got.extend(pages(&core, "bob", "file_history", &a));
    normalize(&mut got);
    assert_eq!(got, want);
}

/// H8: objects removed mid-chain refuse the next page with the chain text.
#[test]
fn history_cursor_refused_on_missing_object() {
    let b = build(Hidden::None);
    let core = core_on(&b.snap, Arc::new(rules()), true, None);
    let args = json!({"repo": REPO, "path": "src", "k": 3});
    let first = call(&core, "bob", "file_history", &args);
    let cur = ok(&first)["results"]["cursor"].as_str().unwrap().to_owned();
    // S4's chains: list_commits from a commit id, read_commit of the root.
    let more = [
        (
            "list_commits",
            json!({"repo": REPO, "ref": b.fx.id("c10"), "k": 2}),
        ),
        (
            "read_commit",
            json!({"repo": REPO, "commit": b.fx.id("root"), "k": 1}),
        ),
    ];
    let curs: Vec<String> = more
        .iter()
        .map(|(t, a)| {
            ok(&call(&core, "bob", t, a))["results"]["cursor"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    // Break the object store under the pinned tip.
    let objects = b.fx.git_dir.join("objects");
    for e in std::fs::read_dir(&objects).unwrap() {
        let p = e.unwrap().path();
        if p.file_name().unwrap().len() == 2 {
            std::fs::remove_dir_all(&p).unwrap();
        }
    }
    let pack = objects.join("pack");
    if pack.exists() {
        std::fs::remove_dir_all(&pack).unwrap();
    }
    let mut a = args.clone();
    a["cursor"] = json!(cur);
    let v = call(&core, "bob", "file_history", &a);
    assert_eq!(err_code(&v), "snapshot_expired", "{v}");
    for ((t, a), c) in more.iter().zip(&curs) {
        let mut a = a.clone();
        a["cursor"] = json!(c);
        let v = call(&core, "bob", t, &a);
        assert_eq!(err_code(&v), "snapshot_expired", "{t}: {v}");
    }
    // A first page over the same mirror is history_unavailable, no rows.
    let v = call(&core, "bob", "file_history", &args);
    let r = ok(&v);
    assert_eq!(r["complete"], json!(false));
    assert_eq!(r["results"]["commits"], json!([]));
    assert_eq!(r["skipped"][0]["reason"], json!("history_unavailable"));
}

/// H4 for line_history: a commit whose earlier side of the file is not
/// searchable content gets no ranges, and a merge is listed without any.
#[test]
fn line_history_withholds_ranges_of_unsearchable_sides() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let git_dir = dir.path().join("r.git");
    let ok_init = hardened_git()
        .args(["init", "--bare", "-q"])
        .arg(&git_dir)
        .status()
        .unwrap();
    assert!(ok_init.success());
    let blob = |content: &[u8]| -> String {
        let mut c = hardened_git()
            .arg("--git-dir")
            .arg(&git_dir)
            .args(["hash-object", "-w", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(content).unwrap();
        String::from_utf8(c.wait_with_output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned()
    };
    let tree = |b: &str| -> String {
        let mut c = hardened_git()
            .arg("--git-dir")
            .arg(&git_dir)
            .arg("mktree")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(c.stdin.take().unwrap(), "100644 blob {b}\tf.txt").unwrap();
        String::from_utf8(c.wait_with_output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned()
    };
    let commit = |t: &str, parents: &[&str], n: i64| -> String {
        let mut cmd = hardened_git();
        cmd.arg("--git-dir")
            .arg(&git_dir)
            .args(["commit-tree", t, "-m", "m"]);
        for p in parents {
            cmd.args(["-p", p]);
        }
        let date = format!("{} +0000", 1_700_000_000 + n);
        for (k, v) in [
            ("GIT_AUTHOR_NAME", "A"),
            ("GIT_AUTHOR_EMAIL", "a@x"),
            ("GIT_COMMITTER_NAME", "A"),
            ("GIT_COMMITTER_EMAIL", "a@x"),
        ] {
            cmd.env(k, v);
        }
        cmd.env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date);
        String::from_utf8(cmd.output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned()
    };
    // Over the 1 MiB content cap: path-only (`file_too_large`).
    let mut big = vec![b'x'; (1 << 20) + 10];
    big.extend_from_slice(b"\ntwo\nthree\n");
    let t1 = tree(&blob(&big));
    let c1 = commit(&t1, &[], 1);
    let t2 = tree(&blob(b"one\ntwo\nthree\n"));
    let c2 = commit(&t2, &[&c1], 2);
    let binary_tree = tree(&blob(b"one\0data\ntwo\nthree\n"));
    let binary = commit(&binary_tree, &[&c2], 3);
    let restored = commit(&t2, &[&binary], 4);
    let t3 = tree(&blob(b"one\nTWO\nthree\n"));
    let c3 = commit(&t3, &[&restored], 5);
    // A side branch and an evil merge: line 1 differs from both parents,
    // which git lists as a merge record with no patch.
    let ts = tree(&blob(b"one\ntwo\nTHREE\n"));
    let side = commit(&ts, &[&restored], 6);
    let tm = tree(&blob(b"EVIL\nTWO\nTHREE\n"));
    let merge = commit(&tm, &[&c3, &side], 7);
    let m = Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "fixtures".into(),
        repos: vec![RepoEntry {
            repo_id: "fixtures/small".into(),
            host: "fixtures.local".into(),
            clone_url: String::new(),
            mirror_path: git_dir.clone(),
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs: vec![RefEntry {
                name: "refs/heads/main".into(),
                commit: merge.clone(),
                root_tree: tm,
            }],
        }],
    };
    m.validate().unwrap();
    let idx = dir.path().join("index");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
    let vis = RefSetVisibility::from_rules([("bob", &["fixtures/*"][..])], clock().now()).unwrap();
    let core = core_on(&snap, Arc::new(vis), true, None);
    let v = call(
        &core,
        "bob",
        "line_history",
        &json!({"repo": "fixtures/small", "path": "f.txt", "start_line": 1, "end_line": 3}),
    );
    let rows = ok(&v)["results"]["commits"].as_array().unwrap().clone();
    let by: Vec<(&str, &Value, &Value)> = rows
        .iter()
        .map(|r| (r["commit"].as_str().unwrap(), &r["ranges"], &r["reason"]))
        .collect();
    let row = |c: &str| {
        by.iter()
            .find(|r| r.0 == c)
            .map(|r| (r.1.clone(), r.2.clone()))
            .unwrap_or_else(|| panic!("no row {c}: {v}"))
    };
    // A one-row page exercises the saved binary and merge records on resume.
    let mut args =
        json!({"repo":"fixtures/small","path":"f.txt","start_line":1,"end_line":3,"k":1});
    for (i, expected) in rows.iter().enumerate() {
        let page = call(&core, "bob", "line_history", &args);
        let result = &ok(&page)["results"];
        assert_eq!(result["commits"], json!([expected]));
        assert_eq!(result["cursor"].is_string(), i + 1 < rows.len());
        args["cursor"] = result["cursor"].clone();
    }
    // The merge is listed, never with ranges (LD-H3, I-M6).
    assert_eq!(row(&merge), (json!(null), json!("merge")));
    assert_eq!(by[0].0, merge);
    assert!(row(&c3).0.is_array());
    // Git reports a binary transition without a hunk in both directions.
    // The metadata stays visible and the surrounding text history is intact.
    assert_eq!(row(&binary), (json!(null), json!("binary")));
    assert_eq!(row(&restored), (json!(null), json!("binary")));
    // c2: its old side is over the cap, so no ranges; c1 adds that file.
    let big = (json!(null), json!("file_too_large"));
    assert_eq!(row(&c2), big);
    assert_eq!(row(&c1), big);
    // R123 (audit F3): rows without ranges are counted in `skipped[]` per
    // reason (merges aside, which never have a diff); path-only reasons
    // leave the answer complete.
    let skips: Vec<(String, u64)> = ok(&v)["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["reason"].as_str().unwrap().to_owned(),
                s["count"].as_u64().unwrap_or(0),
            )
        })
        .collect();
    assert_eq!(
        skips,
        vec![("binary".to_owned(), 2), ("file_too_large".to_owned(), 2),],
        "{v}"
    );
    // The evil merge differs from its first parent, so `log -L` may leave
    // main's chain there; the walk over every parent (R156) shows that it
    // missed nothing.
    assert_eq!(ok(&v)["complete"], json!(true), "{v}");
}

/// A bare repository of one file built with plumbing, for the R123
/// merge-shape tests (H-F2, review M1 and M3).
struct Mini {
    _dir: tempfile::TempDir,
    git_dir: std::path::PathBuf,
}

impl Mini {
    fn new() -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let git_dir = dir.path().join("r.git");
        Self::init(dir, git_dir)
    }

    /// An empty repository at `git_dir`; what a test adds to it (an index)
    /// goes to `dir`.
    fn init(dir: tempfile::TempDir, git_dir: std::path::PathBuf) -> Self {
        let ok_init = hardened_git()
            .args(["init", "--bare", "-q"])
            .arg(&git_dir)
            .status()
            .unwrap();
        assert!(ok_init.success());
        Mini { _dir: dir, git_dir }
    }

    fn piped(&self, args: &[&str], input: &[u8]) -> String {
        let mut c = hardened_git()
            .arg("--git-dir")
            .arg(&self.git_dir)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input).unwrap();
        String::from_utf8(c.wait_with_output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned()
    }

    /// A tree of `files` (name, content).
    fn tree(&self, files: &[(&str, &[u8])]) -> String {
        let mut listing = String::new();
        for (name, content) in files {
            let b = self.piped(&["hash-object", "-w", "--stdin"], content);
            listing.push_str(&format!("100644 blob {b}\t{name}\n"));
        }
        self.piped(&["mktree"], listing.as_bytes())
    }

    fn commit(&self, t: &str, parents: &[&str], n: i64) -> String {
        let mut cmd = hardened_git();
        cmd.arg("--git-dir")
            .arg(&self.git_dir)
            .args(["commit-tree", t, "-m", &format!("c{n}")]);
        for p in parents {
            cmd.args(["-p", p]);
        }
        let date = format!("{} +0000", 1_700_000_000 + n);
        for (k, v) in [
            ("GIT_AUTHOR_NAME", "A"),
            ("GIT_AUTHOR_EMAIL", "a@x"),
            ("GIT_COMMITTER_NAME", "A"),
            ("GIT_COMMITTER_EMAIL", "a@x"),
        ] {
            cmd.env(k, v);
        }
        cmd.env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date);
        String::from_utf8(cmd.output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned()
    }

    /// The snapshot with `main` at `tip` (root tree `tree`).
    fn snap(&self, tip: &str, tree: &str) -> Arc<dyn IndexSnapshot> {
        self.snap_of(&[("refs/heads/main", tip, tree)])
    }

    /// The snapshot with these refs (name, commit, root tree).
    fn snap_of(&self, refs: &[(&str, &str, &str)]) -> Arc<dyn IndexSnapshot> {
        let m = Manifest {
            format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
            tier: "fixtures".into(),
            repos: vec![RepoEntry {
                repo_id: "fixtures/small".into(),
                host: "fixtures.local".into(),
                clone_url: String::new(),
                mirror_path: self.git_dir.clone(),
                hash_algo: HashAlgo::Sha1,
                default_branch: "refs/heads/main".into(),
                refs: refs
                    .iter()
                    .map(|(name, commit, tree)| RefEntry {
                        name: (*name).to_owned(),
                        commit: (*commit).to_owned(),
                        root_tree: (*tree).to_owned(),
                    })
                    .collect(),
            }],
        };
        m.validate().unwrap();
        let idx = self._dir.path().join("index");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
        Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap())
    }
}

fn small_vis() -> Arc<dyn Visibility> {
    Arc::new(RefSetVisibility::from_rules([("bob", &["fixtures/*"][..])], clock().now()).unwrap())
}

/// The commit ids of a `line_history` page.
fn line_ids(v: &Value) -> Vec<String> {
    ok(v)["results"]["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["commit"].as_str().unwrap().to_owned())
        .collect()
}

/// The `merge_side_history` entries of a page.
fn side_entries(v: &Value) -> Vec<Value> {
    ok(v)["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "merge_side_history")
        .cloned()
        .collect()
}

const SIDE_HINT: &str = "at a merge the line walk follows one parent; commits that changed \
                         these lines on another parent may be missing; file_history lists \
                         every commit that changed the file";

/// The answer is complete: every page has no `merge_side_history`
/// entry and says `complete: true`.
fn assert_complete(v: &Value) {
    assert!(side_entries(v).is_empty(), "{v}");
    assert_eq!(ok(v)["complete"], json!(true), "{v}");
}

/// R123 (audit F2), R156: at a merge, `log -L` follows only a parent whose
/// range is unchanged and no option makes it walk the others. Here `s1`
/// (a side branch) and `m1` (main) make the same change to line 2, and
/// the merge keeps it: git lists `m1` and `c1`, never `s1`. The walk over
/// every parent adds `s1`, after git's rows, and the answer is complete.
#[test]
fn line_history_lists_a_side_change_log_l_skips() {
    let g = Mini::new();
    let sh = shape_side_same_change(&g);
    let core = core_on(&g.snap(&sh.tip, &sh.tree), small_vis(), true, None);
    let v = call(&core, "bob", "line_history", &sh.args());
    let ids: Vec<String> = line_ids(&v).iter().map(|i| sh.name(i)).collect();
    assert_eq!(ids, ["m1", "c1", "s1"], "{v}");
    assert_complete(&v);
    let mut strict = sh.args();
    strict["on_incomplete"] = json!("error");
    let e = call(&core, "bob", "line_history", &strict);
    assert!(
        e.get("err").is_none(),
        "error mode refused a full answer: {e}"
    );
}

/// R123 review M1 case 1, R156: the merge keeps the side's version, so
/// `log -L` takes the second parent and skips main's `m1` and `m2`; the
/// walk over every parent lists them.
#[test]
fn line_history_lists_first_parent_commits_a_merge_hides() {
    let g = Mini::new();
    let sh = shape_merge_keeps_side(&g);
    let core = core_on(&g.snap(&sh.tip, &sh.tree), small_vis(), true, None);
    let v = call(&core, "bob", "line_history", &sh.args());
    let ids: BTreeSet<String> = line_ids(&v).iter().map(|i| sh.name(i)).collect();
    for want in ["m1", "m2", "s1", "base"] {
        assert!(ids.contains(want), "{want} missing: {v}");
    }
    assert_complete(&v);
}

/// R123 review M1 case 2, R156: a merge of a side that never touched `f`
/// reverts main's `m1`. `log -L` lists only `base`; the walk over every
/// parent lists `m1` too, and the merge, changed against `m1`'s side but
/// not against the other, is not a row.
#[test]
fn line_history_lists_a_change_a_merge_reverts() {
    let g = Mini::new();
    let sh = shape_merge_reverts_main(&g);
    let core = core_on(&g.snap(&sh.tip, &sh.tree), small_vis(), true, None);
    let v = call(&core, "bob", "line_history", &sh.args());
    let ids: Vec<String> = line_ids(&v).iter().map(|i| sh.name(i)).collect();
    assert_eq!(ids, ["base", "m1"], "{v}");
    assert_complete(&v);
}

// ------------------------------------------------ R156: line history oracle

/// A line-history case: a repo's tip, the file and the range asked for,
/// and named commits.
struct LineCase {
    tip: String,
    tree: String,
    path: &'static str,
    start: u32,
    end: u32,
    ids: Vec<(String, String)>,
}

impl LineCase {
    fn args(&self) -> Value {
        json!({"repo": "fixtures/small", "path": self.path,
               "start_line": self.start, "end_line": self.end})
    }

    fn name(&self, id: &str) -> String {
        self.ids
            .iter()
            .find(|(_, i)| i == id)
            .map_or_else(|| id[..12].to_owned(), |(n, _)| n.clone())
    }
}

fn named(pairs: &[(&str, &String)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(n, id)| ((*n).to_owned(), (*id).clone()))
        .collect()
}

/// R123 H-F2: a side branch (`s1`) and main (`m1`) make the same change to
/// line 2 and the merge keeps it; `log -L` lists `m1` and `c1`, never `s1`.
fn shape_side_same_change(g: &Mini) -> LineCase {
    let c1 = g.commit(&g.tree(&[("f.txt", b"a\nx\nc\n")]), &[], 1);
    let y = g.tree(&[("f.txt", b"a\nY\nc\n")]);
    let s1 = g.commit(&y, &[&c1], 2);
    let m1 = g.commit(&y, &[&c1], 3);
    let merge = g.commit(&y, &[&m1, &s1], 4);
    LineCase {
        ids: named(&[("c1", &c1), ("s1", &s1), ("m1", &m1), ("merge", &merge)]),
        tip: merge,
        tree: y,
        path: "f.txt",
        start: 2,
        end: 2,
    }
}

/// R123 review M1, case 1: the merge keeps the side's version of line 2,
/// so `log -L` takes the second parent and skips main's `m1` and `m2`.
fn shape_merge_keeps_side(g: &Mini) -> LineCase {
    let base = g.commit(&g.tree(&[("f", b"a\nb\nc\n")]), &[], 1);
    let side = g.tree(&[("f", b"a\nC\nc\n")]);
    let s1 = g.commit(&side, &[&base], 2);
    let m1 = g.commit(&g.tree(&[("f", b"a\nB\nc\n")]), &[&base], 3);
    let m2 = g.commit(&g.tree(&[("f", b"a\nB2\nc\n")]), &[&m1], 4);
    let merge = g.commit(&side, &[&m2, &s1], 5);
    LineCase {
        ids: named(&[
            ("base", &base),
            ("s1", &s1),
            ("m1", &m1),
            ("m2", &m2),
            ("merge", &merge),
        ]),
        tip: merge,
        tree: side,
        path: "f",
        start: 2,
        end: 2,
    }
}

/// R123 review M1, case 2: a merge of a side that never touched the file
/// reverts main's `m1`; `log -L` lists only `base`.
fn shape_merge_reverts_main_at(g: &Mini, path: &'static str) -> LineCase {
    let tree = |f: &[u8], other: &[u8]| g.tree(&[(path, f), ("zz", other)]);
    let base = g.commit(&tree(b"a\nb\nc\n", b"x\n"), &[], 1);
    let side = tree(b"a\nb\nc\n", b"y\n");
    let s1 = g.commit(&side, &[&base], 2);
    let m1 = g.commit(&tree(b"a\nB\nc\n", b"x\n"), &[&base], 3);
    let merge = g.commit(&side, &[&m1, &s1], 4);
    LineCase {
        ids: named(&[("base", &base), ("s1", &s1), ("m1", &m1), ("merge", &merge)]),
        tip: merge,
        tree: side,
        path,
        start: 2,
        end: 2,
    }
}

fn shape_merge_reverts_main(g: &Mini) -> LineCase {
    shape_merge_reverts_main_at(g, "f")
}

/// The same under a path git prints with a trailing TAB in a patch's file
/// headers (it has a space).
fn shape_reverts_main_spaced(g: &Mini) -> LineCase {
    shape_merge_reverts_main_at(g, "my f.txt")
}

/// The same under a path git also quotes (it has a non-ASCII letter).
fn shape_reverts_main_quoted(g: &Mini) -> LineCase {
    shape_merge_reverts_main_at(g, "\u{e9} f.txt")
}

/// The same reverting merge, here itself merged with an unrelated root
/// that has no such file. Rewritten to the file's history, the outer merge
/// has one parent, yet it is a merge; and an evil merge inside changes the
/// line against both its parents, which are the same commit for the file.
fn shape_absent_side(g: &Mini) -> LineCase {
    let tree = |f: &[u8], other: &[u8]| g.tree(&[("f", f), ("zz", other)]);
    let base = g.commit(&tree(b"a\nb\nc\n", b"0\n"), &[], 1);
    let p1 = g.commit(&tree(b"a\nb\nc\n", b"1\n"), &[&base], 2);
    let p2 = g.commit(&tree(b"a\nb\nc\n", b"2\n"), &[&base], 3);
    let evil = g.commit(&tree(b"a\nE\nc\n", b"3\n"), &[&p1, &p2], 4);
    let undo = tree(b"a\nb\nc\n", b"4\n");
    let back = g.commit(&undo, &[&base, &evil], 5);
    let other = g.commit(&g.tree(&[("zz", b"5\n")]), &[], 6);
    let tree = tree(b"a\nT\nc\n", b"6\n");
    let merge = g.commit(&tree, &[&back, &other], 7);
    LineCase {
        ids: named(&[
            ("base", &base),
            ("p1", &p1),
            ("p2", &p2),
            ("evil", &evil),
            ("back", &back),
            ("other", &other),
            ("merge", &merge),
        ]),
        tip: merge,
        tree,
        path: "f",
        start: 2,
        end: 2,
    }
}

/// R156 review M1: two commits, no merge, with repeated lines. Git can
/// align the child's two inserted lines at 4-5 (with the indent heuristic,
/// as `diff-tree` and blame do by default here) or at 6-7 (without it, as
/// `log -L` always does). Lines 4-5 then come from `child` under the first
/// and from `root` under the second, so an oracle that diffs with the
/// heuristic disagrees with `log -L` with no merge at all.
fn shape_dup_lines_linear(g: &Mini) -> LineCase {
    let root = g.commit(
        &g.tree(&[("f", b"t1\n\n\nb\na\nreturn 0;\nx\nb\nt9\nt4\n")]),
        &[],
        1,
    );
    let t = g.tree(&[("f", b"\nt8\n\nb\na\nb\na\nreturn 0;\nx\n{\nt4\n")]);
    let child = g.commit(&t, &[&root], 2);
    LineCase {
        ids: named(&[("root", &root), ("child", &child)]),
        tip: child,
        tree: t,
        path: "f",
        start: 4,
        end: 5,
    }
}

/// Two commits, no merge: `child` repeats line 2. With the indent
/// heuristic git's patch shows the new line at 2, without it at 3, and the
/// line walk tracks it at 3. When the two differed, `log -L` listed
/// `child` with an empty patch for line 3.
fn shape_repeated_line(g: &Mini) -> LineCase {
    let root = g.commit(&g.tree(&[("f", b"\nb\n}\n")]), &[], 1);
    let t = g.tree(&[("f", b"\nb\nb\n}\n")]);
    let child = g.commit(&t, &[&root], 2);
    LineCase {
        ids: named(&[("root", &root), ("child", &child)]),
        tip: child,
        tree: t,
        path: "f",
        start: 3,
        end: 3,
    }
}

/// The patch `log -L` prints aligns as the walk behind it does, so a row
/// always has its ranges: a repeated line once made the whole answer
/// `history_unavailable`.
#[test]
fn line_history_answers_for_a_repeated_line() {
    let g = Mini::new();
    let sh = shape_repeated_line(&g);
    let core = core_on(&g.snap(&sh.tip, &sh.tree), small_vis(), true, None);
    let v = call(&core, "bob", "line_history", &sh.args());
    let ids: Vec<String> = line_ids(&v).iter().map(|i| sh.name(i)).collect();
    assert_eq!(ids, ["child"], "{v}");
    let r = &ok(&v)["results"]["commits"][0]["ranges"][0];
    assert_eq!(
        (&r["new_start"], &r["new_len"]),
        (&json!(3), &json!(1)),
        "{v}"
    );
    assert_eq!(ok(&v)["complete"], json!(true), "{v}");
}

/// How a seed shapes its DAG ([`shape_generated`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GenMode {
    /// Every line's text unique in the repo, two-parent merges, one root:
    /// the first generator, its seeds' DAGs kept as they were.
    Unique,
    /// Unique lines, plus octopus merges and a second, unrelated root.
    Shapes,
    /// As `Shapes`, with about 85% of the lines drawn from a small pool of
    /// common ones (blank, braces, an indented return, `a`, `b`), so many
    /// diffs have more than one valid alignment (review M1), and with
    /// edits that repeat a block of lines just after itself: git can place
    /// the added copy before or after the original.
    Dup,
}

/// The seeds of the generated cases, by mode. Seeds below 40 are the first
/// generator's and draw exactly what they drew before.
fn gen_mode(seed: u64) -> GenMode {
    match seed {
        0..40 => GenMode::Unique,
        40..60 => GenMode::Shapes,
        _ => GenMode::Dup,
    }
}

/// A seeded merge DAG over `f` (about 8 lines) and `g` (changed alone, so
/// some sides never touch `f`). Branches fork from any tip; a merge takes
/// one parent's `f`, or one with an evil edit; every branch is merged into
/// main at the end. [`gen_mode`] says whether lines repeat and whether
/// there are octopus merges and a second root.
fn shape_generated(g: &Mini, seed: u64) -> LineCase {
    use rand::{Rng, SeedableRng};
    struct Gen<'a> {
        g: &'a Mini,
        rng: rand_chacha::ChaCha8Rng,
        seed: u64,
        mode: GenMode,
        fresh: u32,
        n: i64,
        ids: Vec<(String, String)>,
    }
    const POOL: [&str; 6] = ["", "}", "{", "    return 0;", "a", "b"];
    impl Gen<'_> {
        fn line(&mut self) -> String {
            if self.mode == GenMode::Dup && self.rng.random_bool(0.85) {
                return POOL[self.rng.random_range(0..POOL.len())].to_owned();
            }
            self.fresh += 1;
            format!("s{}_t{}", self.seed, self.fresh)
        }
        fn edit(&mut self, f: &mut Vec<String>) {
            for _ in 0..self.rng.random_range(1..=2) {
                let i = self.rng.random_range(0..f.len());
                if self.mode == GenMode::Dup && self.rng.random_bool(0.4) {
                    let j = f.len().min(i + self.rng.random_range(2..=3));
                    let block = f[i..j].to_vec();
                    f.splice(j..j, block);
                    continue;
                }
                match self.rng.random_range(0..4) {
                    0 if f.len() > 3 => {
                        f.remove(i);
                    }
                    1 => {
                        let l = self.line();
                        f.insert(i, l);
                    }
                    2 => {
                        let j = (i + 1).min(f.len());
                        let (a, b) = (self.line(), self.line());
                        f.splice(i..j, [a, b]);
                    }
                    _ => f[i] = self.line(),
                }
            }
        }
        fn commit(&mut self, f: &[String], gv: u32, parents: &[&str]) -> Tip {
            self.n += 1;
            let body = f.iter().map(|l| format!("{l}\n")).collect::<String>();
            let tree = self
                .g
                .tree(&[("f", body.as_bytes()), ("g", format!("{gv}\n").as_bytes())]);
            let id = self.g.commit(&tree, parents, self.n);
            self.ids.push((format!("c{}", self.n), id.clone()));
            (id, tree, f.to_vec(), gv)
        }
    }
    // A tip: (commit, tree, f's lines, g's value).
    type Tip = (String, String, Vec<String>, u32);
    let mut x = Gen {
        g,
        rng: rand_chacha::ChaCha8Rng::seed_from_u64(seed),
        seed,
        mode: gen_mode(seed),
        fresh: 0,
        n: 0,
        ids: Vec::new(),
    };
    let f0: Vec<String> = (0..8).map(|_| x.line()).collect();
    let mut tips: Vec<Tip> = vec![x.commit(&f0, 0, &[])];
    let extra = x.mode != GenMode::Unique;
    if extra && x.rng.random_bool(0.5) {
        // A second root with its own `f`, merged in like any branch.
        let f1: Vec<String> = (0..6).map(|_| x.line()).collect();
        tips.push(x.commit(&f1, 0, &[]));
    }
    let mut gv = 0;
    for _ in 0..x.rng.random_range(10..=18) {
        let roll = x.rng.random_range(0..10);
        let b = x.rng.random_range(0..tips.len());
        if roll < 2 {
            // A new branch from any tip.
            tips.push(tips[b].clone());
            continue;
        }
        if roll < 4 && tips.len() > 1 {
            let mut o = x.rng.random_range(0..tips.len() - 1);
            if o >= b {
                o += 1;
            }
            let (p1, p2) = (tips[b].clone(), tips[o].clone());
            if p1.0 == p2.0 {
                continue;
            }
            // An octopus: a third parent, distinct from the other two.
            let p3 = if extra && tips.len() > 2 && x.rng.random_bool(0.3) {
                let t = tips[x.rng.random_range(0..tips.len())].clone();
                Some(t).filter(|t| t.0 != p1.0 && t.0 != p2.0)
            } else {
                None
            };
            let mut f = match &p3 {
                None if x.rng.random_bool(0.5) => p1.2.clone(),
                None => p2.2.clone(),
                Some(p3) => [&p1.2, &p2.2, &p3.2][x.rng.random_range(0..3)].clone(),
            };
            if x.rng.random_bool(0.25) {
                x.edit(&mut f);
            }
            gv += 1;
            let mut parents = vec![p1.0.as_str(), p2.0.as_str()];
            if let Some(p3) = &p3 {
                parents.push(&p3.0);
            }
            tips[b] = x.commit(&f, gv, &parents);
            continue;
        }
        let (id, _, mut f, mut v) = tips[b].clone();
        if x.rng.random_bool(0.2) {
            gv += 1;
            v = gv;
        } else {
            x.edit(&mut f);
        }
        tips[b] = x.commit(&f, v, &[&id]);
    }
    let mut main = tips[0].clone();
    for o in tips.iter().skip(1) {
        if o.0 == main.0 {
            continue;
        }
        let f = if x.rng.random_bool(0.5) {
            main.2.clone()
        } else {
            o.2.clone()
        };
        gv += 1;
        main = x.commit(&f, gv, &[&main.0, &o.0]);
    }
    let len = main.2.len() as u32;
    let start = x.rng.random_range(1..=len);
    let end = x.rng.random_range(start..=len.min(start + 2));
    LineCase {
        tip: main.0,
        tree: main.1,
        path: "f",
        start,
        end,
        ids: x.ids,
    }
}

/// The seeds of the generated cases (see [`gen_mode`]).
const ORACLE_SEEDS: std::ops::Range<u64> = 0..100;

/// Seeds outside [`ORACLE_SEEDS`] that once showed a difference. 1084: two
/// sides bring neighbouring lines of the range to one commit, `c2`, which
/// only deletes the lines between them.
const PINNED_SEEDS: [u64; 1] = [1084];

/// What the product listed for a range, every page followed.
struct LinePages {
    commits: BTreeSet<String>,
    merges: BTreeSet<String>,
    /// Each page's `merge_side_history` entries.
    side: Vec<Vec<Value>>,
    /// How many `skipped` entries each page has.
    skipped: Vec<usize>,
    /// Each page's `complete`.
    complete: Vec<bool>,
}

fn line_pages(core: &Core, args: &Value) -> LinePages {
    let mut a = args.clone();
    a["k"] = json!(3);
    let mut out = LinePages {
        commits: BTreeSet::new(),
        merges: BTreeSet::new(),
        side: Vec::new(),
        skipped: Vec::new(),
        complete: Vec::new(),
    };
    loop {
        let v = call(core, "bob", "line_history", &a);
        for r in ok(&v)["results"]["commits"].as_array().unwrap() {
            let id = r["commit"].as_str().unwrap().to_owned();
            if r["reason"] == "merge" {
                out.merges.insert(id);
            } else {
                out.commits.insert(id);
            }
        }
        out.side.push(side_entries(&v));
        out.skipped
            .push(ok(&v)["skipped"].as_array().unwrap().len());
        out.complete.push(ok(&v)["complete"] == json!(true));
        match ok(&v)["results"]["cursor"].as_str() {
            Some(c) => a["cursor"] = json!(c),
            None => return out,
        }
    }
}

/// A named builder of a fixed line-history case.
type CaseBuilder = (&'static str, fn(&Mini) -> LineCase);

/// Every oracle case: R123's three shapes, the last of them also under
/// paths git decorates in patch headers, a merge with a side that lacks the
/// file, and two linear repeated-line cases (mode `None`), then the generated
/// ones.
fn oracle_cases(mut each: impl FnMut(&str, Option<GenMode>, &Mini, &LineCase)) {
    let fixed: [CaseBuilder; 8] = [
        ("side_same_change", shape_side_same_change),
        ("merge_keeps_side", shape_merge_keeps_side),
        ("merge_reverts_main", shape_merge_reverts_main),
        ("reverts_main_spaced", shape_reverts_main_spaced),
        ("reverts_main_quoted", shape_reverts_main_quoted),
        ("absent_side", shape_absent_side),
        ("dup_lines_linear", shape_dup_lines_linear),
        ("repeated_line", shape_repeated_line),
    ];
    let seeds = || ORACLE_SEEDS.chain(PINNED_SEEDS);
    let scratch = || tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    // The repositories are the same for every oracle test and only read:
    // built once. An index over one goes to the caller's scratch directory.
    let all = cached::dir("line-cases", b"", |d| {
        let store = |name: &str, build: &dyn Fn(&Mini) -> LineCase| {
            let g = Mini::init(scratch(), d.join(format!("{name}.git")));
            let c = build(&g);
            let facts = json!([c.tip, c.tree, c.path, c.start, c.end, c.ids]);
            std::fs::write(d.join(format!("{name}.json")), facts.to_string()).unwrap();
        };
        for (name, build) in fixed {
            store(name, &build);
        }
        // Four at once: the other oracle tests wait for this one.
        let left = Mutex::new(seeds());
        let next = || left.lock().unwrap().next();
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    while let Some(seed) = next() {
                        store(&format!("seed {seed}"), &|g| shape_generated(g, seed));
                    }
                });
            }
        });
    });
    let mut read = |name: &str, mode: Option<GenMode>| {
        let facts = std::fs::read_to_string(all.join(format!("{name}.json"))).unwrap();
        type Facts = (String, String, String, u32, u32, Vec<(String, String)>);
        let (tip, tree, path, start, end, ids): Facts = serde_json::from_str(&facts).unwrap();
        let case = LineCase {
            tip,
            tree,
            path: path.leak(),
            start,
            end,
            ids,
        };
        let g = Mini {
            _dir: scratch(),
            git_dir: all.join(format!("{name}.git")),
        };
        each(name, mode, &g, &case);
    };
    for (name, _) in fixed {
        read(name, None);
    }
    for seed in seeds() {
        read(&format!("seed {seed}"), Some(gen_mode(seed)));
    }
}

/// Per-kind tallies printed by the oracle tests (`--nocapture`).
#[derive(Default)]
struct Tally(std::collections::BTreeMap<String, [u32; 4]>);

impl Tally {
    fn add(&mut self, mode: Option<GenMode>, i: usize) {
        let k = mode.map_or_else(|| "fixed".to_owned(), |m| format!("{m:?}"));
        self.0.entry(k).or_default()[i] += 1;
    }
}

fn oracle_of(g: &Mini, sh: &LineCase) -> lanternfish_oracle::history::OLineHistory {
    lanternfish_oracle::history::HistoryOracle::new(&g.git_dir, HashAlgo::Sha1)
        .line_history(&sh.tip, sh.path.as_bytes(), sh.start, sh.end)
        .unwrap()
}

/// Whether some child-to-parent diff of the case's file aligns
/// differently with git's indent heuristic than without it: the case has
/// repeated lines that git can place more than one way (review M1).
fn alignment_varies(g: &Mini, sh: &LineCase) -> bool {
    let hunks = |p: &str, c: &str, heuristic: &str| -> Vec<String> {
        g.piped(
            &["diff-tree", "-p", "-U0", heuristic, p, c, "--", sh.path],
            b"",
        )
        .lines()
        .filter(|l| l.starts_with("@@"))
        .map(str::to_owned)
        .collect()
    };
    g.piped(&["rev-list", "--parents", &sh.tip], b"")
        .lines()
        .any(|l| {
            let mut f = l.split(' ');
            let c = f.next().unwrap();
            f.any(|p| hunks(p, c, "--indent-heuristic") != hunks(p, c, "--no-indent-heuristic"))
        })
}

fn names(sh: &LineCase, ids: &BTreeSet<String>) -> Vec<String> {
    ids.iter().map(|i| sh.name(i)).collect()
}

/// R156: O5 (line history over every parent, built on plain diffs) is
/// calibrated against git itself. O5 aligns its diffs as `log -L` does
/// (myers, no indent heuristic), so on content with repeated lines the
/// two agree on which commit touched a line. O5's walk under git's merge
/// rule (at a merge unchanged against some parent, follow only the first
/// such parent) lists exactly what plain `log -L` lists, commits and
/// merges, on every case: that checks O5's range mapping, which both walks
/// share. O5 then differs from `log -L` only by the parents it adds: it
/// lists everything `log -L` does, and where no merge had an unchanged
/// parent the two agree. Every commit blame names for a line of the range,
/// with blame aligning as `log -L` does, is in O5's answer too (blame
/// cannot enumerate the range's history, but what it names must be
/// there). Run with `--nocapture` for the tallies per kind of case.
#[test]
fn line_history_oracle_agrees_with_git() {
    // Per kind: cases, no one-sided merge (exact), O5 wider than `log -L`,
    // blame under the product's alignment naming a commit outside O5, and
    // cases with a diff whose alignment depends on the indent heuristic.
    let mut varies = std::collections::BTreeMap::<String, u32>::new();
    let mut t = Tally::default();
    oracle_cases(|name, mode, g, sh| {
        let o = oracle_of(g, sh);
        let hx = lanternfish_oracle::history::HistoryOracle::new(&g.git_dir, HashAlgo::Sha1);
        let (path, s, e) = (sh.path.as_bytes(), sh.start, sh.end);
        let rule = hx.line_history_git_rule(&sh.tip, path, s, e).unwrap();
        let (mut log, mut log_merges) = (BTreeSet::new(), BTreeSet::new());
        for (id, merge) in hx.line_log(&sh.tip, path, s, e).unwrap() {
            if merge {
                log_merges.insert(id);
            } else {
                log.insert(id);
            }
        }
        t.add(mode, 0);
        assert_eq!(names(sh, &rule.commits), names(sh, &log), "{name}: commits");
        assert_eq!(
            names(sh, &rule.merges_changed),
            names(sh, &log_merges),
            "{name}: merges"
        );
        let extra: BTreeSet<_> = log.difference(&o.commits).cloned().collect();
        assert!(
            extra.is_empty(),
            "{name}: log -L lists {:?} that O5 does not",
            names(sh, &extra)
        );
        let extra: BTreeSet<_> = log_merges.difference(&o.merges_changed).cloned().collect();
        assert!(
            extra.is_empty(),
            "{name}: log -L lists merges {:?} that O5 does not",
            names(sh, &extra)
        );
        if o.merges_one_side.is_empty() {
            t.add(mode, 1);
            assert_eq!(names(sh, &log), names(sh, &o.commits), "{name}");
            assert_eq!(
                names(sh, &log_merges),
                names(sh, &o.merges_changed),
                "{name}"
            );
        }
        if o.commits != log {
            t.add(mode, 2);
        }
        let mut found = o.commits.clone();
        found.extend(o.merges_changed.iter().cloned());
        let in_range =
            |l: &lanternfish_oracle::history::OBlameLine| (s..=e).contains(&l.final_line);
        for l in hx.blame_as_line_log(&sh.tip, path).unwrap() {
            if in_range(&l) {
                assert!(
                    found.contains(&l.commit),
                    "{name}: blame names {} for line {}, O5 does not",
                    sh.name(&l.commit),
                    l.final_line
                );
            }
        }
        // Not asserted: where the product's blame (indent heuristic on)
        // aligns differently, it can name a commit outside O5 (and so
        // outside `log -L`). Counted to show the repeated-line cases reach
        // that.
        let differs = hx
            .blame(&sh.tip, path)
            .unwrap()
            .iter()
            .any(|l| in_range(l) && !found.contains(&l.commit));
        if differs {
            t.add(mode, 3);
        }
        if alignment_varies(g, sh) {
            let k = mode.map_or_else(|| "fixed".to_owned(), |m| format!("{m:?}"));
            *varies.entry(k).or_default() += 1;
        }
    });
    for (k, [n, exact, wider, differs]) in &t.0 {
        let v = varies.get(k).copied().unwrap_or(0);
        println!(
            "{k}: {n} cases, {exact} exact, {wider} wider, {v} with a heuristic-dependent diff, \
             {differs} where blame's alignment names a commit outside O5"
        );
    }
    // Neither side of the calibration may be vacuous, and the
    // repeated-line cases must include ones where alignment matters.
    let sum = |i: usize| t.0.values().map(|v| v[i]).sum::<u32>();
    assert!(sum(1) >= 3, "only {} cases had no one-sided merge", sum(1));
    assert!(sum(2) >= 3, "only {} cases where O5 adds commits", sum(2));
    assert!(sum(3) >= 1, "no case where blame's alignment matters");
    let dup = varies.get("Dup").copied().unwrap_or(0);
    assert!(
        dup >= 10,
        "only {dup} repeated-line cases with a heuristic-dependent diff"
    );
}

/// How O5 and O6 differ, or `None`. `between` is what O5 lists and O6 does
/// not by construction (`line_history_between_sides`): O5 must list all of
/// it, and nothing else that O6 lacks. A merge has no such exception.
fn oracles_differ(
    sh: &LineCase,
    o5: &lanternfish_oracle::history::OLineHistory,
    o6: &lanternfish_oracle::history::OLineHistory,
    between: &BTreeSet<String>,
) -> Option<String> {
    let want: BTreeSet<String> = o6.commits.union(between).cloned().collect();
    (o5.commits != want || o5.merges_changed != o6.merges_changed).then(|| {
        format!(
            "O5 {:?} {:?}, O6 {:?} {:?}, deletions between sides {:?}",
            names(sh, &o5.commits),
            names(sh, &o5.merges_changed),
            names(sh, &o6.commits),
            names(sh, &o6.merges_changed),
            names(sh, between)
        )
    })
}

/// The exception of [`oracles_differ`] on the case that needs it, seed
/// 1084: it is `c2` alone, whose diff has only deletions, and it hides no
/// other difference. Any other commit added to O5, any commit taken from
/// it (`c2` too), and any merge added is still a difference.
#[test]
fn line_history_oracles_differ_only_by_a_deletion_between_sides() {
    let g = Mini::new();
    let sh = shape_generated(&g, 1084);
    let hx = lanternfish_oracle::history::HistoryOracle::new(&g.git_dir, HashAlgo::Sha1);
    let (path, s, e) = (sh.path.as_bytes(), sh.start, sh.end);
    let o5 = oracle_of(&g, &sh);
    let o6 = hx
        .line_history_paths(&sh.tip, path, s, e, 4096)
        .unwrap()
        .unwrap();
    let between = hx.line_history_between_sides(&sh.tip, path, s, e).unwrap();
    assert_eq!(names(&sh, &between), ["c2"]);
    let c2 = between.first().unwrap();
    assert!(!o6.commits.contains(c2));
    let diff = g.piped(
        &["diff-tree", "-p", "-U0", &format!("{c2}^"), c2, "--", "f"],
        b"",
    );
    let hunks: Vec<_> = diff.lines().filter(|l| l.starts_with("@@")).collect();
    assert!(!hunks.is_empty());
    assert!(hunks.iter().all(|h| h.contains(",0 @@")), "{hunks:?}");

    assert_eq!(oracles_differ(&sh, &o5, &o6, &between), None);
    assert!(oracles_differ(&sh, &o5, &o6, &BTreeSet::new()).is_some());
    let mut others = 0;
    for (name, id) in &sh.ids {
        let mut o = o5.clone();
        if !o.commits.remove(id) {
            o.commits.insert(id.clone());
            others += 1;
        }
        assert!(oracles_differ(&sh, &o, &o6, &between).is_some(), "{name}");
        let mut o = o5.clone();
        if !o.merges_changed.remove(id) {
            o.merges_changed.insert(id.clone());
        }
        assert!(oracles_differ(&sh, &o, &o6, &between).is_some(), "{name}");
    }
    assert!(others >= 3, "only {others} commits outside O5");
}

/// R156 stage 2: the two line-history oracles agree. O6 lets git map the
/// range itself (plain `log -L` along every root path, each merge grafted
/// to one parent), so it shares no line arithmetic with O5 or with the
/// product's walk, which is O5's method in other data structures. Equal
/// commits and changed merges on every case, but for the deletions between
/// two sides that O5 lists by its union rule ([`oracles_differ`]); a case with too many paths for
/// O6 is counted and must stay rare.
#[test]
fn line_history_oracles_agree() {
    const MAX_PATHS: usize = 4096;
    let (mut n, mut skipped, mut paths_wider) = (0u32, Vec::new(), 0u32);
    let mut bad = Vec::new();
    oracle_cases(|name, _, g, sh| {
        let o5 = oracle_of(g, sh);
        let hx = lanternfish_oracle::history::HistoryOracle::new(&g.git_dir, HashAlgo::Sha1);
        let Some(o6) = hx
            .line_history_paths(&sh.tip, sh.path.as_bytes(), sh.start, sh.end, MAX_PATHS)
            .unwrap()
        else {
            skipped.push(name.to_owned());
            return;
        };
        n += 1;
        let between = hx
            .line_history_between_sides(&sh.tip, sh.path.as_bytes(), sh.start, sh.end)
            .unwrap();
        if !between.is_empty() {
            println!("{name}: deletions between sides {:?}", names(sh, &between));
        }
        if let Some(d) = oracles_differ(sh, &o5, &o6, &between) {
            bad.push(format!("{name}: {d}"));
        }
        if !o5.merges_one_side.is_empty() {
            paths_wider += 1;
        }
    });
    println!(
        "O5 == O6: {n} cases compared ({paths_wider} with a one-sided merge), {} skipped \
         (over {MAX_PATHS} paths): {skipped:?}",
        skipped.len()
    );
    assert!(bad.is_empty(), "{} differ:\n{}", bad.len(), bad.join("\n"));
    assert!(skipped.len() <= 5, "O6 skipped {} cases", skipped.len());
    assert!(
        paths_wider >= 20,
        "only {paths_wider} cases where O6 must leave git's rule"
    );
}

/// R156: the full answer under the paging contract. A page that ends at
/// the caller's `k` is `complete: false` with a cursor and is not a
/// shortfall, so `on_incomplete: "error"`, which refuses every real one,
/// must answer every page. On every case the pages of three rows, in
/// order, are the rows of one large page; the large page and the last
/// small one say `complete: true`; nothing is skipped; and the rows are
/// exactly O5's.
#[test]
fn line_history_pages_equal_the_oracle() {
    let (mut cases, mut paged, mut rows) = (0u32, 0u32, 0usize);
    let mut bad = Vec::new();
    oracle_cases(|name, _, g, sh| {
        let o = oracle_of(g, sh);
        let core = core_on(&g.snap(&sh.tip, &sh.tree), small_vis(), true, None);
        let ask = |k: u32| {
            let mut a = sh.args();
            a["k"] = json!(k);
            a["on_incomplete"] = json!("error");
            let mut got: Vec<(String, bool)> = Vec::new();
            let mut pages = 0u32;
            loop {
                let v = call(&core, "bob", "line_history", &a);
                assert!(v.get("ok").is_some(), "{name}: page refused: {v}");
                let r = ok(&v);
                assert_eq!(r["skipped"], json!([]), "{name}: {v}");
                for c in r["results"]["commits"].as_array().unwrap() {
                    let id = c["commit"].as_str().unwrap().to_owned();
                    got.push((id, c["reason"] == "merge"));
                }
                pages += 1;
                let cursor = r["results"]["cursor"].as_str();
                assert_eq!(r["complete"], json!(cursor.is_none()), "{name}: {v}");
                match cursor {
                    Some(c) => a["cursor"] = json!(c),
                    None => return (got, pages),
                }
            }
        };
        let (all, one) = ask(50);
        assert_eq!(one, 1, "{name}: the large page did not hold every row");
        let (small, pages) = ask(3);
        assert_eq!(small, all, "{name}: the pages differ from one answer");
        let pick = |merge: bool| -> BTreeSet<String> {
            let of = all.iter().filter(|(_, m)| *m == merge);
            of.map(|(id, _)| id.clone()).collect()
        };
        let (commits, merges) = (pick(false), pick(true));
        if commits.len() + merges.len() != all.len() {
            bad.push(format!("{name}: a commit is listed twice"));
        }
        if commits != o.commits || merges != o.merges_changed {
            bad.push(format!(
                "{name}: listed {:?} {:?}, O5 {:?} {:?}",
                names(sh, &commits),
                names(sh, &merges),
                names(sh, &o.commits),
                names(sh, &o.merges_changed)
            ));
        }
        cases += 1;
        paged += u32::from(pages > 1);
        rows += all.len();
    });
    println!(
        "product == O5: {cases} cases, {paged} of several pages, {rows} rows, {} differ",
        bad.len()
    );
    assert!(bad.is_empty(), "{} differ:\n{}", bad.len(), bad.join("\n"));
    assert!(paged >= 20, "only {paged} cases of several pages");
}

/// R156 review M1: O5 aligns as `log -L` does. On the linear repeated-line
/// case it lists `root` (the inserted lines align at 6-7), as `log -L`
/// does, while the product's blame, with the indent heuristic, names
/// `child` for lines 4-5: the case tells the two alignments apart.
#[test]
fn line_history_oracle_aligns_as_line_log() {
    let g = Mini::new();
    let sh = shape_dup_lines_linear(&g);
    let o = oracle_of(&g, &sh);
    assert_eq!(names(&sh, &o.commits), ["root"]);
    assert!(o.merges_changed.is_empty() && o.merges_one_side.is_empty());
    let hx = lanternfish_oracle::history::HistoryOracle::new(&g.git_dir, HashAlgo::Sha1);
    let log: Vec<_> = hx
        .line_log(&sh.tip, b"f", 4, 5)
        .unwrap()
        .into_iter()
        .map(|(id, _)| sh.name(&id))
        .collect();
    assert_eq!(log, ["root"]);
    let blame: BTreeSet<_> = hx
        .blame(&sh.tip, b"f")
        .unwrap()
        .into_iter()
        .filter(|l| (4..=5).contains(&l.final_line))
        .map(|l| sh.name(&l.commit))
        .collect();
    assert_eq!(blame.into_iter().collect::<Vec<_>>(), ["child"]);
}

/// R156: when the walk over every parent fails (here git exits at once on
/// its diff stream), the answer is `log -L`'s alone. What it lists is never
/// outside O5's answer; whatever it misses is disclosed on every page by a
/// `merge_side_history` shortfall, whose count, when it has one, covers
/// the missing rows (commits and changed merges), with `complete: false`;
/// and with no such entry the answer equals O5's. Run with `--nocapture`
/// to see the misses per case.
#[test]
fn line_history_misses_only_what_it_discloses() {
    // Per kind: cases, cases with a miss, rows missed.
    let mut t = Tally::default();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let git = fake_git(
        dir.path(),
        "no-walk",
        "for a in \"$@\"; do case \"$a\" in --always) exit 1;; esac; done",
    );
    oracle_cases(|name, mode, g, sh| {
        let o = oracle_of(g, sh);
        let snap = g.snap(&sh.tip, &sh.tree);
        let core = mini_core_with_git(&snap, git.clone(), Budgets::default());
        let got = line_pages(&core, &sh.args());
        t.add(mode, 0);
        let extra: BTreeSet<_> = got.commits.difference(&o.commits).cloned().collect();
        assert!(
            extra.is_empty(),
            "{name}: line_history lists {:?} outside O5",
            names(sh, &extra)
        );
        let extra: BTreeSet<_> = got.merges.difference(&o.merges_changed).cloned().collect();
        assert!(
            extra.is_empty(),
            "{name}: line_history lists merges {:?} outside O5",
            names(sh, &extra)
        );
        // A missed changed merge is a missed row too, and must be disclosed
        // like a missed commit.
        let want: BTreeSet<_> = o.commits.union(&o.merges_changed).cloned().collect();
        let have: BTreeSet<_> = got.commits.union(&got.merges).cloned().collect();
        let missing: BTreeSet<_> = want.difference(&have).cloned().collect();
        if !missing.is_empty() {
            t.add(mode, 1);
            for _ in &missing {
                t.add(mode, 2);
            }
            println!("{name}: misses {:?}", names(sh, &missing));
        }
        for (page, complete) in got.side.iter().zip(&got.complete) {
            if page.is_empty() {
                assert!(
                    missing.is_empty(),
                    "{name}: misses {:?} with no merge_side_history entry",
                    names(sh, &missing)
                );
                continue;
            }
            assert_eq!(page.len(), 1, "{name}: {page:?}");
            assert!(!complete, "{name}: merge_side_history on a complete page");
            if let Some(n) = page[0]["count"].as_u64() {
                assert!(
                    n >= missing.len() as u64,
                    "{name}: count {n} below the {} missing {:?}",
                    missing.len(),
                    names(sh, &missing)
                );
            }
        }
    });
    for (k, [n, cases, rows, _]) in &t.0 {
        println!("{k}: {n} cases, {cases} miss {rows} rows (commits and changed merges)");
    }
    let missing_cases: u32 = t.0.values().map(|v| v[1]).sum();
    assert!(
        missing_cases >= 3,
        "only {missing_cases} cases miss a commit"
    );
}

/// R156: the full answer. On every case `line_history` lists exactly O5's
/// non-merge commits and, as `reason: "merge"` rows, exactly the merges
/// O5 finds changed against every parent. No page has a skipped entry. A
/// page that carries a cursor says `complete: false` and the last page says
/// `true`, as for every paged answer.
#[test]
fn line_history_equals_the_oracle() {
    let mut bad = Vec::new();
    oracle_cases(|name, _, g, sh| {
        let o = oracle_of(g, sh);
        let core = core_on(&g.snap(&sh.tip, &sh.tree), small_vis(), true, None);
        let got = line_pages(&core, &sh.args());
        let diff = |want: &BTreeSet<String>, have: &BTreeSet<String>| {
            let missing: BTreeSet<_> = want.difference(have).cloned().collect();
            let extra: BTreeSet<_> = have.difference(want).cloned().collect();
            format!(
                "missing {:?} extra {:?}",
                names(sh, &missing),
                names(sh, &extra)
            )
        };
        if got.commits != o.commits {
            bad.push(format!(
                "{name}: commits {}",
                diff(&o.commits, &got.commits)
            ));
        }
        if got.merges != o.merges_changed {
            bad.push(format!(
                "{name}: merges {}",
                diff(&o.merges_changed, &got.merges)
            ));
        }
        // `line_pages` asks until a page has no cursor: that is the last.
        let last = got.complete.len() - 1;
        let paged = got.complete.iter().enumerate();
        if got.skipped.iter().any(|n| *n != 0) || paged.into_iter().any(|(i, c)| *c != (i == last))
        {
            bad.push(format!(
                "{name}: a page has a skipped entry, or its `complete` is not as documented: \
                 {:?} {:?}",
                got.skipped, got.complete
            ));
        }
    });
    assert!(
        bad.is_empty(),
        "{} differences:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// A row's served ranges. A side with no lines starts at 0, as in O5.
fn served_ranges(row: &Value) -> BTreeSet<ORange> {
    let n = |r: &Value, k: &str| u32::try_from(r[k].as_u64().unwrap()).unwrap();
    let of = |r: &Value| ORange {
        old_start: if n(r, "old_len") == 0 {
            0
        } else {
            n(r, "old_start")
        },
        old_len: n(r, "old_len"),
        new_start: n(r, "new_start"),
        new_len: n(r, "new_len"),
    };
    let ranges = row["ranges"].as_array();
    ranges.into_iter().flatten().map(of).collect()
}

/// R156: the ranges of every listed commit, not only its id. Where a merge
/// may hide a change they are exactly O5's, on both sides. Elsewhere the
/// answer is `log -L`'s alone, and git prints the old side line by line, so
/// only the commit's own side is compared. In every case each range that
/// plain `log -L` prints along one path to a root (O6) lies inside a served
/// one.
#[test]
fn line_history_ranges_equal_the_oracle() {
    let (mut exact, mut on_paths, mut joined) = (0u32, 0u32, 0u32);
    let mut bad = Vec::new();
    oracle_cases(|name, _, g, sh| {
        let o5 = oracle_of(g, sh);
        let rec = Arc::new(Rec::default());
        let snap = g.snap(&sh.tip, &sh.tree);
        let core = core_on(&snap, small_vis(), true, Some(rec.clone()));
        let mut a = sh.args();
        a["k"] = json!(50);
        let v = call(&core, "bob", "line_history", &a);
        let walked = rec.take().iter().any(|(a, _)| is_full_walk(a));
        let mut got = std::collections::BTreeMap::new();
        for r in ok(&v)["results"]["commits"].as_array().unwrap() {
            if r["reason"] == "merge" {
                assert!(r["ranges"].is_null(), "{name}: {r}");
            } else {
                got.insert(r["commit"].as_str().unwrap().to_owned(), served_ranges(r));
            }
        }
        let new_side = |m: &BTreeSet<ORange>| -> Vec<(u32, u32)> {
            m.iter().map(|r| (r.new_start, r.new_len)).collect()
        };
        for (id, want) in &o5.ranges {
            let have = got.remove(id).unwrap_or_default();
            exact += u32::from(walked);
            if new_side(&have) != new_side(want) || (walked && have != *want) {
                bad.push(format!("{name}: {}: {have:?}, O5 {want:?}", sh.name(id)));
            }
            got.insert(id.clone(), have);
        }
        assert_eq!(got.len(), o5.ranges.len(), "{name}: rows O5 does not have");
        let hx = lanternfish_oracle::history::HistoryOracle::new(&g.git_dir, HashAlgo::Sha1);
        let o6 = hx
            .line_history_paths(&sh.tip, sh.path.as_bytes(), sh.start, sh.end, 4096)
            .unwrap();
        for (id, paths) in o6.iter().flat_map(|o| &o.ranges) {
            let have = got.get(id).cloned().unwrap_or_default();
            joined += u32::from(new_side(paths) != new_side(&have));
            for p in paths {
                on_paths += 1;
                let inside = |r: &ORange| {
                    r.new_start <= p.new_start && p.new_start + p.new_len <= r.new_start + r.new_len
                };
                if !have.iter().any(inside) {
                    bad.push(format!("{name}: {}: {have:?}, O6 {p:?}", sh.name(id)));
                }
            }
        }
    });
    println!(
        "{exact} commits with exactly O5's ranges, {on_paths} ranges of single paths inside \
         them, {joined} commits where paths have different ranges"
    );
    assert!(bad.is_empty(), "{} differ:\n{}", bad.len(), bad.join("\n"));
    assert!(exact >= 200, "only {exact} commits compared on both sides");
    assert!(
        joined >= 5,
        "only {joined} commits with ranges of several paths"
    );
}

/// A file changed by `n` main commits after `s1` and the merge of
/// case 1, so a one-row page has many successors.
fn paged_merge_repo(g: &Mini) -> (String, String) {
    let base = g.commit(&g.tree(&[("f", b"a\nb\nc\n")]), &[], 1);
    let side = g.tree(&[("f", b"a\nC\nc\n")]);
    let s1 = g.commit(&side, &[&base], 2);
    let m1 = g.commit(&g.tree(&[("f", b"a\nB\nc\n")]), &[&base], 3);
    let mut tip = g.commit(&side, &[&m1, &s1], 4);
    let mut tree = side;
    for n in 0..3 {
        tree = g.tree(&[("f", format!("a\nD{n}\nc\n").as_bytes())]);
        tip = g.commit(&tree, &[&tip], 5 + n);
    }
    (tip, tree)
}

/// Does a spawn run one of the merge-side checks?
fn is_side_check(args: &[OsString]) -> bool {
    args.iter().any(|a| a == "rev-list") && args.iter().any(|a| a == "--count" || a == "--merges")
}

/// R123 review M3: the merge-side check, and the walk over every parent
/// it calls for, run once, on the first page; later pages are served from
/// the retained run without running git again, and agree that the answer
/// is complete.
#[test]
fn line_history_checks_merge_sides_once_per_run() {
    let g = Mini::new();
    let (tip, tree) = paged_merge_repo(&g);
    let rec = Arc::new(Rec::default());
    let core = core_on(&g.snap(&tip, &tree), small_vis(), true, Some(rec.clone()));
    let args =
        json!({"repo": "fixtures/small", "path": "f", "start_line": 2, "end_line": 2, "k": 1});
    let first = call(&core, "bob", "line_history", &args);
    let first_spawns = rec.take();
    assert!(
        first_spawns.iter().any(|(a, _)| is_side_check(a)),
        "page 1 ran no check"
    );
    assert!(
        first_spawns.iter().any(|(a, _)| is_full_walk(a)),
        "page 1 ran no walk over every parent"
    );
    let mut ids = line_ids(&first);
    let mut a = args.clone();
    let mut page = first;
    while let Some(c) = ok(&page)["results"]["cursor"].as_str() {
        a["cursor"] = json!(c);
        page = call(&core, "bob", "line_history", &a);
        let later: Vec<_> = rec
            .take()
            .into_iter()
            .filter(|(a, _)| is_side_check(a) || is_full_walk(a) || a.iter().any(|x| x == "log"))
            .collect();
        assert!(later.is_empty(), "a later page ran git again: {later:?}");
        assert!(side_entries(&page).is_empty(), "{page}");
        ids.extend(line_ids(&page));
    }
    // `m1`, which `log -L` skips, is among the rows.
    assert_eq!(ids.len(), 6, "{ids:?}");
}

/// A core whose history commands run `git`.
fn mini_core_with_git(
    snap: &Arc<dyn IndexSnapshot>,
    git: std::path::PathBuf,
    budgets: Budgets,
) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        small_vis(),
        clock(),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            budgets,
            history: HistoryConfig {
                git: Some(git),
                ..Default::default()
            },
            ..Default::default()
        },
    )
}

/// Does a spawn belong to the walk over every parent?
fn is_full_walk(args: &[OsString]) -> bool {
    args.iter().any(|a| a == "--full-history") && args.iter().any(|a| a == "--topo-order")
        || args.iter().any(|a| a == "--always")
}

/// R156: a walk over every parent that fails (here git hangs on its
/// diff stream until the deadline) keeps `log -L`'s rows and discloses the
/// shortfall with no count, as when the merge-side check fails: never a
/// silent short answer.
#[test]
fn line_history_discloses_when_the_walk_over_every_parent_fails() {
    let g = Mini::new();
    let sh = shape_side_same_change(&g);
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let git = fake_git(
        dir.path(),
        "slow-walk",
        "for a in \"$@\"; do case \"$a\" in --always) exec /bin/sleep 60;; esac; done",
    );
    let core = mini_core_with_git(
        &g.snap(&sh.tip, &sh.tree),
        git,
        Budgets {
            wall_batch: Some(std::time::Duration::from_secs(10)),
            ..Budgets::default()
        },
    );
    let v = call(&core, "bob", "line_history", &sh.args());
    let ids: Vec<String> = line_ids(&v).iter().map(|i| sh.name(i)).collect();
    assert_eq!(ids, ["m1", "c1"], "{v}");
    let e = side_entries(&v);
    assert_eq!(e.len(), 1, "{v}");
    assert_eq!(e[0]["suggested"]["hint"], json!(SIDE_HINT), "{v}");
    assert_eq!(ok(&v)["complete"], json!(false), "{v}");
}

/// R156, hidden equals absent: the walk over every parent starts from the
/// visible tip alone. Hidden refs whose commits build on every commit of
/// the visible history, change the same lines and merge its sides leave
/// the answer and the git commands (arguments and input) as they are
/// without them.
#[test]
fn line_history_walk_ignores_hidden_commits() {
    let run = |hidden: bool| {
        let g = Mini::new();
        let sh = shape_merge_keeps_side(&g);
        g.piped(&["update-ref", "refs/heads/main", &sh.tip], b"");
        if hidden {
            let t = g.tree(&[("f", b"a\nHIDDEN\nc\n")]);
            let mut last = sh.tip.clone();
            for (n, (_, id)) in sh.ids.iter().enumerate() {
                last = g.commit(&t, &[id, &last], 10 + n as i64);
                g.piped(&["update-ref", &format!("refs/heads/h{n}"), &last], b"");
            }
        }
        let rec = Arc::new(Rec::default());
        let core = core_on(
            &g.snap(&sh.tip, &sh.tree),
            small_vis(),
            true,
            Some(rec.clone()),
        );
        let v = call(&core, "bob", "line_history", &sh.args());
        (
            ok(&v)["results"].clone(),
            ok(&v)["skipped"].clone(),
            rec.take(),
        )
    };
    let (absent, hidden) = (run(false), run(true));
    assert!(absent.2.iter().any(|(a, _)| is_full_walk(a)), "no walk ran");
    assert_eq!(absent, hidden);
}

/// R123 review M3: a merge-side check that fails (here git hangs on it
/// until the deadline) keeps the page's rows and adds the entry with no
/// count, a shortfall; a later page is served, never `snapshot_expired`.
#[test]
fn line_history_keeps_rows_when_the_merge_side_check_fails() {
    let g = Mini::new();
    let (tip, tree) = paged_merge_repo(&g);
    let snap = g.snap(&tip, &tree);
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let git = fake_git(
        dir.path(),
        "slow-side",
        "for a in \"$@\"; do case \"$a\" in --count|--merges|--no-merges) \
         exec /bin/sleep 60;; esac; done",
    );
    // The wall is long enough that a loaded machine finishes the spawns
    // before the merge-side check; the hang is what ends the check.
    let core = Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        small_vis(),
        clock(),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            budgets: Budgets {
                wall_batch: Some(std::time::Duration::from_secs(10)),
                ..Budgets::default()
            },
            history: HistoryConfig {
                git: Some(git),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let args =
        json!({"repo": "fixtures/small", "path": "f", "start_line": 2, "end_line": 2, "k": 1});
    let first = call(&core, "bob", "line_history", &args);
    assert_eq!(line_ids(&first).len(), 1, "{first}");
    assert_eq!(line_ids(&first)[0], tip, "{first}");
    let e = side_entries(&first);
    assert_eq!(e.len(), 1, "{first}");
    assert_eq!(e[0]["count"], json!(null), "{first}");
    assert_eq!(ok(&first)["complete"], json!(false), "{first}");
    let cursor = ok(&first)["results"]["cursor"].as_str().unwrap().to_owned();
    let mut a = args.clone();
    a["cursor"] = json!(cursor);
    let second = call(&core, "bob", "line_history", &a);
    assert_eq!(line_ids(&second).len(), 1, "{second}");
    assert_eq!(side_entries(&second), e, "{second}");
}

/// The toolset: off by default; on, only on the default arm; the three
/// tools listed after every other; and their classes.
#[test]
fn history_tools_gating_and_classes() {
    use lanternfish_server::admission::{Class, call_class};
    let off = Toolset::default();
    assert!(!off.has_history());
    for t in ["file_history", "blame", "line_history"] {
        assert!(!off.contains(t));
    }
    let on = Toolset::default().with_history(true).unwrap();
    let names = on.names();
    assert_eq!(
        &names[names.len() - 5..],
        [
            "file_history",
            "blame",
            "line_history",
            "list_commits",
            "read_commit"
        ]
    );
    for t in ["list_commits", "read_commit"] {
        assert!(!off.contains(t));
    }
    assert_eq!(call_class("list_commits", &json!({})), Class::Interactive);
    assert_eq!(call_class("read_commit", &json!({})), Class::Interactive);
    assert_eq!(
        call_class("read_commit", &json!({"patch": false})),
        Class::Interactive
    );
    assert_eq!(
        call_class("read_commit", &json!({"patch": true})),
        Class::Batch
    );
    assert!(on.orders().contains(&"history"));
    assert!(!off.orders().contains(&"history"));
    assert_eq!(call_class("file_history", &json!({})), Class::Interactive);
    assert_eq!(call_class("blame", &json!({})), Class::Batch);
    assert_eq!(call_class("line_history", &json!({})), Class::Batch);
    // The tools refuse on a server without history, like any unknown tool.
    let b = built(Hidden::None);
    let core = Core::with_config(
        Arc::new(StaticSource::new(b.snap.clone())),
        Arc::new(rules()),
        clock(),
        CoreConfig::default(),
    );
    let v = call(
        &core,
        "bob",
        "file_history",
        &json!({"repo": REPO, "path": "src"}),
    );
    assert_eq!(err_code(&v), "unknown_tool");
}

/// P21: blame serves at most `blame_max_lines`, refuses a larger range,
/// and k is bounded.
#[test]
fn history_bounds() {
    let b = built(Hidden::None);
    let core = Core::with_config(
        Arc::new(StaticSource::new(b.snap.clone())),
        Arc::new(rules()),
        clock(),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            history: HistoryConfig {
                blame_max_lines: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let v = call(
        &core,
        "bob",
        "blame",
        &json!({"repo": REPO, "path": "src/b.rs", "start_line": 1, "end_line": 3}),
    );
    assert_eq!(err_code(&v), "invalid_argument");
    let v = call(
        &core,
        "bob",
        "blame",
        &json!({"repo": REPO, "path": "src/b.rs"}),
    );
    let r = ok(&v);
    assert_eq!(r["complete"], json!(false));
    assert_eq!(r["results"]["lines"].as_array().unwrap().len(), 2);
    assert_eq!(r["truncation_reason"]["kind"], json!("cap"));
    assert_eq!(r["order"], json!("history"));
    for k in [0, 201] {
        let v = call(
            &core,
            "bob",
            "file_history",
            &json!({"repo": REPO, "path": "src", "k": k}),
        );
        assert_eq!(err_code(&v), "invalid_argument");
    }
}

/// A core whose history walks run `git` (a fake) under a short batch
/// deadline.
fn core_with_git(snap: &Arc<dyn IndexSnapshot>, git: &Path) -> Core {
    core_with_git_wall(snap, git, std::time::Duration::from_secs(3))
}

/// [`core_with_git`] under a batch deadline of `wall`.
fn core_with_git_wall(
    snap: &Arc<dyn IndexSnapshot>,
    git: &Path,
    wall: std::time::Duration,
) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        Arc::new(rules()),
        clock(),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            budgets: Budgets {
                wall_batch: Some(wall),
                ..Budgets::default()
            },
            history: HistoryConfig {
                git: Some(git.to_path_buf()),
                ..Default::default()
            },
            ..Default::default()
        },
    )
}

/// A fake git: `body` runs first (it may exit or exec), then the real git.
fn fake_git(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
    let script = dir.join(name);
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n{body}\nexec '{}' \"$@\"\n",
            lanternfish_core::git::git_binary().display()
        ),
    )
    .unwrap();
    let mut perm = std::fs::metadata(&script).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o755);
    std::fs::set_permissions(&script, perm).unwrap();
    script
}

/// LOW 2 (design decision): a deadline inside the ancestry check answers
/// exactly as a blamed id that is absent or hidden does: the same
/// `history_unavailable` skip, whose hint names no cause (content can
/// trigger it, so it is not "an operator matter").
#[test]
fn history_ancestry_deadline_equals_absent_id() {
    let b = built(Hidden::Base);
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let blamed = |id: &str| {
        format!(
            "for a in \"$@\"; do if [ \"$a\" = blame ]; then /bin/cat >/dev/null; \
             printf '{id} 1 1 1\\nauthor x\\nfilename lit/a\\n\\ta changed\\n'; exit 0; fi; done"
        )
    };
    let gits = [
        (
            "hang",
            fake_git(
                dir.path(),
                "hang",
                "for a in \"$@\"; do if [ \"$a\" = --max-count=1 ]; then exec /bin/sleep 60; fi; done",
            ),
        ),
        ("absent", fake_git(dir.path(), "absent", &blamed(RANDOM))),
        (
            "hidden",
            fake_git(dir.path(), "hidden", &blamed(b.fx.id("hidden"))),
        ),
    ];
    let args = json!({"repo": REPO, "path": "lit/a", "start_line": 1, "end_line": 1});
    let mut answers = Vec::new();
    for (case, git) in &gits {
        // Only the hang needs a deadline to pass, and it must pass inside
        // the ancestry check, not in the spawns before it (file lines,
        // probe, blame): those answer `budget`. So the hang gets a wide
        // margin over their cost, and the absent and hidden ids, which
        // must not depend on wall time at all, get a deadline they never
        // reach. A loaded machine cut the absent id's blame at 3 s once.
        let wall = if *case == "hang" { 10 } else { 120 };
        let core = core_with_git_wall(&b.snap, git, std::time::Duration::from_secs(wall));
        let mut v = vec![call(&core, "bob", "blame", &args)];
        normalize(&mut v);
        let r = ok(&v[0]);
        assert_eq!(r["complete"], json!(false), "{case}");
        assert_eq!(r["results"]["lines"], json!([]), "{case}");
        assert_eq!(
            r["skipped"][0]["reason"],
            json!("history_unavailable"),
            "{case}"
        );
        let hint = r["skipped"][0]["suggested"]["hint"].as_str().unwrap();
        assert!(!hint.contains("operator"), "{case}: {hint}");
        answers.push(v.remove(0));
    }
    assert_eq!(answers[0], answers[1], "hang vs absent");
    assert_eq!(answers[1], answers[2], "absent vs hidden");
}

/// A request refused before any spawn (a zero deadline) answers the same
/// `budget` skip, byte for byte, whatever id the blame would have named:
/// an absent id, a hidden id and an ancestry check that would hang. No
/// fake git runs here, so this does not exercise any id-dependent path.
/// The leak mutations (a different kind, mapping or spawn count for a
/// hidden id in the ancestry check) are caught by
/// `history_ancestry_deadline_equals_absent_id` and the usable test
/// `history_usable_deadline_equals_absent`.
#[test]
fn history_cut_before_ancestry_is_one_answer() {
    let b = built(Hidden::Base);
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let blamed = |id: &str| {
        format!(
            "for a in \"$@\"; do if [ \"$a\" = blame ]; then /bin/cat >/dev/null; \
             printf '{id} 1 1 1\\nauthor x\\nfilename lit/a\\n\\ta changed\\n'; exit 0; fi; done"
        )
    };
    let gits = [
        (
            "hang",
            fake_git(
                dir.path(),
                "hang",
                "for a in \"$@\"; do if [ \"$a\" = --max-count=1 ]; then exec /bin/sleep 60; fi; done",
            ),
        ),
        ("absent", fake_git(dir.path(), "absent", &blamed(RANDOM))),
        (
            "hidden",
            fake_git(dir.path(), "hidden", &blamed(b.fx.id("hidden"))),
        ),
    ];
    let args = json!({"repo": REPO, "path": "lit/a", "start_line": 1, "end_line": 1});
    let mut answers = Vec::new();
    for (case, git) in &gits {
        // A zero deadline refuses the first spawn (file lines) itself.
        let core = core_with_git_wall(&b.snap, git, std::time::Duration::ZERO);
        let mut v = vec![call(&core, "bob", "blame", &args)];
        normalize(&mut v);
        let r = ok(&v[0]);
        assert_eq!(r["complete"], json!(false), "{case}");
        assert_eq!(r["results"]["lines"], json!([]), "{case}");
        assert_eq!(r["skipped"][0]["reason"], json!("budget"), "{case}");
        answers.push(v.remove(0));
    }
    assert_eq!(answers[0], answers[1], "hang vs absent");
    assert_eq!(answers[1], answers[2], "absent vs hidden");
}

/// The visible walk itself (blame from the tip) running out of time is a
/// `budget` skip, not `history_unavailable`.
#[test]
fn history_visible_walk_deadline_is_budget() {
    let b = built(Hidden::Base);
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let git = fake_git(
        dir.path(),
        "slow-blame",
        "for a in \"$@\"; do if [ \"$a\" = blame ]; then exec /bin/sleep 30; fi; done",
    );
    let core = core_with_git(&b.snap, &git);
    let v = call(
        &core,
        "bob",
        "blame",
        &json!({"repo": REPO, "path": "lit/a", "start_line": 1, "end_line": 1}),
    );
    let r = ok(&v);
    assert_eq!(r["complete"], json!(false));
    assert_eq!(r["results"]["lines"], json!([]));
    assert_eq!(r["skipped"][0]["reason"], json!("budget"));
    assert_eq!(r["truncation_reason"]["kind"], json!("budget"));
}

/// H3 under a deadline (S4): a git that hangs only on the ancestry check
/// of a real commit (a `merge-base --is-ancestor` whose candidate is not
/// the empty tree) makes a hidden id answer exactly as an absent id does
/// under real git, with the same spawn sequence, for every id-taking
/// request: the deadline maps to "not usable", never to a distinct skip.
/// The caller sees one ref, so the check is one `merge-base`. With more
/// tips, the hang uses up the call's deadline and the later tips' checks
/// are refused before they spawn: the bytes are still the same, the
/// spawn count is not (P9's timing residual, status/history.md S4).
#[test]
fn history_usable_deadline_equals_absent() {
    let b = built(Hidden::Added);
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let empty = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let hang = fake_git(
        dir.path(),
        "hang-ancestry",
        &format!(
            "next=; for a in \"$@\"; do if [ -n \"$next\" ]; then \
             if [ \"$a\" != {empty} ]; then exec /bin/sleep 60; fi; next=; fi; \
             if [ \"$a\" = --is-ancestor ]; then next=1; fi; done"
        ),
    );
    const CARL: &[&str] = &["fixtures/history@refs/heads/main"];
    let vis = || {
        Arc::new(RefSetVisibility::from_rules([("carl", CARL)], clock().now()).unwrap())
            as Arc<dyn Visibility>
    };
    let core = |git: Option<&Path>, rec: &Arc<Rec>, wall: std::time::Duration| {
        Core::with_config(
            Arc::new(StaticSource::new(b.snap.clone())),
            vis(),
            clock(),
            CoreConfig {
                toolset: Toolset::default().with_history(true).unwrap(),
                budgets: Budgets {
                    wall_batch: Some(wall),
                    wall_interactive: Some(wall),
                    ..Budgets::default()
                },
                history: HistoryConfig {
                    git: git.map(Path::to_path_buf),
                    hook: Some(rec.clone() as Arc<dyn SpawnHook>),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    };
    // Only the hang needs a deadline to pass, inside its `merge-base`, so
    // it gets a wide margin over the type check before it. The absent and
    // hidden ids under real git must not depend on wall time at all: a
    // deadline they never reach. `cut` is one that has already passed, so
    // every check is refused before it spawns.
    let secs = std::time::Duration::from_secs;
    // Each request waits for a deadline of its own, on servers of its own:
    // all at once, they wait only as long as one.
    let check = |i: usize, tool: &str| {
        let rec = Arc::new(Rec::default());
        let slow = core(Some(&hang), &rec, secs(10));
        let real = core(None, &rec, secs(120));
        let cut = core(None, &rec, std::time::Duration::ZERO);
        let (_, hidden) = id_requests(b.fx.id("hidden")).swap_remove(i);
        let (_, absent) = id_requests(RANDOM).swap_remove(i);
        rec.take();
        let t = std::time::Instant::now();
        let h = call(&slow, "carl", tool, &hidden);
        assert!(t.elapsed() < secs(30), "{tool}");
        let hs = shape(&rec.take());
        let a = call(&real, "carl", tool, &absent);
        let as_ = shape(&rec.take());
        assert_eq!(err_code(&h), "unknown_commit", "{tool}: {h}");
        assert_eq!(h, a, "{tool}: hang vs absent");
        assert_eq!(hs, as_, "{tool}: spawn sequences");
        // The fake really hangs on a real commit's check: the hidden id
        // under real git answers the same too, without the deadline.
        let r = call(&real, "carl", tool, &hidden);
        assert_eq!(r, a, "{tool}");
        // A deadline that has passed before any check (a loaded machine)
        // answers the same for both ids, bytes and spawns alike.
        rec.take();
        let ch = call(&cut, "carl", tool, &hidden);
        let chs = shape(&rec.take());
        let ca = call(&cut, "carl", tool, &absent);
        let cas = shape(&rec.take());
        assert_eq!(ch, a, "{tool}: cut hidden vs absent");
        assert_eq!(ca, a, "{tool}: cut absent vs absent");
        assert_eq!(chs, cas, "{tool}: cut spawn sequences");
    };
    std::thread::scope(|s| {
        for (i, (tool, _)) in id_requests(RANDOM).into_iter().enumerate() {
            let check = &check;
            s.spawn(move || check(i, tool));
        }
        // And the fake git is in use: a usable id under it times out too, so
        // it answers as unusable (a false negative under load, never a leak).
        let v = call(
            &core(Some(&hang), &Arc::new(Rec::default()), secs(10)),
            "carl",
            "read_commit",
            &json!({"repo": REPO, "commit": b.fx.id("c10")}),
        );
        assert_eq!(err_code(&v), "unknown_commit", "{v}");
    });
}

/// The root-commit path (S4, design history §3.1, §7.3): `read_commit` of
/// the root lists every file added against the empty tree, with patches
/// under the content rules; a merge is against its first parent and says
/// so; an ordinary commit against its parent. The empty tree cannot be
/// named through `compare_revisions`.
#[test]
fn read_commit_root_merge_and_parent() {
    let b = built(Hidden::Base);
    let core = core_on(&b.snap, Arc::new(rules()), true, None);
    let empty = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let rc = |name: &str, patch: bool| {
        let all = pages(
            &core,
            "bob",
            "read_commit",
            &json!({"repo": REPO, "commit": b.fx.id(name), "patch": patch, "k": 2}),
        );
        let mut changes = Vec::new();
        for p in &all {
            changes.extend(ok(p)["results"]["changes"].as_array().unwrap().clone());
        }
        (ok(&all[0])["results"].clone(), changes)
    };
    let (r, changes) = rc("root", true);
    assert_eq!(r["diff_against"], "empty tree");
    assert_eq!(r["base"], empty);
    assert_eq!(r["parents"], json!([]));
    assert!(!changes.is_empty());
    assert_eq!(changes.len() as u64, r["change_count"].as_u64().unwrap());
    for c in &changes {
        assert_eq!(c["status"], "A", "{c}");
        assert_eq!(c["old_blob"], Value::Null);
    }
    // The same rows as git's own root diff, in its order.
    let git: Vec<String> = git_out(
        &b.fx.git_dir,
        &[
            "diff-tree",
            "-r",
            "--root",
            "--no-renames",
            "--name-only",
            "--no-commit-id",
            b.fx.id("root"),
        ],
    )
    .lines()
    .map(str::to_owned)
    .collect();
    let ours: Vec<String> = changes
        .iter()
        .map(|c| c["path"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ours, git);
    let (m, _) = rc("merge", false);
    assert_eq!(m["diff_against"], "first parent");
    assert_eq!(m["parents"].as_array().unwrap().len(), 2);
    assert_eq!(m["base"], m["parents"][0]);
    let (c, ch) = rc("rename", true);
    assert_eq!(c["diff_against"], "parent");
    // Renames are not paired: a delete and an add.
    let st: BTreeSet<String> = ch
        .iter()
        .map(|c| c["status"].as_str().unwrap().to_owned())
        .collect();
    assert!(st.contains("A") && st.contains("D"), "{st:?}");
    // compare_revisions refuses the empty tree as base, as any non-commit.
    let v = call(
        &core,
        "bob",
        "compare_revisions",
        &json!({"repo": REPO, "base": empty, "head": "main"}),
    );
    assert_eq!(err_code(&v), "unknown_commit", "{v}");
    let v = call(
        &core,
        "bob",
        "compare_revisions",
        &json!({"repo": REPO, "base": "", "head": "main", "base_empty_tree": true}),
    );
    assert_eq!(err_code(&v), "invalid_argument", "{v}");
}

/// H4 in `read_commit`: a never-index path's patch is `null` with its
/// reason on every page, binary too; text files get their patch.
#[test]
fn read_commit_patches_follow_the_content_rules() {
    let b = built(Hidden::Base);
    let core = core_on(&b.snap, Arc::new(rules()), true, None);
    // This index withholds `data/bin.dat` (binary) and nothing under
    // `secret/` (no never-index glob): read_file agrees, and read_commit's
    // patches must follow the same verdicts.
    let read = |path: &str| {
        call(
            &core,
            "bob",
            "read_file",
            &json!({"repo": REPO, "ref": "main", "path": path}),
        )
    };
    assert!(read("secret/key.pem").get("ok").is_some());
    assert!(read("data/bin.dat").get("err").is_some());
    let mut seen = BTreeSet::new();
    for name in
        b.fx.commits
            .keys()
            .filter(|n| b.fx.commits.contains_key(*n))
    {
        if ["hidden", "hidden2", "forge_target"].contains(&name.as_str()) {
            continue;
        }
        for p in pages(
            &core,
            "bob",
            "read_commit",
            &json!({"repo": REPO, "commit": b.fx.id(name), "patch": true}),
        ) {
            for c in ok(&p)["results"]["changes"].as_array().unwrap() {
                let path = c["path"].as_str().unwrap();
                if path.starts_with("data/") {
                    assert_eq!(c["patch"], Value::Null, "{name} {c}");
                    assert!(c["reason"].is_string(), "{name} {c}");
                    seen.insert(path.to_owned());
                } else if path == "src/b.rs" || path == "secret/key.pem" {
                    assert!(c["patch"].is_string(), "{name} {c}");
                }
            }
        }
    }
    assert!(seen.iter().any(|p| p.starts_with("data/")), "{seen:?}");
}

/// H5 in `read_commit` and `list_commits`: with `show_emails = false` no
/// identity email, trailers keep the name only, and `author` matches the
/// served text, so an email (or its domain) matches nothing.
#[test]
fn read_commit_and_list_commits_redact() {
    let b = built(Hidden::Base);
    let on = core_on(&b.snap, Arc::new(rules()), true, None);
    let off = core_on(&b.snap, Arc::new(rules()), false, None);
    let signed = b.fx.id("c5");
    let a = json!({"repo": REPO, "commit": signed, "response_format": "detailed"});
    let shown = call(&on, "bob", "read_commit", &a).to_string();
    assert!(shown.contains("@example.com"), "{shown:.600}");
    let r = ok(&call(&off, "bob", "read_commit", &a))["results"].clone();
    assert_eq!(r["author"]["email"], "");
    assert_eq!(r["committer"]["email"], "");
    let msg = r["message"].as_str().unwrap();
    assert!(msg.contains("Signed-off-by:"), "{msg}");
    for at in ["@", "\u{fe6b}", "\u{ff20}", "\u{e0040}", "example.com"] {
        assert!(!msg.contains(at), "{at:?} in {msg}");
    }
    // `author` over the served text.
    let n = |core: &Core, pat: &str| {
        pages(
            core,
            "bob",
            "list_commits",
            &json!({"repo": REPO, "author": pat}),
        )
        .iter()
        .map(|p| ok(p)["results"]["commits"].as_array().unwrap().len())
        .sum::<usize>()
    };
    assert!(n(&on, "example\\.com") > 10);
    assert_eq!(n(&off, "example\\.com"), 0);
    assert_eq!(n(&off, "@"), 0);
    assert_eq!(n(&on, "Alice"), n(&off, "Alice"));
    assert!(n(&off, "alice") > 0);
}

/// Search applies the author filter to commits reachable from the requested
/// tip and preserves the oracle's order across page boundaries.
#[test]
fn search_code_commit_author_matches_the_oracle() {
    use lanternfish_oracle::history::{CommitFilter, HistoryOracle};

    let b = built(Hidden::Base);
    let core = core_on(&b.snap, Arc::new(rules()), true, None);
    let oracle = HistoryOracle::new(&b.fx.git_dir, HashAlgo::Sha1);
    let filter = CommitFilter {
        author: Some(regex::bytes::Regex::new("(?i)alice").unwrap()),
        ..Default::default()
    };
    let expected = oracle
        .commit_search(&[b.fx.main.as_str()], &filter)
        .unwrap();
    assert!(expected.len() > 1, "fixture must exercise pagination");
    let args = json!({
        "syntax": "zoekt",
        "query": "type:commit author:alice",
        "scope": {"repos": [REPO]},
        "refs": ["refs/heads/main"],
        "k": 1,
        "response_format": "detailed"
    });
    let mut commits = Vec::new();
    for page in pages(&core, "bob", "search_code", &args) {
        let body = ok(&page);
        for row in body["results"].as_array().unwrap() {
            commits.push(row["commit"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(commits, expected);
}

/// Structured and query-string selectors share one plan and one visible tip set.
#[test]
fn search_code_history_filters_and_explains_visible_refs() {
    let b = built(Hidden::Base);
    let rec = Arc::new(Rec::default());
    let core = core_on(&b.snap, Arc::new(rules()), false, Some(rec.clone()));
    let structured =
        json!({"query":"","history":"commits","author":"example[.]com","refs":["refs/**"]});
    let explanation = call(&core, "bob", "explain_query", &structured);
    assert_eq!(ok(&explanation)["results"]["class"], "batch");
    assert!(
        rec.take().is_empty(),
        "explanation must not enumerate Git objects"
    );
    let answer = call(&core, "bob", "search_code", &structured);
    assert_eq!(ok(&answer)["results"], json!([]));
    assert!(ok(&answer)["complete"].as_bool().unwrap());

    let head = call(
        &core,
        "bob",
        "search_code",
        &json!({"query":"type:commit author:alice","syntax":"zoekt","k":1}),
    );
    let cursor = ok(&head)["cursor"].as_str().unwrap();
    let changed = call(
        &core,
        "bob",
        "search_code",
        &json!({"query":"type:commit author:bob","syntax":"zoekt","cursor":cursor}),
    );
    assert!(
        changed.get("err").is_some(),
        "changing the author must end the chain"
    );

    for q in ["type:diff token", "type:commit message:alpha"] {
        let refusal = call(
            &core,
            "bob",
            "search_code",
            &json!({"query":q,"syntax":"zoekt"}),
        );
        assert_eq!(err_code(&refusal), "unsupported_query");
        assert_eq!(
            refusal["err"]["error"]["hint"],
            lanternfish_server::history::CONTENT_SEARCH_OFF
        );
    }
}

/// A time cut keeps every completed row and resumes at the same visible
/// commit, including an empty page before any metadata has been read.
#[test]
fn list_commits_resumes_after_a_deadline() {
    let b = built(Hidden::Base);
    let core = core_on(&b.snap, Arc::new(rules()), true, None);
    let args = json!({"repo":REPO,"k":100});
    let all = call(&core, "bob", "list_commits", &args);
    let expected = ok(&all)["results"]["commits"].as_array().unwrap();
    assert!(ok(&all)["complete"] == true && expected.len() > 3);
    for n in [0, 1, 4] {
        let mut request = args.clone();
        let timed = |args: &Value, n| {
            tools::call(
                &core,
                &Principal::user("bob"),
                "list_commits",
                args,
                CancelToken::deadline_after_checks(n),
            )
            .unwrap()
            .structured
        };
        let cut = timed(&request, n);
        assert_eq!(cut["truncation_reason"]["kind"], "budget", "{cut}");
        assert_eq!(cut["complete"], false);
        assert_eq!(cut["exact_topk"], false);
        let mut rows = cut["results"]["commits"].as_array().unwrap().clone();
        assert_eq!(rows.is_empty(), n <= 1);
        let skip = &cut["skipped"][0];
        assert_eq!(skip["scope"]["repo"], REPO);
        assert_eq!(skip["reason"], "budget");
        assert_eq!(
            skip.get("walked_until"),
            rows.last().map(|row| &row["committer"]["time"])
        );
        assert!(cut["results"]["cursor"].is_string());
        request["cursor"] = cut["results"]["cursor"].clone();
        let stalled = timed(&request, 0);
        assert_eq!(stalled["results"]["commits"], json!([]));
        assert_eq!(stalled["skipped"], cut["skipped"]);
        assert_eq!(stalled["results"]["before"], rows.len());
        request["cursor"] = stalled["results"]["cursor"].clone();
        let tail = call(&core, "bob", "list_commits", &request);
        assert_eq!(ok(&tail)["complete"], true);
        rows.extend_from_slice(ok(&tail)["results"]["commits"].as_array().unwrap());
        assert_eq!(&rows, expected);
    }
}

/// A zero-row frontier also counts commits skipped by an author filter.
#[test]
fn list_deadline_keeps_filtered_frontier_without_returning_a_row() {
    let b = built(Hidden::Base);
    let core = core_on(&b.snap, Arc::new(rules()), true, None);
    let mut args = json!({"repo":REPO,"author":"no such fixture author"});
    let cut = tools::call(
        &core,
        &Principal::user("bob"),
        "list_commits",
        &args,
        CancelToken::deadline_after_checks(4),
    )
    .unwrap()
    .structured;
    assert_eq!(cut["truncation_reason"]["kind"], "budget");
    assert_eq!(cut["results"]["commits"], json!([]));
    assert!(cut["skipped"][0]["walked_until"].is_i64());
    args["cursor"] = cut["results"]["cursor"].clone();
    let rest = call(&core, "bob", "list_commits", &args);
    assert_eq!(ok(&rest)["results"]["before"], 0);
    assert_eq!(ok(&rest)["complete"], true);
    assert_eq!(ok(&rest)["results"]["commits"], json!([]));
}

/// `list_commits` against O1 (`lanternfish_oracle::history`, design
/// history §3.2): the same commits in the same order, for every filter,
/// across pages (zero false negatives), and one row per commit.
#[test]
fn list_commits_equals_the_oracle() {
    use lanternfish_oracle::history::{CommitFilter, HistoryOracle};
    let b = built(Hidden::Base);
    let core = core_on(&b.snap, Arc::new(rules()), true, None);
    let o = HistoryOracle::new(&b.fx.git_dir, HashAlgo::Sha1);
    let all = o.commits(&[b.fx.main.as_str()]).unwrap();
    let times: Vec<i64> = all.iter().map(|c| c.committer_time).collect();
    let mid = times[times.len() / 2];
    let iso = |t: i64| {
        let d = t.div_euclid(86_400);
        let s = t.rem_euclid(86_400);
        // Days to a civil date (Howard Hinnant's algorithm).
        let z = d + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let dd = doy - (153 * mp + 2) / 5 + 1;
        let mm = if mp < 10 { mp + 3 } else { mp - 9 };
        let yy = yoe + era * 400 + i64::from(mm <= 2);
        format!(
            "{yy:04}-{mm:02}-{dd:02}T{:02}:{:02}:{:02}Z",
            s / 3600,
            s % 3600 / 60,
            s % 60
        )
    };
    let re = |p: &str| {
        Some(
            regex::bytes::RegexBuilder::new(p)
                .case_insensitive(true)
                .build()
                .unwrap(),
        )
    };
    let cases: Vec<(Value, CommitFilter)> = vec![
        (json!({}), CommitFilter::default()),
        (
            json!({"author": "bob"}),
            CommitFilter {
                author: re("bob"),
                ..Default::default()
            },
        ),
        (
            json!({"author": "carol@example"}),
            CommitFilter {
                author: re("carol@example"),
                ..Default::default()
            },
        ),
        (
            json!({"after": iso(mid)}),
            CommitFilter {
                after: Some(mid),
                ..Default::default()
            },
        ),
        (
            json!({"before": iso(mid)}),
            CommitFilter {
                before: Some(mid),
                ..Default::default()
            },
        ),
        (
            json!({"before": iso(mid + 600), "after": iso(mid - 600), "author": "alice"}),
            CommitFilter {
                before: Some(mid + 600),
                after: Some(mid - 600),
                author: re("alice"),
                ..Default::default()
            },
        ),
    ];
    for (args, f) in cases {
        let want = o.commit_search(&[b.fx.main.as_str()], &f).unwrap();
        for k in [1, 4, 200] {
            let mut a = args.clone();
            a["repo"] = json!(REPO);
            a["k"] = json!(k);
            let got: Vec<String> = pages(&core, "bob", "list_commits", &a)
                .iter()
                .flat_map(|p| {
                    ok(p)["results"]["commits"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|c| c["commit"].as_str().unwrap().to_owned())
                        .collect::<Vec<_>>()
                })
                .collect();
            let uniq: BTreeSet<&String> = got.iter().collect();
            assert_eq!(uniq.len(), got.len(), "{a}: a commit twice");
            assert_eq!(got, want, "{a}");
            assert!(!got.is_empty(), "{a}");
        }
    }
    // With path: O3's file history.
    for path in ["src/b.rs", "src", "docs/ünï.txt"] {
        let want = o.file_history(&b.fx.main, path.as_bytes()).unwrap();
        let got: Vec<String> = pages(
            &core,
            "bob",
            "list_commits",
            &json!({"repo": REPO, "path": path, "k": 3}),
        )
        .iter()
        .flat_map(|p| {
            ok(p)["results"]["commits"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["commit"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        })
        .collect();
        let g: BTreeSet<&String> = got.iter().collect();
        let w: BTreeSet<&String> = want.iter().collect();
        assert_eq!(g, w, "{path}");
    }
}

/// The API LOWs owned by S4: `k: null` is refused by every paged history
/// tool; `message` is refused with the one content-search text; relative
/// dates are refused.
#[test]
fn history_k_null_message_and_dates_refused() {
    let b = built(Hidden::None);
    let core = core_on(&b.snap, Arc::new(rules()), true, None);
    for (tool, mut a) in [
        ("file_history", json!({"repo": REPO, "path": "src"})),
        (
            "line_history",
            json!({"repo": REPO, "path": "src/b.rs", "start_line": 1, "end_line": 2}),
        ),
        ("list_commits", json!({"repo": REPO})),
        ("read_commit", json!({"repo": REPO, "commit": b.fx.main})),
    ] {
        a["k"] = Value::Null;
        let v = call(&core, "bob", tool, &a);
        assert_eq!(err_code(&v), "invalid_argument", "{tool}: {v}");
        assert!(v.to_string().contains(K_NULL), "{tool}: {v}");
    }
    for m in [json!("x"), Value::Null] {
        let v = call(
            &core,
            "bob",
            "list_commits",
            &json!({"repo": REPO, "message": m}),
        );
        assert_eq!(err_code(&v), "unsupported_query", "{v}");
        assert!(
            v.to_string()
                .contains("content search over history is off on this server")
        );
    }
    for d in [
        "yesterday",
        "2 weeks ago",
        "2024-13-01",
        "2024-02-30",
        "2024-01-01T25:00:00Z",
        "1700000000",
    ] {
        let v = call(
            &core,
            "bob",
            "list_commits",
            &json!({"repo": REPO, "after": d}),
        );
        assert_eq!(err_code(&v), "invalid_argument", "{d}: {v}");
    }
    for d in [
        "2024-02-29",
        "2024-01-01T10:00:00Z",
        "2024-01-01T10:00+02:00",
        "2024-01-01T10:00:00-0130",
    ] {
        let v = call(
            &core,
            "bob",
            "list_commits",
            &json!({"repo": REPO, "after": d}),
        );
        assert!(v.get("ok").is_some(), "{d}: {v}");
    }
}

/// P22: messages, names and trailers are untrusted text served as data by
/// read-only tools, as file content is (P11): every history tool is
/// annotated read-only and non-destructive, and nothing in an answer is
/// an instruction channel (the answer is the tool's JSON alone).
#[test]
fn history_tools_are_read_only_data() {
    let defs = lanternfish_server::history::definitions();
    assert_eq!(defs.len(), 5);
    for d in &defs {
        let a = &d["annotations"];
        assert_eq!(a["readOnlyHint"], json!(true), "{}", d["name"]);
        assert_eq!(a["destructiveHint"], json!(false), "{}", d["name"]);
    }
}

/// P21 and never silently partial: a message over 64 KiB is cut with
/// `message_cut`, and the answer says it is partial (`complete: false`, a
/// `cap` reason). An identity over the line budget is cut with `cut`.
#[test]
fn read_commit_cut_message_and_identity_are_marked() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let git_dir = dir.path().join("r.git");
    let git = |args: &[&str], stdin: Option<&[u8]>, env: &[(&str, &str)]| -> String {
        let mut c = hardened_git();
        c.arg("--git-dir").arg(&git_dir).args(args);
        for (k, v) in env {
            c.env(k, v);
        }
        c.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut ch = c.spawn().unwrap();
        ch.stdin
            .take()
            .unwrap()
            .write_all(stdin.unwrap_or_default())
            .unwrap();
        let out = ch.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    assert!(
        hardened_git()
            .args(["init", "--bare", "-q"])
            .arg(&git_dir)
            .status()
            .unwrap()
            .success()
    );
    let blob = git(&["hash-object", "-w", "--stdin"], Some(b"one\n"), &[]);
    let tree = git(
        &["mktree"],
        Some(format!("100644 blob {blob}\ta.txt\n100644 blob {blob}\tf.txt\n").as_bytes()),
        &[],
    );
    let long_name = "N".repeat(600);
    let mut message = String::from("subject\n\n");
    message.push_str(&"body line\n".repeat(8000));
    let date = "1700000000 +0000";
    let commit = git(
        &["commit-tree", &tree, "-F", "-"],
        Some(message.as_bytes()),
        &[
            ("GIT_AUTHOR_NAME", &long_name),
            ("GIT_AUTHOR_EMAIL", "a@x"),
            ("GIT_COMMITTER_NAME", "C"),
            ("GIT_COMMITTER_EMAIL", "c@x"),
            ("GIT_AUTHOR_DATE", date),
            ("GIT_COMMITTER_DATE", date),
        ],
    );
    let m = Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "fixtures".into(),
        repos: vec![RepoEntry {
            repo_id: "fixtures/long".into(),
            host: "fixtures.local".into(),
            clone_url: String::new(),
            mirror_path: git_dir.clone(),
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs: vec![RefEntry {
                name: "refs/heads/main".into(),
                commit: commit.clone(),
                root_tree: tree,
            }],
        }],
    };
    m.validate().unwrap();
    let idx = dir.path().join("index");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
    let vis = RefSetVisibility::from_rules([("bob", &["fixtures/*"][..])], clock().now()).unwrap();
    let core = core_on(&snap, Arc::new(vis), true, None);
    let v = call(
        &core,
        "bob",
        "read_commit",
        &json!({"repo": "fixtures/long", "commit": commit}),
    );
    let o = ok(&v);
    let r = &o["results"];
    assert_eq!(r["message_cut"], json!(true), "{v:.400}");
    assert!(r["message"].as_str().unwrap().len() <= 64 << 10);
    assert_eq!(o["complete"], json!(false), "{v:.400}");
    assert_eq!(o["truncation_reason"]["kind"], json!("cap"));
    assert!(o["truncation_reason"].get("also").is_none(), "{v:.400}");
    assert_eq!(
        o["truncation_reason"]["hint"],
        json!(lanternfish_server::history::MESSAGE_CUT_HINT)
    );
    // A page that `k` ended says that the message was cut too.
    let paged = call(
        &core,
        "bob",
        "read_commit",
        &json!({"repo": "fixtures/long", "commit": commit, "k": 1}),
    );
    let t = &ok(&paged)["truncation_reason"];
    assert_eq!(t["kind"], json!("k_limit"), "{paged:.400}");
    assert_eq!(t["also"], json!(["cap"]), "{paged:.400}");
    // Error mode refuses every page of it: a cursor continues the changes,
    // never the message.
    let next = ok(&paged)["results"]["cursor"].as_str().unwrap();
    for extra in [json!({"k": 1}), json!({"k": 1, "cursor": next}), json!({})] {
        let mut a = json!({"repo": "fixtures/long", "commit": commit, "on_incomplete": "error"});
        for (k, x) in extra.as_object().unwrap() {
            a[k] = x.clone();
        }
        let v = call(&core, "bob", "read_commit", &a);
        assert_eq!(err_code(&v), "incomplete", "{extra}: {v:.400}");
        let e = &v["err"]["error"];
        assert!(
            e["detail"]
                .as_str()
                .unwrap()
                .starts_with("incomplete: cap;"),
            "{e}"
        );
        assert!(e["hint"].as_str().unwrap().contains("message"), "{e}");
    }
    assert_eq!(r["author"]["cut"], json!(true));
    assert!(r["author"]["name"].as_str().unwrap().len() < long_name.len());
    assert!(r["committer"].get("cut").is_none());
    // list_commits and file_history rows mark the cut identity too.
    for (tool, args) in [
        ("list_commits", json!({"repo": "fixtures/long"})),
        (
            "file_history",
            json!({"repo": "fixtures/long", "path": "f.txt"}),
        ),
    ] {
        let v = call(&core, "bob", tool, &args);
        assert_eq!(
            ok(&v)["results"]["commits"][0]["author"]["cut"],
            json!(true),
            "{tool}"
        );
    }
}

/// Two repository names with identical commits force ties at every timestamp.
/// The cursor must keep the second occurrence of a commit at a page boundary.
#[test]
fn commit_search_orders_repository_ties_across_pages() {
    let fixture = built(Hidden::Base);
    let mut m = manifest(&fixture.fx, false);
    m.repos[0].refs.retain(|r| r.name == "refs/heads/main");
    let mut second = m.repos[0].clone();
    second.repo_id = "fixtures/history-copy".into();
    m.repos.push(second);
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    SpikeEngine::legacy_d2().index(&m, dir.path()).unwrap();
    let snapshot: Arc<dyn IndexSnapshot> =
        Arc::new(SpikeSnapshot::open(&m, dir.path(), 1).unwrap());
    let rec = Arc::new(Rec::default());
    let core = core_on(&snapshot, Arc::new(rules()), true, Some(rec.clone()));

    let log = git_out(
        &fixture.fx.git_dir,
        &["log", "--format=%ct %H", &fixture.fx.main],
    );
    let mut ordered = Vec::new();
    for line in log.lines() {
        let (time, id) = line.split_once(' ').unwrap();
        let time = std::cmp::Reverse(time.parse::<i64>().unwrap());
        for repo in &m.repos {
            ordered.push((time, repo.repo_id.as_str(), id));
        }
    }
    ordered.sort_unstable();
    for principal in ["alice", "bob"] {
        let visible: Vec<_> = ordered
            .iter()
            .filter(|(_, repo, _)| principal == "alice" || *repo == REPO)
            .collect();
        let expected: Vec<_> = visible
            .iter()
            .map(|(_, repo, id)| ((*repo).to_owned(), (*id).to_owned()))
            .collect();
        let mut actual = Vec::new();
        let mut complete = false;
        for page in pages(
            &core,
            principal,
            "search_code",
            &json!({"query":"type:commit","syntax":"zoekt","k":7}),
        ) {
            let body = ok(&page);
            for row in body["results"].as_array().unwrap() {
                actual.push((
                    row["repo"].as_str().unwrap().to_owned(),
                    row["commit"].as_str().unwrap().to_owned(),
                ));
            }
            // Each visible, unfinished repository has its own position in
            // Git's order. A repository with no commit walked yet has no time.
            let (seen, remaining) = visible.split_at(actual.len());
            let unfinished: BTreeSet<_> = remaining.iter().map(|(_, repo, _)| *repo).collect();
            let skips = body["skipped"].as_array().unwrap();
            assert_eq!(skips.len(), unfinished.len(), "{body}");
            for skip in skips {
                let repo = skip["scope"]["repo"].as_str().unwrap();
                assert!(unfinished.contains(repo), "{skip}");
                assert_eq!(skip["reason"], "budget");
                let wanted = seen
                    .iter()
                    .rev()
                    .find(|(_, name, _)| *name == repo)
                    .map(|(t, _, _)| t.0);
                assert_eq!(
                    skip.get("walked_until"),
                    wanted.map(Value::from).as_ref(),
                    "{skip}"
                );
            }
            if !unfinished.is_empty() {
                assert_eq!(body["truncation_reason"]["kind"], "k_limit");
                assert_eq!(body["exact_topk"], true);
            }
            complete = body["complete"].as_bool().unwrap();
        }
        assert!(complete);
        assert_eq!(actual, expected, "{principal}");
    }
    // Expire between repositories. Nothing can be emitted until both runs
    // are sorted. The next call should enumerate only the unfinished repo.
    rec.take();
    let mut args = json!({"query":"type:commit","syntax":"zoekt","k":7});
    let cut = tools::call(
        &core,
        &Principal::user("alice"),
        "search_code",
        &args,
        CancelToken::deadline_after_checks(1),
    )
    .unwrap()
    .structured;
    assert_eq!(cut["complete"], false);
    assert_eq!(cut["truncation_reason"]["kind"], "budget");
    assert_eq!(cut["results"], json!([]));
    assert!(cut["cursor"].is_string());
    let skips = cut["skipped"].as_array().unwrap();
    assert_eq!(skips.len(), 2);
    assert!(
        skips
            .iter()
            .all(|entry| entry["reason"] == "budget" && entry.get("walked_until").is_none())
    );
    assert_eq!(cut["exact_topk"], false);
    let walks = |r: &Rec| {
        r.take()
            .iter()
            .filter(|(a, _)| a.iter().any(|s| s == "rev-list"))
            .count()
    };
    assert_eq!(walks(&rec), 1);
    args["cursor"] = cut["cursor"].clone();
    let first = call(&core, "alice", "search_code", &args);
    let first = ok(&first);
    assert_eq!(first["results"].as_array().unwrap().len(), 7);
    args["cursor"] = first["cursor"].clone();
    let partial = tools::call(
        &core,
        &Principal::user("alice"),
        "search_code",
        &args,
        CancelToken::deadline_after_checks(2),
    )
    .unwrap()
    .structured;
    let full = call(&core, "alice", "search_code", &args);
    let original = ok(&full)["results"].as_array().unwrap();
    let prefix = partial["results"].as_array().unwrap();
    assert!(
        !prefix.is_empty() && prefix.len() < original.len(),
        "{partial}"
    );
    assert_eq!(prefix.as_slice(), &original[..prefix.len()]);
    assert_eq!(partial["truncation_reason"]["kind"], "budget");
    let mut next = args.clone();
    next["cursor"] = partial["cursor"].clone();
    let resumed = call(&core, "alice", "search_code", &next);
    assert_eq!(ok(&resumed)["results"][0], original[prefix.len()]);
    // A deadline before this page's first batch must keep each repository's
    // earlier position. The resumed page cannot advance into unread rows.
    let halted = tools::call(
        &core,
        &Principal::user("alice"),
        "search_code",
        &args,
        CancelToken::deadline_after_checks(0),
    )
    .unwrap()
    .structured;
    assert_eq!(halted["results"], json!([]));
    assert_eq!(halted["truncation_reason"]["kind"], "budget");
    assert_eq!(halted["exact_topk"], false);
    assert_eq!(halted["skipped"], first["skipped"]);
    assert_eq!(halted["history"], first["history"]);
    args["cursor"] = halted["cursor"].clone();
    let mut actual: Vec<_> = first["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["repo"].as_str().unwrap().to_owned(),
                row["commit"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    for page in pages(&core, "alice", "search_code", &args) {
        for row in ok(&page)["results"].as_array().unwrap() {
            actual.push((
                row["repo"].as_str().unwrap().to_owned(),
                row["commit"].as_str().unwrap().to_owned(),
            ));
        }
    }
    let expected: Vec<_> = ordered
        .iter()
        .map(|(_, repo, id)| ((*repo).to_owned(), (*id).to_owned()))
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(walks(&rec), 1);
    // A single run fits this pool exactly. When the second one exceeds its
    // capacity the whole new search is refused and its first run is released.
    let limited = Core::with_config(
        Arc::new(StaticSource::new(snapshot.clone())),
        Arc::new(rules()),
        clock(),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            history: HistoryConfig {
                spill_max_bytes: (ordered.len() / 2 * 32) as u64,
                spill_max_chains: 1,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let query = json!({"query":"type:commit","syntax":"zoekt","k":7});
    let refused = call(&limited, "alice", "search_code", &query);
    let env = ok(&refused);
    assert_eq!(env["results"], json!([]));
    assert_eq!(env["skipped"][0]["reason"], "budget");
    assert!(env["skipped"][0].get("scope").is_none());
    assert!(env["cursor"].is_null());
    let single = call(&limited, "bob", "search_code", &query);
    assert!(ok(&single)["cursor"].is_string());
    assert_eq!(ok(&single)["results"].as_array().unwrap().len(), 7);
}

#[test]
fn commit_search_can_page_all_rows_under_a_small_response_budget() {
    let fixture = built(Hidden::Base);
    let query = json!({"query":"type:commit","syntax":"zoekt","k":200});
    let full = core_on(&fixture.snap, Arc::new(rules()), false, None);
    let oracle = pages(&full, "bob", "search_code", &query);
    let limited = Core::with_config(
        Arc::new(StaticSource::new(fixture.snap.clone())),
        Arc::new(rules()),
        clock(),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            history: HistoryConfig {
                show_emails: false,
                ..Default::default()
            },
            budgets: Budgets {
                response_bytes: 2048,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let bounded = pages(&limited, "bob", "search_code", &query);
    let rows = |pages: &[Value]| {
        pages
            .iter()
            .flat_map(|p| ok(p)["results"].as_array().unwrap().iter().cloned())
            .collect::<Vec<_>>()
    };
    assert!(rows(&oracle).len() > 4);
    assert_eq!(rows(&bounded), rows(&oracle));
    assert!(bounded.len() > 1);
    assert!(
        bounded
            .iter()
            .all(|page| ok(page).to_string().len() <= 2048)
    );
}

#[test]
fn terminal_byte_refusal_releases_a_resumed_search_slot() {
    let fixture = built(Hidden::Base);
    let query = json!({"query":"type:commit","syntax":"zoekt","k":1});
    let start = |core: &Core| {
        tools::call(
            core,
            &Principal::user("bob"),
            "search_code",
            &query,
            CancelToken::deadline_after_checks(0),
        )
        .unwrap()
        .structured
    };
    let oracle = core_on(&fixture.snap, Arc::new(rules()), false, None);
    let limit = start(&oracle).to_string().len() + 160;
    let core = Core::with_config(
        Arc::new(StaticSource::new(fixture.snap.clone())),
        Arc::new(rules()),
        clock(),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            history: HistoryConfig {
                show_emails: false,
                spill_max_chains: 1,
                ..Default::default()
            },
            budgets: Budgets {
                response_bytes: limit,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let first = start(&core);
    assert!(first["cursor"].is_string(), "{first}");
    let mut resume = query.clone();
    resume["cursor"] = first["cursor"].clone();
    let rejected = call(&core, "bob", "search_code", &resume);
    let body = ok(&rejected);
    assert!(body["cursor"].is_null(), "{body}");
    assert!(body.to_string().contains("response byte budget"), "{body}");
    let narrow = json!({"query":"type:commit author:no-such-author","syntax":"zoekt","k":1});
    let replacement = call(&core, "bob", "search_code", &narrow);
    assert_eq!(ok(&replacement)["complete"], true, "{replacement}");
}

#[test]
fn commit_search_refuses_a_scope_whose_coverage_cannot_fit() {
    let fixture = built(Hidden::Base);
    let mut m = manifest(&fixture.fx, false);
    let mut repo = m.repos[0].clone();
    repo.refs.retain(|r| r.name == "refs/heads/main");
    m.repos = (0..24)
        .map(|n| {
            let mut entry = repo.clone();
            entry.repo_id = format!("fixtures/history-copy-{n}");
            entry
        })
        .collect();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    SpikeEngine::legacy_d2().index(&m, dir.path()).unwrap();
    let snapshot = Arc::new(SpikeSnapshot::open(&m, dir.path(), 1).unwrap());
    let core = Core::with_config(
        Arc::new(StaticSource::new(snapshot)),
        Arc::new(rules()),
        clock(),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            budgets: Budgets {
                response_bytes: 1024,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let result = call(
        &core,
        "alice",
        "search_code",
        &json!({"query":"type:commit","syntax":"zoekt","k":1}),
    );
    let page = ok(&result);
    assert!(serde_json::to_vec(page).unwrap().len() <= 1024);
    assert_eq!(page["truncation_reason"]["kind"], "budget");
    assert!(page["cursor"].is_null());
    assert_eq!(page["history"], json!([]));
    assert_eq!(page["results"], json!([]));
}

#[test]
fn cancelled_commit_search_page_can_be_retried_on_its_original_cursor() {
    let b = built(Hidden::Base);
    let core = core_on(&b.snap, Arc::new(rules()), false, None);
    let mut query = json!({"query":"type:commit", "syntax":"zoekt", "k":1});
    let first = call(&core, "alice", "search_code", &query);
    query["cursor"] = ok(&first)["cursor"].clone();
    assert!(query["cursor"].is_string());
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let e = tools::call(
        &core,
        &Principal::user("alice"),
        "search_code",
        &query,
        cancelled,
    );
    assert!(matches!(e, Err(e) if e.code == lanternfish_server::error::ErrorCode::Cancelled));
    let page = call(&core, "alice", "search_code", &query);
    assert_eq!(ok(&page)["results"].as_array().unwrap().len(), 1);
}

/// History chains on the same lease have independent idle clocks. All page
/// tokens of one chain retain its first-page deadline, including a replay.
#[test]
fn history_cursor_chain_obeys_idle_and_absolute_age() {
    use std::time::Duration;
    let b = built(Hidden::Base);
    let clock = clock();
    let sec = Duration::from_secs;
    let core = Core::with_config(
        Arc::new(StaticSource::new(b.snap.clone())),
        Arc::new(rules()),
        clock.clone(),
        CoreConfig {
            leases: lanternfish_server::lease::LeaseConfig {
                ttl: sec(3),
                ..Default::default()
            },
            toolset: Toolset::default().with_history(true).unwrap(),
            history: HistoryConfig {
                cursor_max_age_idle: sec(5),
                cursor_max_age_abs: sec(10),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let args = json!({"query":"type:commit","syntax":"zoekt","k":1});
    let list_args = json!({"repo":REPO,"k":1});
    let search = |cur: &Value| {
        let mut a = args.clone();
        a["cursor"] = cur.clone();
        call(&core, "bob", "search_code", &a)
    };
    let first = call(&core, "bob", "search_code", &args);
    let list = call(&core, "bob", "list_commits", &list_args);
    let first = ok(&first);
    let list = ok(&list);
    assert_eq!(first["snapshot"], list["snapshot"]);
    assert!(first["cursor"].is_string() && list["results"]["cursor"].is_string());
    clock.advance(sec(4));
    assert!(
        core.begin(&Principal::user("bob"), first["snapshot"].as_str())
            .is_err()
    );
    let second = search(&first["cursor"]);
    let next = &ok(&second)["cursor"];
    assert!(next.is_string());
    clock.advance(sec(1));
    let mut list_args = list_args;
    list_args["cursor"] = list["results"]["cursor"].clone();
    assert_eq!(
        err_code(&call(&core, "bob", "list_commits", &list_args)),
        "snapshot_expired"
    );
    clock.advance(sec(3));
    let third = search(next);
    assert!(ok(&third)["cursor"].is_string());
    assert_eq!(
        ok(&search(&first["cursor"]))["results"],
        ok(&second)["results"]
    );
    clock.advance(sec(2));
    for cur in [&first["cursor"], next, &ok(&third)["cursor"]] {
        assert_eq!(err_code(&search(cur)), "snapshot_expired");
    }
    assert!(ok(&call(&core, "bob", "search_code", &args))["cursor"].is_string());
}

#[test]
fn file_history_pages_share_one_walk_and_release_the_chain_at_completion() {
    let b = built(Hidden::Base);
    let rec = Arc::new(Rec::default());
    let core = core_on(&b.snap, Arc::new(rules()), true, Some(rec.clone()));
    let args = json!({"repo":REPO,"path":"src","k":1});
    let first = call(&core, "bob", "file_history", &args);
    let token = ok(&first)["results"]["cursor"].as_str().unwrap();
    let count = |cmd: &str| {
        rec.take()
            .iter()
            .filter(|(args, _)| args.iter().any(|a| a == cmd))
            .count()
    };
    assert_eq!(count("rev-list"), 1);
    let second = call(&core, "bob", "file_history", &args);
    assert!(ok(&second)["results"]["cursor"].is_string());
    let refused = call(&core, "bob", "file_history", &args);
    assert!(
        ok(&refused)["skipped"][0]["suggested"]["hint"]
            .as_str()
            .unwrap()
            .contains("two history searches")
    );
    rec.take();
    let end = call(
        &core,
        "bob",
        "file_history",
        &json!({"repo":REPO,"path":"src","cursor":token,"k":100}),
    );
    assert_eq!(ok(&end)["complete"], true);
    assert_eq!(ok(&end)["results"]["before"], 1);
    let spawns = rec.take();
    assert!(
        spawns
            .iter()
            .any(|(a, _)| a.iter().any(|s| s == "cat-file"))
    );
    assert!(
        !spawns
            .iter()
            .any(|(a, _)| a.iter().any(|s| s == "rev-list" || s == "diff-tree"))
    );
    assert!(ok(&call(&core, "bob", "file_history", &args))["results"]["cursor"].is_string());
}

#[test]
fn file_history_spill_caps_refuse_whole_and_release_on_revocation_or_age() {
    use std::time::Duration;
    let b = built(Hidden::Base);
    let time = clock();
    let sw = switch(BOB, &[]);
    let dir = tempfile::tempdir().unwrap();
    let spool = dir.path().join("spill");
    let with_caps = |bytes, chains| {
        Core::with_config(
            Arc::new(StaticSource::new(b.snap.clone())),
            sw.clone(),
            time.clone(),
            CoreConfig {
                toolset: Toolset::default().with_history(true).unwrap(),
                history: HistoryConfig {
                    spill_max_bytes: bytes,
                    spill_max_chains: chains,
                    spill_dir: Some(spool.clone()),
                    cursor_max_age_idle: Duration::from_secs(2),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    };
    let args = json!({"repo":REPO,"path":"src","k":1});
    let first = |core: &Core| call(core, "bob", "file_history", &args);
    let budget = |v: Value| {
        let env = ok(&v);
        assert_eq!(env["complete"], false);
        assert_eq!(env["skipped"][0]["reason"], "budget");
        assert!(env["skipped"][0].get("scope").is_none());
        assert!(env["results"]["cursor"].is_null());
        assert_eq!(env["results"]["commits"], json!([]));
    };
    budget(first(&with_caps(1, 8)));
    assert!(!spool.exists());
    let core = with_caps(1024 * 1024, 1);
    let mut lines =
        json!({"repo":REPO,"ref":"v1","path":"src/a.rs","start_line":1,"end_line":100,"k":1});
    let line_page = |core: &Core, args: &Value| call(core, "bob", "line_history", args);
    budget(line_page(&with_caps(1, 8), &lines));
    assert!(!spool.exists());
    let line = line_page(&core, &lines);
    lines["cursor"] = ok(&line)["results"]["cursor"].clone();
    assert!(lines["cursor"].is_string());
    budget(first(&core));
    lines["k"] = json!(200);
    assert_eq!(ok(&line_page(&core, &lines))["complete"], true);
    let page = first(&core);
    let mut a = args.clone();
    a["cursor"] = ok(&page)["results"]["cursor"].clone();
    assert!(a["cursor"].is_string());
    assert_eq!(std::fs::read_dir(&spool).unwrap().count(), 0);
    budget(first(&core));
    sw.after.store(true, Ordering::SeqCst);
    assert_eq!(
        err_code(&call(&core, "bob", "file_history", &a)),
        "snapshot_expired"
    );
    sw.after.store(false, Ordering::SeqCst);
    assert_eq!(
        err_code(&call(&core, "bob", "file_history", &a)),
        "snapshot_expired"
    );
    assert!(ok(&first(&core))["results"]["cursor"].is_string());
    budget(first(&core));
    time.advance(Duration::from_secs(2));
    assert!(ok(&first(&core))["results"]["cursor"].is_string());
}

#[test]
fn line_history_resumes_ranges_without_repeating_git_log_l() {
    let b = built(Hidden::Base);
    let rec = Arc::new(Rec::default());
    let core = core_on(&b.snap, Arc::new(rules()), true, Some(rec.clone()));
    let mut args =
        json!({"repo":REPO,"ref":"v1","path":"src/a.rs","start_line":1,"end_line":100,"k":200});
    let full = call(&core, "bob", "line_history", &args);
    let want = ok(&full)["results"]["commits"].as_array().unwrap();
    assert!(want.len() > 1);
    rec.take();
    args["k"] = json!(1);
    let mut page = call(&core, "bob", "line_history", &args);
    let mut got = ok(&page)["results"]["commits"].as_array().unwrap().clone();
    let first_page_calls = rec.take();
    let ids: std::collections::BTreeSet<&str> =
        want.iter().map(|r| r["commit"].as_str().unwrap()).collect();
    let mut fetched = Vec::new();
    for (argv, input) in first_page_calls {
        if argv.iter().any(|a| a == "cat-file") && argv.iter().any(|a| a == "--batch") {
            fetched.extend(
                std::str::from_utf8(&input)
                    .unwrap()
                    .lines()
                    .filter(|id| ids.contains(id))
                    .map(str::to_owned),
            );
        }
    }
    assert_eq!(fetched, [want[0]["commit"].as_str().unwrap()]);
    while let Some(cursor) = ok(&page)["results"]["cursor"].as_str() {
        args["cursor"] = json!(cursor);
        page = call(&core, "bob", "line_history", &args);
        got.extend(
            ok(&page)["results"]["commits"]
                .as_array()
                .unwrap()
                .iter()
                .cloned(),
        );
        assert!(got.len() <= want.len());
    }
    assert_eq!(&got, want);
    let trace = rec.take();
    assert!(
        trace
            .iter()
            .any(|(argv, _)| argv.iter().any(|a| a == "cat-file"))
    );
    assert!(
        !trace
            .iter()
            .any(|(argv, _)| argv.iter().any(|a| a.as_encoded_bytes().starts_with(b"-L"))),
        "resuming a line-history range repeated git log -L"
    );
}

#[test]
fn list_commits_and_file_history_share_spill_quota_and_do_not_repeat_the_walk() {
    let b = built(Hidden::Base);
    let rec = Arc::new(Rec::default());
    let core = core_on(&b.snap, Arc::new(rules()), true, Some(rec.clone()));
    let mut args = json!({"repo":REPO,"path":"src","author":"Alice","k":200});
    let reference = call(&core, "bob", "list_commits", &args);
    let expected = ok(&reference)["results"]["commits"].as_array().unwrap();
    assert!(expected.len() > 2);
    args["k"] = json!(1);
    let list = call(&core, "bob", "list_commits", &args);
    let token = ok(&list)["results"]["cursor"].as_str().unwrap();
    let file = json!({"repo":REPO,"path":"src","k":1});
    let open_file = call(&core, "bob", "file_history", &file);
    assert!(ok(&open_file)["results"]["cursor"].is_string());
    let refused = call(&core, "bob", "list_commits", &args);
    assert_eq!(ok(&refused)["skipped"][0]["reason"], "budget");
    assert_eq!(ok(&refused)["results"]["commits"], json!([]));
    assert!(ok(&refused)["results"]["cursor"].is_null());
    rec.take();
    args["cursor"] = json!(token);
    args["k"] = json!(200);
    let rest = call(&core, "bob", "list_commits", &args);
    let env = ok(&rest);
    assert_eq!(env["complete"], true);
    assert_eq!(env["results"]["before"], 1);
    assert_eq!(
        env["results"]["commits"].as_array().unwrap(),
        &expected[1..]
    );
    let spawns = rec.take();
    assert!(
        spawns
            .iter()
            .any(|(a, _)| a.iter().any(|s| s == "cat-file"))
    );
    assert!(
        !spawns
            .iter()
            .any(|(a, _)| a.iter().any(|s| s == "rev-list" || s == "diff-tree"))
    );
    assert!(ok(&call(&core, "bob", "file_history", &file))["results"]["cursor"].is_string());
}

#[test]
fn commit_search_distinguishes_git_output_ceiling_from_a_resumable_deadline() {
    let b = built(Hidden::Base);
    let tiny = Core::with_config(
        Arc::new(StaticSource::new(b.snap.clone())),
        Arc::new(rules()),
        clock(),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            history: HistoryConfig {
                max_output_bytes: 8,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let query = json!({"query":"type:commit","syntax":"zoekt","k":1});
    let page = call(&tiny, "bob", "search_code", &query);
    let env = ok(&page);
    assert_eq!(env["complete"], false);
    assert_eq!(env["exact_topk"], false);
    assert_eq!(env["results"], json!([]));
    assert_eq!(env["truncation_reason"]["kind"], "budget");
    assert!(env["cursor"].is_null());
}

#[test]
fn history_startup_removes_stranded_spill_names_from_the_private_directory() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let b = built(Hidden::Base);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("spill");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let old = dir.join("lf-history-v5Abc9");
    let legacy = dir.join(".tmpabc123");
    let outside = root.path().join("outside");
    let link = dir.join("lf-history-abc123");
    for path in [&old, &legacy, &outside] {
        std::fs::write(path, b"fixture").unwrap();
    }
    symlink(&outside, &link).unwrap();
    let _core = Core::with_config(
        Arc::new(StaticSource::new(b.snap.clone())),
        Arc::new(rules()),
        clock(),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            history: HistoryConfig {
                spill_dir: Some(dir),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    assert!(!old.exists() && !legacy.exists());
    assert!(link.is_symlink());
    assert_eq!(std::fs::read(outside).unwrap(), b"fixture");
}

// ------------------------------------------- review fixes (2026-12-09)

/// Two repositories with the same history in separate mirrors (the second
/// a copy, `fixtures/history-copy`, whose directory is `copy-mirror`), and
/// a fake git that can break or slow the copy alone: while the marker file
/// `<dir>/<marker>` exists, `enum-broken` fails the copy's enumeration
/// (`rev-list --timestamp`), `meta-broken` its metadata reads (`cat-file
/// --batch`), `enum-slow` makes the copy's enumeration hang and
/// `enum-slow-all` makes every enumeration create `<dir>/enum-started`
/// and wait until the mark is gone before it runs.
struct TwoRepos {
    dir: tempfile::TempDir,
    snap: Arc<dyn IndexSnapshot>,
    git: std::path::PathBuf,
    /// `(time descending, id)` order of the first repository's commits.
    order: Vec<String>,
}

const COPY: &str = "fixtures/history-copy";

fn two_repos() -> TwoRepos {
    let b = built(Hidden::Base);
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    // Read only, as the original: what breaks the copy is the fake git.
    let copy = cached::dir("copy", b"", |d| {
        let status = std::process::Command::new("cp")
            .arg("-Rp")
            .arg(&b.fx.git_dir)
            .arg(d.join("copy-mirror"))
            .status()
            .unwrap();
        assert!(status.success());
    });
    let copy = copy.join("copy-mirror");
    let mut m = manifest(&b.fx, false);
    m.repos[0].refs.retain(|r| r.name == "refs/heads/main");
    let mut second = m.repos[0].clone();
    second.repo_id = COPY.into();
    second.mirror_path = copy;
    m.repos.push(second);
    m.validate().unwrap();
    let snap = cached::open(&m);
    let d = dir.path().display();
    let body = format!(
        "copy=; batch=; walk=; for a in \"$@\"; do case \"$a\" in \
         *copy-mirror*) copy=1;; --batch) batch=1;; --timestamp) walk=1;; esac; done\n\
         if [ -n \"$walk\" ] && [ -e '{d}/enum-slow-all' ]; then : > '{d}/enum-started'; while [ -e '{d}/enum-slow-all' ]; do /bin/sleep 0.05; done; fi\n\
         if [ -n \"$copy\" ]; then\n\
         if [ -n \"$walk\" ] && [ -e '{d}/enum-slow' ]; then exec /bin/sleep 120; fi\n\
         if [ -n \"$walk\" ] && [ -e '{d}/enum-broken' ]; then /bin/cat >/dev/null; exit 1; fi\n\
         if [ -n \"$batch\" ] && [ -e '{d}/meta-broken' ]; then /bin/cat >/dev/null; exit 1; fi\n\
         fi"
    );
    let git = fake_git(dir.path(), "git-two", &body);
    let log = git_out(&b.fx.git_dir, &["log", "--format=%ct %H", &b.fx.main]);
    let mut keyed: Vec<(std::cmp::Reverse<i64>, String)> = log
        .lines()
        .map(|l| {
            let (t, id) = l.split_once(' ').unwrap();
            (std::cmp::Reverse(t.parse().unwrap()), id.to_owned())
        })
        .collect();
    keyed.sort();
    TwoRepos {
        dir,
        snap,
        git,
        order: keyed.into_iter().map(|(_, id)| id).collect(),
    }
}

impl TwoRepos {
    fn core(&self, wall: std::time::Duration) -> Core {
        self.core_of(wall, Budgets::default().response_bytes)
    }

    fn core_of(&self, wall: std::time::Duration, response_bytes: usize) -> Core {
        Core::with_config(
            Arc::new(StaticSource::new(self.snap.clone())),
            Arc::new(rules()),
            clock(),
            CoreConfig {
                toolset: Toolset::default().with_history(true).unwrap(),
                budgets: Budgets {
                    wall_batch: Some(wall),
                    wall_interactive: Some(wall),
                    response_bytes,
                    ..Budgets::default()
                },
                history: HistoryConfig {
                    git: Some(self.git.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    }

    fn mark(&self, name: &str, on: bool) {
        let p = self.dir.path().join(name);
        if on {
            std::fs::write(p, b"").unwrap();
        } else {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn search_page(core: &Core, args: &Value, cancel: CancelToken) -> Value {
    match tools::call(core, &Principal::user("alice"), "search_code", args, cancel) {
        Ok(o) => json!({"ok": o.structured}),
        Err(e) => json!({"err": e.to_json()}),
    }
}

fn rows_of(page: &Value) -> Vec<(String, String)> {
    ok(page)["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["repo"].as_str().unwrap().to_owned(),
                r["commit"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// Follow `page`'s cursor with `k` until the chain ends; every page.
fn rest_of_chain(core: &Core, query: &Value, page: &Value, k: u64) -> Vec<Value> {
    let mut out = Vec::new();
    let mut cur = ok(page)["cursor"].clone();
    while cur.is_string() {
        assert!(out.len() < 200, "no progress");
        let mut a = query.clone();
        a["cursor"] = cur;
        a["k"] = json!(k);
        let p = search_page(core, &a, CancelToken::new());
        cur = ok(&p)["cursor"].clone();
        out.push(p);
    }
    out
}

/// The only repository a page reports unreadable, if any.
fn unavailable(page: &Value) -> Vec<String> {
    ok(page)["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "history_unavailable")
        .map(|s| s["scope"]["repo"].as_str().unwrap().to_owned())
        .collect()
}

/// Review S1 (enumeration): a resumed page that reaches a repository whose
/// history cannot be read, and that no earlier page reported, skips it as
/// page one would; the chain goes on to the end with the other repository's
/// every commit. Before the fix the chain ended (`snapshot_expired`), and a
/// restart met the same repository again.
#[test]
fn resumed_commit_search_skips_a_repo_unreadable_at_first_enumeration() {
    let t = two_repos();
    let core = t.core(std::time::Duration::from_secs(30));
    let query = json!({"query":"type:commit","syntax":"zoekt","k":7});
    // Page one enumerates the first repository only, then stops.
    let first = search_page(&core, &query, CancelToken::deadline_after_checks(1));
    assert_eq!(rows_of(&first), []);
    assert!(ok(&first)["cursor"].is_string(), "{first}");
    t.mark("enum-broken", true);
    let rest = rest_of_chain(&core, &query, &first, 7);
    assert!(!rest.is_empty());
    let mut rows = Vec::new();
    for p in &rest {
        assert!(p.get("ok").is_some(), "the chain ended: {p}");
        assert_eq!(unavailable(p), [COPY], "{p}");
        rows.extend(rows_of(p));
    }
    let last = ok(rest.last().unwrap());
    assert_eq!(last["complete"], false);
    let want: Vec<_> = t
        .order
        .iter()
        .map(|id| (REPO.to_owned(), id.clone()))
        .collect();
    assert_eq!(rows, want);
}

/// Review S1 (metadata): a repository enumerated on page one but not yet
/// walked, whose metadata cannot be read on a resumed page, is skipped and
/// stopped for the rest of the chain; it is not met again.
#[test]
fn resumed_commit_search_skips_a_repo_unreadable_at_first_metadata_read() {
    let t = two_repos();
    let core = t.core(std::time::Duration::from_secs(30));
    let query = json!({"query":"type:commit","syntax":"zoekt","k":1});
    // The newest commit ties between the two; the first repository wins
    // the tie, so the copy has nothing walked after page one.
    let first = search_page(&core, &query, CancelToken::new());
    assert_eq!(rows_of(&first), [(REPO.to_owned(), t.order[0].clone())]);
    let coverage = &ok(&first)["history"];
    assert_eq!(coverage[1]["repo"], COPY);
    assert_eq!(coverage[1]["commits_walked"], 0, "{coverage}");
    t.mark("meta-broken", true);
    let mut a = query.clone();
    a["cursor"] = ok(&first)["cursor"].clone();
    a["k"] = json!(5);
    let second = search_page(&core, &a, CancelToken::new());
    assert!(second.get("ok").is_some(), "the chain ended: {second}");
    assert_eq!(unavailable(&second), [COPY]);
    let mut rows = rows_of(&first);
    rows.extend(rows_of(&second));
    // Later pages read the verdict from the chain: the copy is reported
    // once per page and never read again.
    for p in rest_of_chain(&core, &query, &second, 200) {
        assert!(p.get("ok").is_some(), "the chain ended: {p}");
        assert_eq!(unavailable(&p), [COPY], "{p}");
        assert_eq!(ok(&p)["complete"], false);
        rows.extend(rows_of(&p));
    }
    let want: Vec<_> = t
        .order
        .iter()
        .map(|id| (REPO.to_owned(), id.clone()))
        .collect();
    assert_eq!(rows, want);
}

/// Review S1 (persistent failure): a repository whose metadata fails on
/// page one fails on every later page too. Page one skips it; the chain
/// must not die on page two.
#[test]
fn commit_search_repo_unreadable_on_every_page_does_not_end_the_chain() {
    let t = two_repos();
    t.mark("meta-broken", true);
    let core = t.core(std::time::Duration::from_secs(30));
    let query = json!({"query":"type:commit","syntax":"zoekt","k":1});
    let first = search_page(&core, &query, CancelToken::new());
    assert_eq!(unavailable(&first), [COPY], "{first}");
    let mut rows = rows_of(&first);
    for p in rest_of_chain(&core, &query, &first, 9) {
        assert!(p.get("ok").is_some(), "the chain ended: {p}");
        assert_eq!(unavailable(&p), [COPY], "{p}");
        rows.extend(rows_of(&p));
    }
    let want: Vec<_> = t
        .order
        .iter()
        .map(|id| (REPO.to_owned(), id.clone()))
        .collect();
    assert_eq!(rows, want);
}

/// The rule S1 keeps (design history §3.4): a repository that earlier
/// pages already reported rows from, whose history then cannot be read,
/// ends the chain with `snapshot_expired`, never a short page.
#[test]
fn commit_search_repo_broken_after_serving_rows_ends_the_chain() {
    let t = two_repos();
    let core = t.core(std::time::Duration::from_secs(30));
    let query = json!({"query":"type:commit","syntax":"zoekt","k":4});
    let first = search_page(&core, &query, CancelToken::new());
    assert!(rows_of(&first).iter().any(|(repo, _)| repo == COPY));
    t.mark("meta-broken", true);
    let mut a = query.clone();
    a["cursor"] = ok(&first)["cursor"].clone();
    let second = search_page(&core, &a, CancelToken::new());
    assert_eq!(err_code(&second), "snapshot_expired", "{second}");
}

/// Review S-L1: a repository whose enumeration alone outlasts a whole
/// page's deadline is reported (`budget`, with the narrowing hint) after
/// one such page instead of being retried, and timing out, on every page.
#[test]
fn commit_search_repo_slower_than_a_page_is_reported_not_retried() {
    let t = two_repos();
    t.mark("enum-slow", true);
    let core = t.core(std::time::Duration::from_secs(8));
    let query = json!({"query":"type:commit","syntax":"zoekt","k":200});
    let mut page = search_page(&core, &query, CancelToken::new());
    let mut seen = vec![page.clone()];
    while ok(&page)["cursor"].is_string() {
        assert!(
            seen.len() < 6,
            "the slow repository is retried on every page"
        );
        let mut a = query.clone();
        a["cursor"] = ok(&page)["cursor"].clone();
        page = search_page(&core, &a, CancelToken::new());
        seen.push(page.clone());
    }
    let last = ok(&page);
    assert_eq!(last["complete"], false);
    let copy_skip: Vec<_> = last["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["scope"]["repo"] == COPY)
        .collect();
    assert_eq!(copy_skip.len(), 1, "{last}");
    assert_eq!(copy_skip[0]["reason"], "budget");
    assert!(
        copy_skip[0]["suggested"]["hint"]
            .as_str()
            .unwrap()
            .contains("before:/after:")
    );
    let rows: Vec<_> = seen.iter().flat_map(rows_of).collect();
    let want: Vec<_> = t
        .order
        .iter()
        .map(|id| (REPO.to_owned(), id.clone()))
        .collect();
    assert_eq!(rows, want);
}

/// Review C1: a `list_commits` walk killed at its wall is terminal: a
/// budget skip, no cursor, and the chain's slot released (the principal
/// can still open two paging chains). Before the fix it answered zero rows
/// and a cursor that re-ran the same walk under the same wall, holding a
/// slot, until the chain's absolute age. A page whose deadline passed
/// before its walk began stays resumable; its resumed walk, killed at the
/// wall, is terminal too.
#[test]
fn list_commits_walk_killed_at_its_wall_is_terminal() {
    let t = two_repos();
    let args = json!({"repo":REPO,"k":1});
    let killed = |v: &Value, before: Option<u64>| {
        let env = ok(v);
        assert_eq!(env["complete"], false, "{v}");
        assert_eq!(env["truncation_reason"]["kind"], "budget", "{v}");
        assert_eq!(env["skipped"][0]["reason"], "budget", "{v}");
        assert_eq!(env["results"]["commits"], json!([]), "{v}");
        assert!(env["results"].get("cursor").is_none(), "{v}");
        assert_eq!(env["results"].get("before").and_then(Value::as_u64), before);
    };
    // Every enumeration hangs.
    let hang = fake_git(
        t.dir.path(),
        "git-hang",
        "for a in \"$@\"; do if [ \"$a\" = --timestamp ]; then exec /bin/sleep 120; fi; done",
    );
    let slow = Core::with_config(
        Arc::new(StaticSource::new(t.snap.clone())),
        Arc::new(rules()),
        clock(),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            budgets: Budgets {
                wall_interactive: Some(std::time::Duration::from_secs(5)),
                ..Budgets::default()
            },
            history: HistoryConfig {
                git: Some(hang),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let started = std::time::Instant::now();
    for _ in 0..3 {
        killed(&call(&slow, "bob", "list_commits", &args), None);
    }
    // Three walls of 5 s; a walk that was not killed would sleep 120 s each.
    assert!(started.elapsed() < std::time::Duration::from_secs(60));
    // The killed walks held nothing, so the pool still admits this
    // principal's two chains (a page cut before its walk keeps a slot),
    // and refuses a third.
    let pending = |core: &Core| {
        tools::call(
            core,
            &Principal::user("bob"),
            "list_commits",
            &args,
            CancelToken::deadline_after_checks(0),
        )
        .unwrap()
        .structured
    };
    let p1 = pending(&slow);
    assert!(p1["results"]["cursor"].is_string(), "{p1}");
    let p2 = pending(&slow);
    assert!(p2["results"]["cursor"].is_string(), "{p2}");
    let p_refused = pending(&slow);
    assert!(p_refused["results"].get("cursor").is_none(), "{p_refused}");
    // The resumed walk, killed at the wall, ends that chain and frees it.
    let mut resume = args.clone();
    resume["cursor"] = p1["results"]["cursor"].clone();
    killed(&call(&slow, "bob", "list_commits", &resume), Some(0));
    let p3 = pending(&slow);
    assert!(p3["results"]["cursor"].is_string(), "{p3}");
}

/// Review C-L6: a page waiting for its chain's slot, which another page of
/// the same chain holds across a slow enumeration, honours its own cancel
/// token and deadline instead of blocking until the other page is done;
/// the waiting page's refusal leaves the chain to the page that holds it.
#[test]
fn list_commits_page_waiting_for_its_chain_honours_cancel() {
    use std::time::Duration;
    let t = two_repos();
    // Long enough that the held walk is not cut off while the two pages
    // below are refused.
    let core = t.core(Duration::from_secs(60));
    let args = json!({"repo":REPO,"k":2});
    let first = tools::call(
        &core,
        &Principal::user("bob"),
        "list_commits",
        &args,
        CancelToken::deadline_after_checks(0),
    )
    .unwrap()
    .structured;
    let mut resume = args.clone();
    resume["cursor"] = first["results"]["cursor"].clone();
    assert!(resume["cursor"].is_string(), "{first}");
    t.mark("enum-slow-all", true);
    std::thread::scope(|s| {
        let holder = s.spawn(|| call(&core, "bob", "list_commits", &resume));
        // Wait until the holder's walk has started (it holds the slot from
        // then until the test lets its enumeration go), instead of guessing
        // a delay.
        // The time the holder's own work may take, before and after the
        // hold: its wall above is long only for the refusals' sake.
        const OWN: Duration = Duration::from_secs(17);
        let started = t.dir.path().join("enum-started");
        let ticks = ticks::Ticks::start();
        while !started.exists() {
            assert!(ticks.elapsed() < OWN, "the holder never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        let before = ticks.elapsed();
        // Each refusal many times over, so that one that comes late adds up:
        // together they take a small part of the limit, and half a second's
        // delay in each is past it. A single one has two seconds. Both are
        // counted in ticks: neither goes on while this process stands still.
        const TIMES: usize = 20;
        const LIMIT: Duration = Duration::from_secs(10);
        const EACH: Duration = Duration::from_secs(2);
        let refused = |token: &dyn Fn() -> CancelToken, code, why: &str| {
            let all = ticks::Ticks::start();
            for _ in 0..TIMES {
                let bob = Principal::user("bob");
                let t = ticks::Ticks::start();
                let e = tools::call(&core, &bob, "list_commits", &resume, token()).expect_err(why);
                let took = t.elapsed();
                assert!(took < EACH, "{why}, but late: {took:?}");
                assert_eq!(e.code, code);
                assert!(!holder.is_finished(), "waited for the other page");
                let took = all.elapsed();
                assert!(took < LIMIT, "{why}, but late together: {took:?}");
            }
        };
        let cancelled = || {
            let c = CancelToken::new();
            c.cancel();
            c
        };
        refused(
            &cancelled,
            lanternfish_server::error::ErrorCode::Cancelled,
            "a cancelled page answers cancelled",
        );
        refused(
            &|| CancelToken::deadline_after_checks(3),
            lanternfish_server::error::ErrorCode::Overloaded,
            "a page whose deadline passes while waiting is refused",
        );
        // All the answers came with the holder's walk still held. A page that
        // waited for it instead would have left the walk to be cut off at
        // the wall, and the holder without its commits.
        let ticks = ticks::Ticks::start();
        t.mark("enum-slow-all", false);
        let held = holder.join().unwrap();
        let own = before + ticks.elapsed();
        assert!(own < OWN, "the holder itself took {own:?}");
        let env = ok(&held);
        assert_eq!(env["results"]["commits"].as_array().unwrap().len(), 2);
        assert!(env["results"]["cursor"].is_string(), "{held}");
    });
}

// ------------------------------------------- R130: on_incomplete paging

/// `args` with `on_incomplete: "error"`.
fn strict(args: &Value) -> Value {
    let mut a = args.clone();
    a["on_incomplete"] = json!("error");
    a
}

/// The `(repo, commit)` rows of every page of `seq`, in order.
fn chain_rows(seq: &[Value]) -> Vec<(String, String)> {
    seq.iter().flat_map(rows_of).collect()
}

/// R130 (D97 follow-up): a history search page that stops with the cursor
/// discloses a `budget` entry for every repository the next page walks.
/// Those are the page boundary, not a shortfall: under
/// `on_incomplete: "error"` every page is answered, byte for byte as in
/// disclose mode, and the chain's rows are the disclose chain's.
#[test]
fn r130_error_mode_pages_a_history_search_through_its_continuations() {
    let t = two_repos();
    let core = t.core(std::time::Duration::from_secs(30));
    for k in [1u64, 3, 7] {
        let q = json!({"query":"type:commit","syntax":"zoekt","k":k});
        let mut disclose = pages(&core, "alice", "search_code", &q);
        assert!(disclose.len() > 2, "k {k}: one page only");
        // The setting the red run shows: every page but the last carries
        // only continuation entries, all `budget`, next to its cursor.
        for p in &disclose[..disclose.len() - 1] {
            let env = ok(p);
            assert_eq!(env["complete"], false, "{p}");
            assert!(env["cursor"].is_string(), "{p}");
            let skipped = env["skipped"].as_array().unwrap();
            assert!(!skipped.is_empty(), "{p}");
            assert!(skipped.iter().all(|s| s["reason"] == "budget"), "{p}");
        }
        let last = ok(disclose.last().unwrap());
        assert_eq!(last["complete"], true, "{last}");
        let mut error = pages(&core, "alice", "search_code", &strict(&q));
        assert_eq!(chain_rows(&error), chain_rows(&disclose), "k {k}");
        normalize(&mut disclose);
        normalize(&mut error);
        assert_eq!(error, disclose, "k {k}");
    }
    // A page cut by the deadline (the first repository enumerated, the
    // second not yet): `truncation_reason: budget`, both repositories
    // continued by the cursor. Answered in error mode; the chain then
    // returns both repositories' every commit.
    let q = json!({"query":"type:commit","syntax":"zoekt","k":7});
    let first = search_page(&core, &strict(&q), CancelToken::deadline_after_checks(1));
    let env = ok(&first);
    assert_eq!(env["truncation_reason"]["kind"], "budget", "{first}");
    assert_eq!(rows_of(&first), []);
    let mut rows = Vec::new();
    for p in rest_of_chain(&core, &strict(&q), &first, 7) {
        rows.extend(rows_of(&p));
    }
    let want = chain_rows(&pages(&core, "alice", "search_code", &q));
    assert_eq!(want.len(), 2 * t.order.len());
    assert_eq!(rows, want);
}

/// R130, no false negative: a repository no later page will walk (its
/// enumeration outlasted a whole page's deadline, so the chain reports it
/// instead of retrying it) is a real shortfall. The page that first
/// reports it is refused in error mode, next to a cursor that still
/// continues the other repository; so is a terminal page cut by Git's
/// output ceiling.
#[test]
fn r130_a_true_budget_shortfall_still_refuses() {
    let t = two_repos();
    t.mark("enum-slow", true);
    let core = t.core(std::time::Duration::from_secs(8));
    let q = json!({"query":"type:commit","syntax":"zoekt","k":200});
    // Page one: the copy's enumeration hit the deadline after the first
    // repository's, so the next page tries it again: a continuation.
    let first = search_page(&core, &strict(&q), CancelToken::new());
    assert!(ok(&first)["cursor"].is_string(), "{first}");
    // Page two: the copy outlasts the whole deadline: reported, never
    // retried. Refused, naming it, with no row and no cursor.
    let mut a = strict(&q);
    a["cursor"] = ok(&first)["cursor"].clone();
    let second = search_page(&core, &a, CancelToken::new());
    let e = &second["err"]["error"];
    assert_eq!(e["code"], "incomplete", "{second}");
    assert!(
        e["detail"]
            .as_str()
            .unwrap()
            .starts_with("incomplete: budget;"),
        "{second}"
    );
    assert!(
        e["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["reason"] == "budget" && s["scope"]["repo"] == COPY),
        "{second}"
    );
    assert!(e.get("cursor").is_none() && e.get("results").is_none());

    // Git's output ceiling: a terminal page (no cursor) whose only skip is
    // `budget`.
    let b = built(Hidden::Base);
    let tiny = Core::with_config(
        Arc::new(StaticSource::new(b.snap.clone())),
        Arc::new(rules()),
        clock(),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            history: HistoryConfig {
                max_output_bytes: 8,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let q = json!({"query":"type:commit","syntax":"zoekt","k":1});
    let page = call(&tiny, "bob", "search_code", &strict(&q));
    assert_eq!(err_code(&page), "incomplete", "{page}");
}

/// R130, hidden equals absent: a repository bob cannot see, whatever its
/// state (unreadable, its metadata broken), changes nothing in bob's
/// paged history search, in either mode: every page, refusal or answer, is
/// byte-identical to the world where that repository does not exist.
#[test]
fn r130_a_hidden_repository_changes_no_history_page() {
    let t = two_repos();
    // The world without the copy: the same first repository, same git.
    let b = built(Hidden::Base);
    let mut m = manifest(&b.fx, false);
    m.repos[0].refs.retain(|r| r.name == "refs/heads/main");
    let idx = t.dir.path().join("index-one");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let one: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
    let core_of = |snap: &Arc<dyn IndexSnapshot>| {
        Core::with_config(
            Arc::new(StaticSource::new(snap.clone())),
            Arc::new(rules()),
            clock(),
            CoreConfig {
                toolset: Toolset::default().with_history(true).unwrap(),
                history: HistoryConfig {
                    git: Some(t.git.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    };
    let absent = core_of(&one);
    let transcript = |core: &Core| {
        let mut out = Vec::new();
        for k in [1u64, 4] {
            for q in [
                json!({"query":"type:commit","syntax":"zoekt","k":k}),
                json!({"query":"type:commit","syntax":"zoekt","k":k,"on_incomplete":"error"}),
                json!({"query":"type:commit","syntax":"zoekt","k":k,"on_incomplete":"disclose"}),
            ] {
                let mut seq = pages(core, "bob", "search_code", &q);
                normalize(&mut seq);
                out.push(seq);
            }
        }
        out
    };
    let base = transcript(&absent);
    // Bob's error-mode chain passes on every page (only continuations).
    assert!(base[1].len() > 1 && base[1].iter().all(|p| p.get("ok").is_some()));
    for marks in [&[][..], &["enum-broken"], &["meta-broken"]] {
        for m in marks {
            t.mark(m, true);
        }
        let hidden = core_of(&t.snap);
        assert_eq!(transcript(&hidden), base, "{marks:?}");
        for m in marks {
            t.mark(m, false);
        }
    }
    // Positive control: alice sees the broken copy, and her error-mode
    // answer differs from bob's (refused).
    t.mark("enum-broken", true);
    let alice = core_of(&t.snap);
    let page = call(
        &alice,
        "alice",
        "search_code",
        &json!({"query":"type:commit","syntax":"zoekt","k":1,"on_incomplete":"error"}),
    );
    assert_eq!(err_code(&page), "incomplete", "{page}");
}

/// `rules()`, plus a `sync_error` (TM-G8) on one repository.
#[derive(Debug)]
struct SyncErrorOn(&'static str);

impl Visibility for SyncErrorOn {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        let v = rules().view(p, snap)?;
        let i = snap.repo_by_id(self.0).unwrap();
        Ok(v.with_sync_errors(snap, vec![(i, std::time::SystemTime::UNIX_EPOCH)]))
    }
}

/// A world of `n` repositories `fixtures/r00`.. plus `fixtures/zz`, every
/// one the fixture's `main` (one shared mirror), `zz` with a `sync_error`.
fn many_repos_sync_error(n: usize) -> Core {
    let snap = many_repos_world(n);
    core_on(&snap, Arc::new(SyncErrorOn("fixtures/zz")), false, None)
}

/// [`many_repos_sync_error`]'s repositories, indexed, without the rule.
fn many_repos_world(n: usize) -> Arc<dyn IndexSnapshot> {
    let b = built(Hidden::Base);
    let mut m = manifest(&b.fx, false);
    m.repos[0].refs.retain(|r| r.name == "refs/heads/main");
    let one = m.repos.remove(0);
    for id in (0..n)
        .map(|i| format!("fixtures/r{i:02}"))
        .chain(["fixtures/zz".to_owned()])
    {
        let mut r = one.clone();
        r.repo_id = id;
        m.repos.push(r);
    }
    m.validate().unwrap();
    cached::open(&m)
}

/// R130 review HIGH 1, no false negative: a history page whose `skipped`
/// overflows with continuations must not hide a repository's view
/// disclosure (`sync_error` here) behind the `overflow` and be answered in
/// error mode. The page is refused; the same page in disclose mode is
/// answered as before.
#[test]
fn r130_an_overflow_never_hides_a_view_disclosure() {
    let q = json!({"query":"type:commit","syntax":"zoekt","k":1});
    // Positive control: with few repositories the disclosure is shown and
    // error mode refuses the page.
    let small = many_repos_sync_error(2);
    let page = call(&small, "alice", "search_code", &q);
    let skipped = ok(&page)["skipped"].as_array().unwrap();
    assert!(
        skipped
            .iter()
            .any(|s| s["reason"] == "sync_error" && s["scope"]["repo"] == "fixtures/zz"),
        "{page}"
    );
    assert_eq!(
        err_code(&call(&small, "alice", "search_code", &strict(&q))),
        "incomplete"
    );
    // Sixty continued repositories: `zz`'s `sync_error` sorts behind the
    // overflow.
    let big = many_repos_sync_error(60);
    let page = call(&big, "alice", "search_code", &q);
    let env = ok(&page);
    assert!(env["cursor"].is_string(), "{page}");
    assert_eq!(env["complete"], false, "{page}");
    let skipped = env["skipped"].as_array().unwrap();
    assert!(skipped.iter().any(|s| s["reason"] == "overflow"), "{page}");
    assert!(
        !skipped.iter().any(|s| s["reason"] == "sync_error"),
        "{page}"
    );
    let page = call(&big, "alice", "search_code", &strict(&q));
    assert_eq!(err_code(&page), "incomplete", "{page}");
}

/// `inner`, plus a pending view naming `unavailable` repositories as made
/// unavailable by their code host (D37, `repo_unavailable`). As the real
/// sources do, a repository is named only to a principal who sees one of
/// its refs; every principal gets a pending view, so the envelope's other
/// fields never depend on it.
#[derive(Debug)]
struct UnavailableOn {
    inner: RefSetVisibility,
    unavailable: &'static [&'static str],
}

impl Visibility for UnavailableOn {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        let v = self.inner.view(p, snap)?;
        let unavailable_repos = self
            .unavailable
            .iter()
            .filter(|id| {
                snap.repo_by_id(id)
                    .is_some_and(|i| snap.repos()[i as usize].refs.iter().any(|&r| v.contains(r)))
            })
            .map(|id| (id.to_string(), Unavailable::Disabled))
            .collect();
        Ok(v.with_pending(
            snap,
            PendingView {
                unavailable_repos,
                ..PendingView::default()
            },
        ))
    }
}

/// A world of `n` repositories `fixtures/r00`.. plus `extra`, every one
/// the fixture's `main` (one shared mirror).
fn many_repos(n: usize, extra: &[&str], vis: Arc<dyn Visibility>) -> Core {
    let b = built(Hidden::Base);
    let mut m = manifest(&b.fx, false);
    m.repos[0].refs.retain(|r| r.name == "refs/heads/main");
    let one = m.repos.remove(0);
    for id in (0..n)
        .map(|i| format!("fixtures/r{i:02}"))
        .chain(extra.iter().map(|s| s.to_string()))
    {
        let mut r = one.clone();
        r.repo_id = id;
        m.repos.push(r);
    }
    m.validate().unwrap();
    core_on(&cached::open(&m), vis, false, None)
}

/// Carol sees every fixture but `fixtures/secret`. Her rules go to one
/// principal per mode too: a chain the tests leave open holds one of the
/// two history slots a principal has.
const CAROL: &[&str] = &["fixtures/*", "!fixtures/secret"];

fn carol_rules() -> RefSetVisibility {
    RefSetVisibility::from_rules(
        [
            ("carol", CAROL),
            ("carol-error", CAROL),
            ("carol-disclose", CAROL),
        ],
        clock().now(),
    )
    .unwrap()
}

/// The first `n` pages of the chain from `args` (fewer if it ends).
fn first_pages(core: &Core, who: &str, args: &Value, n: usize) -> Vec<Value> {
    let mut out = vec![call(core, who, "search_code", args)];
    while out.len() < n {
        let Some(c) = out.last().and_then(|v| v["ok"]["cursor"].as_str()) else {
            break;
        };
        let mut a = args.clone();
        a["cursor"] = json!(c);
        out.push(call(core, who, "search_code", &a));
    }
    out
}

/// Each page of the error-mode chain equals the disclose-mode page (the
/// same answer, `on_incomplete` aside), and the chain overflows. Only
/// the first pages: at `k: 1` the whole chain runs to thousands.
fn assert_error_chain_answers(core: &Core, q: &Value) {
    let mut d = q.clone();
    d["on_incomplete"] = json!("disclose");
    let mut want = first_pages(core, "carol-disclose", &d, 3);
    let mut got = first_pages(core, "carol-error", &strict(q), 3);
    normalize(&mut want);
    normalize(&mut got);
    assert!(
        want.iter()
            .any(|p| p.to_string().contains("\"reason\":\"overflow\"")),
        "the chain must overflow: {want:?}"
    );
    assert_eq!(got, want);
}

/// R147 (R130 review-2 LOW 1): one repository its code host made
/// unavailable (informational, D37) among 60 continued ones sorts behind
/// the overflow; the error-mode page is answered as the disclose-mode one.
/// Also R130 review-2 LOW 2: with no such repository, an overflow of
/// continuations alone is answered in error mode.
#[test]
fn r147_an_informational_entry_behind_the_overflow_is_answered() {
    let q = json!({"query":"type:commit","syntax":"zoekt","k":1});
    let vis = |u: &'static [&'static str]| {
        Arc::new(UnavailableOn {
            inner: carol_rules(),
            unavailable: u,
        }) as Arc<dyn Visibility>
    };
    // Positive control: with few repositories the entry is shown, and
    // error mode answers.
    let small = many_repos(2, &["fixtures/zz"], vis(&["fixtures/zz"]));
    let page = call(&small, "carol", "search_code", &q);
    assert!(
        ok(&page)["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["reason"] == "repo_unavailable" && s["scope"]["repo"] == "fixtures/zz"),
        "{page}"
    );
    ok(&call(&small, "carol", "search_code", &strict(&q)));
    // LOW 2: sixty continuations alone.
    let plain = many_repos(60, &["fixtures/zz"], vis(&[]));
    assert_error_chain_answers(&plain, &q);
    // Sixty continuations and `zz` unavailable: the entry is hidden.
    let big = many_repos(60, &["fixtures/zz"], vis(&["fixtures/zz"]));
    let page = call(&big, "carol", "search_code", &q);
    let env = ok(&page);
    assert!(env["cursor"].is_string(), "{page}");
    let skipped = env["skipped"].as_array().unwrap();
    assert!(skipped.iter().any(|s| s["reason"] == "overflow"), "{page}");
    assert!(
        !skipped.iter().any(|s| s["reason"] == "repo_unavailable"),
        "{page}"
    );
    assert_error_chain_answers(&big, &q);
}

/// R147, hidden equals absent: a repository carol cannot see, whether its
/// code host made it unavailable or not, changes none of carol's
/// overflowing history pages in either mode.
#[test]
fn r147_a_hidden_repository_changes_no_overflowing_page() {
    let transcript = |core: &Core| {
        let mut out = Vec::new();
        for (who, mode) in [
            ("carol", None),
            ("carol-error", Some("error")),
            ("carol-disclose", Some("disclose")),
        ] {
            let mut q = json!({"query":"type:commit","syntax":"zoekt","k":1});
            if let Some(m) = mode {
                q["on_incomplete"] = json!(m);
            }
            let mut seq = first_pages(core, who, &q, 3);
            normalize(&mut seq);
            out.push(seq);
        }
        out
    };
    for shown in [&[][..], &["fixtures/zz"]] {
        let vis = |hidden: &'static [&'static str]| {
            let u: Vec<&'static str> = shown.iter().chain(hidden).copied().collect();
            Arc::new(UnavailableOn {
                inner: carol_rules(),
                unavailable: Vec::leak(u),
            }) as Arc<dyn Visibility>
        };
        let absent = many_repos(60, &["fixtures/zz"], vis(&[]));
        let base = transcript(&absent);
        // The error-mode chain is answered on every page.
        assert!(base[1].len() > 1 && base[1].iter().all(|p| p.get("ok").is_some()));
        for hidden in [&[][..], &["fixtures/secret"]] {
            let with = many_repos(60, &["fixtures/secret", "fixtures/zz"], vis(hidden));
            assert_eq!(transcript(&with), base, "{shown:?} {hidden:?}");
        }
    }
}

/// R130 review 2 LOW 2: the other half of the overflow rule. A history
/// page whose `skipped` overflows with nothing but continuations is still
/// answered in error mode (a later change must not make an overflow
/// refuse every page of a large organization).
#[test]
fn r130_an_overflow_of_continuations_alone_is_answered() {
    let q = json!({"query":"type:commit","syntax":"zoekt","k":1});
    let snap = many_repos_world(60);
    let core = core_on(&snap, Arc::new(rules()), false, None);
    let page = call(&core, "alice", "search_code", &strict(&q));
    let env = ok(&page);
    assert!(env["cursor"].is_string(), "{page}");
    assert_eq!(env["complete"], false, "{page}");
    let skipped = env["skipped"].as_array().unwrap();
    assert!(skipped.iter().any(|s| s["reason"] == "overflow"), "{page}");
    assert!(
        skipped
            .iter()
            .all(|s| s["reason"] == "budget" || s["reason"] == "overflow"),
        "{page}"
    );
}

/// R89 (H9 everywhere): a mirror's `info/grafts` file or replace refs never
/// change which commits bob can use outside the history walker either.
/// `compare_revisions` and `list_refs(contains_commit)` decide usability
/// with `merge-base --is-ancestor`; under a grafts file that cuts `c38`
/// off from its parents, plain git called `c20` unreachable and both tools
/// refused a visible commit. Each answer, and the git spawn sequence,
/// equals the mirror with nothing hidden.
#[test]
fn compare_and_contains_ignore_grafts_and_replace_refs() {
    let base = built(Hidden::None);
    let rec = Arc::new(Rec::default());
    let reqs = |fx: &HistoryFixture| -> Vec<(&'static str, Value)> {
        let mut v = Vec::new();
        for (b, h) in [("c20", "c39"), ("c10", "c38"), ("root", "c30")] {
            v.push((
                "compare_revisions",
                json!({"repo": REPO, "base": fx.id(b), "head": fx.id(h)}),
            ));
        }
        for c in ["root", "c10", "c20", "c30", "c37", "c38", "c39"] {
            v.push((
                "list_refs",
                json!({"repo": REPO, "contains_commit": fx.id(c)}),
            ));
        }
        v
    };
    let run = |core: &Core, fx: &HistoryFixture| -> Vec<Value> {
        let mut out: Vec<Value> = reqs(fx)
            .iter()
            .map(|(t, a)| call(core, "bob", t, a))
            .collect();
        normalize(&mut out);
        out
    };
    let alice = core_on(&base.snap, Arc::new(rules()), true, Some(rec.clone()));
    let want = run(&alice, &base.fx);
    let want_spawns = shape(&rec.take());
    // Positive control: every compare answered, every list_refs found main.
    for (w, (t, a)) in want.iter().zip(reqs(&base.fx)) {
        let o = ok(w);
        if t == "list_refs" {
            assert!(o.to_string().contains("refs/heads/main"), "{a}: {w}");
        }
    }
    for v in [Hidden::Grafts, Hidden::Replace] {
        let b = built(v);
        let core = core_on(&b.snap, Arc::new(rules()), true, Some(rec.clone()));
        let got = run(&core, &b.fx);
        for ((w, g), (t, a)) in want.iter().zip(&got).zip(reqs(&b.fx)) {
            assert_eq!(g, w, "{v:?} {t} {a}");
        }
        assert_eq!(shape(&rec.take()), want_spawns, "{v:?}: spawn sequences");
    }
}

/// A commit-search page that is short for a budget (a repository whose
/// enumeration outlasted a page) and ends on `k`, or on the response size,
/// names both cuts.
#[test]
fn a_budget_commit_search_page_names_what_ended_it() {
    let t = two_repos();
    t.mark("enum-slow", true);
    let check = |k: u64, response_bytes: usize, end: &str| {
        let core = t.core_of(std::time::Duration::from_secs(8), response_bytes);
        let q = json!({"query":"type:commit","syntax":"zoekt","k":k});
        let first = search_page(&core, &q, CancelToken::new());
        // Page two reports the copy, never to be retried: a budget cut of
        // its own on every later page.
        let rest = rest_of_chain(&core, &q, &first, k);
        let (last, paged) = rest[1..].split_last().unwrap();
        assert!(!paged.is_empty());
        for p in paged {
            let t = &ok(p)["truncation_reason"];
            assert!(!rows_of(p).is_empty(), "{p}");
            assert_eq!(t["kind"], "budget", "{p}");
            assert_eq!(t["also"], json!([end]), "{p}");
        }
        // The last page's end is no cut.
        let t = &ok(last)["truncation_reason"];
        assert_eq!(t["kind"], "budget", "{last}");
        assert!(t.get("also").is_none(), "{last}");
    };
    // Each waits out the slow copy: side by side.
    std::thread::scope(|s| {
        s.spawn(|| check(1, 256 << 10, "k_limit"));
        s.spawn(|| check(200, 2048, "cap"));
    });
}

/// The mirrors' diffs, each cut before its first entry: no commit's change
/// can be checked (`not_checked`, a budget shortfall).
#[derive(Debug, Default)]
struct CutDiff(lanternfish_server::diff::MirrorDiff);

impl lanternfish_server::diff::RevisionDiff for CutDiff {
    fn diff(
        &self,
        _: &lanternfish_server::snapshot::RepoInfo,
        _: &str,
        _: &str,
    ) -> anyhow::Result<Arc<lanternfish_server::diff::TreeDiff>> {
        Ok(Arc::new(lanternfish_server::diff::TreeDiff {
            entries: Vec::new(),
            truncated: true,
            stopped_early: true,
        }))
    }

    fn commit_tree(
        &self,
        repo: &lanternfish_server::snapshot::RepoInfo,
        commit: &str,
    ) -> anyhow::Result<String> {
        self.0.commit_tree(repo, commit)
    }

    fn blob_sizes(
        &self,
        repo: &lanternfish_server::snapshot::RepoInfo,
        oids: &[&str],
    ) -> anyhow::Result<Vec<Option<u64>>> {
        self.0.blob_sizes(repo, oids)
    }

    fn read_blobs(
        &self,
        repo: &lanternfish_server::snapshot::RepoInfo,
        oids: &[&str],
    ) -> anyhow::Result<Vec<Option<Vec<u8>>>> {
        self.0.read_blobs(repo, oids)
    }
}

/// A `line_history` page whose rows a budget left unchecked and that ends
/// on `k`, or on the response size, names both cuts; the last page's end is
/// not a cut.
#[test]
fn a_budget_line_history_page_names_what_ended_it() {
    let b = built(Hidden::Base);
    for (k, response_bytes, end) in [(1, 256 << 10, "k_limit"), (100, 600, "cap")] {
        let core = Core::with_config(
            Arc::new(StaticSource::new(b.snap.clone())),
            Arc::new(rules()),
            clock(),
            CoreConfig {
                toolset: Toolset::default().with_history(true).unwrap(),
                diff: Some(Arc::new(CutDiff::default())),
                budgets: Budgets {
                    response_bytes,
                    ..Budgets::default()
                },
                ..Default::default()
            },
        );
        let args = json!({"repo": REPO, "ref": "v1", "path": "src/a.rs", "start_line": 1,
            "end_line": 100, "k": k});
        let all = pages(&core, "bob", "line_history", &args);
        let (last, paged) = all.split_last().unwrap();
        assert!(!paged.is_empty(), "{last}");
        for p in paged {
            let t = &ok(p)["truncation_reason"];
            assert_eq!(t["kind"], "budget", "{p}");
            assert_eq!(t["also"], json!([end]), "{p}");
        }
        let t = &ok(last)["truncation_reason"];
        assert_eq!(t["kind"], "budget", "{last}");
        assert!(t.get("also").is_none(), "{last}");
    }
}

/// Naming the second cut never costs a commit-search page a row or its
/// cursor. The least size that serves the page is that of the page without
/// `also`, with the cursor's reserve; from there up the row and the cursor
/// are there, and `also` is there exactly when the finished page has room.
#[test]
fn a_second_cut_never_costs_a_commit_search_page_its_row_or_cursor() {
    const CURSOR_RESERVE: usize = 160;
    let t = two_repos();
    t.mark("enum-slow", true);
    // U+FFFD in a query adds a `query_note` to every page.
    let check = |query: &str| {
        // Page three is the first with rows (page two reports the copy).
        let third = |response_bytes: usize| {
            let core = t.core_of(std::time::Duration::from_secs(8), response_bytes);
            let mut q = json!({"query": query, "syntax": "zoekt", "k": 1});
            for _ in 0..2 {
                let p = search_page(&core, &q, CancelToken::new());
                q["cursor"] = ok(&p)["cursor"].clone();
                assert!(q["cursor"].is_string(), "{p}");
            }
            search_page(&core, &q, CancelToken::new())
        };
        let whole = third(256 << 10);
        let mut e = ok(&whole).clone();
        assert_eq!(rows_of(&whole).len(), 1, "{whole}");
        assert_eq!(e["truncation_reason"]["also"], json!(["k_limit"]), "{e}");
        assert_eq!(e.get("query_note").is_some(), query.contains('\u{fffd}'));
        let named = e.to_string().len();
        let also = e["truncation_reason"].as_object_mut().unwrap();
        also.remove("also").unwrap();
        e.as_object_mut().unwrap().remove("cursor").unwrap();
        let least = e.to_string().len() + CURSOR_RESERVE;
        // Each page waits out the slow copy twice: side by side.
        let sizes = [least - 1, least, least + 9, least + 18, least + 19];
        let pages: Vec<Value> = std::thread::scope(|s| {
            let third = &third;
            let runs: Vec<_> = sizes.iter().map(|n| s.spawn(move || third(*n))).collect();
            runs.into_iter().map(|r| r.join().unwrap()).collect()
        });
        for (size, p) in sizes.into_iter().zip(&pages) {
            let e = ok(p);
            assert_eq!(e["complete"], false, "{size}: {p}");
            let fits = size >= least;
            assert_eq!(rows_of(p).len(), usize::from(fits), "{size}: {p}");
            assert_eq!(e["cursor"].is_string(), fits, "{size}: {p}");
            if fits {
                assert!(e.to_string().len() <= size, "{size}: {p}");
                assert_eq!(e["truncation_reason"]["kind"], "budget", "{size}: {p}");
                let want = (named <= size).then(|| json!(["k_limit"]));
                assert_eq!(e["truncation_reason"].get("also"), want.as_ref(), "{p}");
            }
        }
    };
    std::thread::scope(|s| {
        s.spawn(|| check("type:commit"));
        s.spawn(|| check("type:commit -repo:\u{fffd}"));
    });
}

/// `n` commits on `main`, one after the other. Each subject names its commit
/// at both ends and is many times longer shown than stored. `f` changes its
/// first line in each of them; the last one also adds `l` (long lines) and a
/// directory `d` of files, one with a patch longer than a text, and has
/// `last_message` where one is given.
fn long_history(
    n: usize,
    last_message: Option<&str>,
) -> (Mini, Arc<dyn IndexSnapshot>, String, String) {
    let g = Mini::new();
    let mut s = String::new();
    for i in 0..n {
        let date = 1_700_000_000 + i;
        let subject = format!("c{i:03}. {} .c{i:03}", "\u{7f}".repeat(90));
        let subject = match last_message {
            Some(m) if i + 1 == n => m.to_owned(),
            _ => subject,
        };
        s.push_str(&format!(
            "commit refs/heads/main\nauthor A <a@x> {date} +0000\n\
             committer A <a@x> {date} +0000\ndata {}\n{subject}\n",
            subject.len()
        ));
        let mut file = |path: &str, content: String| {
            s.push_str(&format!(
                "M 100644 inline {path}\ndata {}\n{content}\n",
                content.len()
            ));
        };
        file("f", format!("v{i}\nsame\n"));
        if i + 1 == n {
            let line = |k: usize| format!("L{k:04}. {} .L{k:04}\n", "x".repeat(200));
            file("l", (1..=450).map(line).collect());
            for k in 0..200 {
                let long = if k == 100 { 380 } else { 2 };
                let mut text = format!("<{k:03}\n");
                text.push_str(&format!("{}\n", "y".repeat(200)).repeat(long));
                text.push_str(&format!("{k:03}>\n"));
                file(&format!("d/{k:03}"), text);
            }
        }
    }
    g.piped(&["fast-import", "--quiet"], s.as_bytes());
    let tip = g.piped(&["rev-parse", "refs/heads/main"], b"");
    let tree = g.piped(&["rev-parse", "refs/heads/main^{tree}"], b"");
    let snap = g.snap(&tip, &tree);
    (g, snap, tip, tree)
}

/// Reads the texts only: from `args` on, `next` names the argument to add
/// for the page after a text. Every text of the chain.
fn texts(
    core: &Core,
    tool: &str,
    args: &Value,
    next: impl Fn(&str) -> Option<(&'static str, Value)>,
) -> Vec<String> {
    let (mut ask, mut out) = (args.clone(), Vec::new());
    loop {
        assert!(out.len() < 100, "{tool}: no end");
        let a = call(core, "bob", tool, &ask);
        ok(&a);
        let text = a["text"].as_str().unwrap().to_owned();
        let more = next(&text);
        out.push(text);
        match more {
            Some((key, value)) => ask[key] = value,
            None => return out,
        }
    }
}

/// The word after `label` at the start of a line.
fn word_after<'a>(text: &'a str, label: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|l| l.strip_prefix(label))
        .and_then(|l| l.split_whitespace().next())
}

fn next_cursor(text: &str) -> Option<(&'static str, Value)> {
    word_after(text, "cursor: ").map(|c| ("cursor", json!(c)))
}

/// Who follows the cursors and reads nothing but the text gets every commit
/// of every paged history tool once, in both formats.
#[test]
fn a_reader_of_the_text_gets_every_commit_once() {
    let n = 150;
    let (_g, snap, _, _) = long_history(n, None);
    let core = core_on(&snap, small_vis(), true, None);
    let repo = "fixtures/small";
    for (tool, args) in [
        ("file_history", json!({"repo": repo, "path": "f", "k": 200})),
        ("list_commits", json!({"repo": repo, "k": 200})),
        (
            "line_history",
            json!({"repo": repo, "path": "f", "start_line": 1, "end_line": 1, "k": 200}),
        ),
        (
            "search_code",
            json!({"query": "type:commit", "syntax": "zoekt", "k": 200}),
        ),
    ] {
        for format in ["concise", "detailed"] {
            let mut args = args.clone();
            args["response_format"] = json!(format);
            // The detailed text is the JSON, which holds the cursor itself.
            let texts = texts(&core, tool, &args, |t| {
                next_cursor(t).or_else(|| {
                    let c = t
                        .lines()
                        .find_map(|l| l.trim().strip_prefix("\"cursor\": \""))?;
                    Some(("cursor", json!(c.trim_end_matches(['"', ',']))))
                })
            });
            assert!(texts.len() > 1, "{tool} {format}: one page");
            for t in &texts {
                assert!(t.len() <= tools::MAX_TEXT_BYTES, "{tool} {format}");
                assert!(!t.contains("text truncated"), "{tool} {format}");
            }
            let all = texts.concat();
            for i in 0..n {
                for name in [format!("c{i:03}. "), format!(" .c{i:03}")] {
                    let seen = all.matches(&name).count();
                    assert_eq!(seen, 1, "{tool} {format}: {name:?}");
                }
            }
        }
    }
}

/// The same for the changed files and their patches. One patch is longer
/// than a text: its page says that it is cut, and the next one goes on.
#[test]
fn a_reader_of_the_text_gets_every_changed_file_once() {
    let (_g, snap, tip, _) = long_history(3, None);
    let core = core_on(&snap, small_vis(), true, None);
    let args = json!({"repo": "fixtures/small", "commit": tip, "patch": true, "k": 1000});
    let texts = texts(&core, "read_commit", &args, next_cursor);
    assert_every_file_once(&texts);
}

/// `compare_revisions` between two branches, read the same way.
#[test]
fn a_reader_of_the_text_gets_every_compared_file_once() {
    let (g, _, tip, tree) = long_history(3, None);
    let base = g.piped(&["rev-parse", "refs/heads/main^"], b"");
    let base_tree = g.piped(&["rev-parse", "refs/heads/main^^{tree}"], b"");
    let snap = g.snap_of(&[
        ("refs/heads/base", &base, &base_tree),
        ("refs/heads/main", &tip, &tree),
    ]);
    let core = core_on(&snap, small_vis(), true, None);
    let args = json!({"repo": "fixtures/small", "base": "refs/heads/base",
                      "head": "refs/heads/main", "patch": true, "k": 1000});
    let texts = texts(&core, "compare_revisions", &args, next_cursor);
    assert_every_file_once(&texts);
}

/// A commit message of nearly 64 KiB leaves the files their room: the first
/// text has its beginning and says how much is left out, the later ones have
/// its first line, and the structured content has it whole every time.
#[test]
fn a_reader_of_the_text_gets_every_file_of_a_long_message() {
    let message: String = (0..1000)
        .map(|i| format!("m{i:04} {}\n", "w".repeat(56)))
        .collect();
    let (_g, snap, tip, _) = long_history(3, Some(&message));
    let core = core_on(&snap, small_vis(), true, None);
    for format in ["concise", "detailed"] {
        let args = json!({"repo": "fixtures/small", "commit": tip, "patch": true, "k": 1000,
                          "response_format": format});
        let whole = call(&core, "bob", "read_commit", &args);
        assert_eq!(ok(&whole)["results"]["message"], json!(message));
        let texts = texts(&core, "read_commit", &args, |t| {
            next_cursor(t).or_else(|| {
                let c = t
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("\"cursor\": \""))?;
                Some(("cursor", json!(c.trim_end_matches(['"', ',']))))
            })
        });
        let lines = (0..1000)
            .take_while(|i| texts[0].contains(&format!("m{i:04} ")))
            .count();
        assert!((200..300).contains(&lines), "{format}: {lines}");
        // Each line has 62 characters and its end.
        let left = message.len() - lines * 63;
        let note = format!("… {left} more bytes of the message (structuredContent has them)");
        assert!(texts[0].contains(&note), "{format}");
        assert!(texts.len() > 2);
        // The JSON of a page with one long patch is cut before its message.
        let is_cut = |t: &&String| format == "detailed" && t.contains("text truncated");
        let cut = texts.iter().filter(is_cut).count();
        assert_eq!(cut, if format == "detailed" { 2 } else { 0 });
        for t in texts[1..].iter().filter(|t| !is_cut(t)) {
            assert!(t.contains("m0000 ") && !t.contains("m0001 "), "{format}");
            assert!(t.contains("(message on the first page)"), "{format}");
        }
        if format == "concise" {
            assert_every_file_once(&texts);
        } else {
            let all = texts.concat();
            for k in 0..200 {
                let path = format!("\"path\": \"d/{k:03}\"");
                // A row's patch comes before its path, and this one is cut.
                let named = usize::from(k != 100);
                assert_eq!(all.matches(&path).count(), named, "{k}");
            }
        }
    }
}

/// The files the last commit of [`long_history`] adds, in these texts.
fn assert_every_file_once(texts: &[String]) {
    let cut: Vec<&String> = texts
        .iter()
        .filter(|t| t.contains("text truncated"))
        .collect();
    // The long patch, and the file `l`.
    assert_eq!(cut.len(), 2);
    assert!(cut[0].contains("\nA d/100\n"));
    // `l` is the last file, so no page follows its cut text.
    let one_row = |t: &String| t.contains("this page has one row and its text is cut");
    assert!(one_row(cut[0]) && !one_row(cut[1]));
    assert_eq!(next_cursor(cut[1]), None);
    let all = texts.concat();
    for k in 0..200 {
        let seen = |what: String| all.matches(&what).count();
        assert_eq!(seen(format!("\nA d/{k:03}\n")), 1, "{k}");
        assert_eq!(seen(format!("\n+<{k:03}\n")), 1, "{k}");
        assert_eq!(seen(format!("\n+{k:03}>\n")), usize::from(k != 100), "{k}");
    }
    assert_eq!(all.matches("\nA l\n").count(), 1);
}

/// And for the lines of a file: `blame` and `read_file` name the line after
/// the last one of the text.
#[test]
fn a_reader_of_the_text_gets_every_line_once() {
    let (_g, snap, _, _) = long_history(2, None);
    let core = core_on(&snap, small_vis(), true, None);
    for (tool, format) in [
        ("blame", "concise"),
        ("blame", "detailed"),
        ("read_file", "concise"),
        ("read_file", "detailed"),
    ] {
        let args = json!({"repo": "fixtures/small", "path": "l", "response_format": format});
        let texts = texts(&core, tool, &args, |t| {
            if tool == "read_file" && format == "detailed" {
                // A window that fits one page (`page::PAGE_BYTES`) is the
                // whole JSON, and names the next line there.
                let v: Value = serde_json::from_str(t).unwrap();
                return v["results"]["next_offset"]
                    .as_u64()
                    .map(|n| ("offset", json!(n)));
            }
            if tool == "read_file" {
                return word_after(t, "next_offset: ")
                    .map(|n| ("offset", json!(n.parse::<u64>().unwrap())));
            }
            let (_, n) = t.split_once("; pass start_line ")?;
            let n = n.split_whitespace().next().unwrap();
            Some(("start_line", json!(n.parse::<u64>().unwrap())))
        });
        assert!(texts.len() > 1, "{tool} {format}: one page");
        let all = texts.concat();
        for k in 1..=450 {
            // A JSON text may show the start of the row it was cut in.
            let seen = all.matches(&format!(" .L{k:04}")).count();
            assert_eq!(seen, 1, "{tool} {format}: line {k}");
            if (tool, format) != ("read_file", "detailed") {
                let seen = all.matches(&format!("L{k:04}. ")).count();
                assert_eq!(seen, 1, "{tool} {format}: line {k}");
            }
        }
    }
}
