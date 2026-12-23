//! `where_else` end to end on the synthetic fixtures (design §17.3, §17.4).
//!
//! - **Exact** (blob and file targets) equals a brute-force `ls-tree` scan
//!   of every visible ref, for alice (everything), bob and carol.
//! - **Snippet** equals an overlapping `memmem` over every visible,
//!   content-searchable blob (`SkipRules::LEGACY_D2`, as the index).
//! - **Near** equals a brute force over every visible searchable blob with
//!   the same fingerprint function, plus exact path-only occurrences.
//! - **Uniformity**: a hidden-only blob id, a random id, a tree id and a
//!   commit id answer alike, in both modes; a hidden near duplicate never
//!   appears; whole responses equal those on an index of only the
//!   principal's visible refs (the restricted oracle).
//! - Budgets and argument errors.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/non_utf8.rs"]
mod non_utf8;

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use lanternfish_core::fixtures;
use lanternfish_core::{Engine, EntryMode, GitRepo, Manifest, SkipRules};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use lanternfish_server::where_else::{near_fingerprints, near_threshold};
use serde_json::{Value, json};

const BOB: &[&str] = &[
    "fixtures/*",
    "!fixtures/alpha-fork",
    "!fixtures/alpha@refs/heads/feature-x",
];
const CAROL: &[&str] = &["fixtures/alpha@refs/heads/main"];

fn bob_sees(repo: &str, rf: &str) -> bool {
    repo.starts_with("fixtures/")
        && repo != "fixtures/alpha-fork"
        && !(repo == "fixtures/alpha" && rf == "refs/heads/feature-x")
}

fn carol_sees(repo: &str, rf: &str) -> bool {
    repo == "fixtures/alpha" && rf == "refs/heads/main"
}

fn alice_sees(_: &str, _: &str) -> bool {
    true
}

/// One tree entry of one `(repo, ref)`.
#[derive(Debug, Clone)]
struct Entry {
    repo: String,
    rf: String,
    path: String,
    mode: EntryMode,
    oid: String,
    /// Content of a regular/executable blob, `None` otherwise.
    content: Option<Arc<Vec<u8>>>,
    /// Content-searchable under `SkipRules::LEGACY_D2`.
    searchable: bool,
}

struct Fixture {
    _dir: tempfile::TempDir,
    full: Arc<dyn IndexSnapshot>,
    bob: Arc<dyn IndexSnapshot>,
    entries: Vec<Entry>,
    /// `(repo, ref, oid)` of entries whose path is not UTF-8.
    non_utf8: Vec<(String, String, String)>,
    /// Subtree ids (`src`, `vendor/...`): listed as directories, never
    /// blobs.
    subtrees: BTreeSet<String>,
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
        let m = fixtures::build(&dir.path().join("fixtures")).unwrap();
        let mut entries = Vec::new();
        let mut non_utf8 = Vec::new();
        let mut subtrees = BTreeSet::new();
        for repo in &m.repos {
            let g = GitRepo::open(&repo.mirror_path).unwrap();
            let mut reader = g.blob_reader().unwrap();
            let mut cache: HashMap<String, Arc<Vec<u8>>> = HashMap::new();
            for rf in &repo.refs {
                for e in g.ls_tree_with_trees(&rf.root_tree).unwrap() {
                    if e.mode == EntryMode::Tree {
                        subtrees.insert(e.oid.clone());
                    }
                }
                for e in g.ls_tree(&rf.root_tree).unwrap() {
                    let Some(path) = e.path_str() else {
                        non_utf8.push((repo.repo_id.clone(), rf.name.clone(), e.oid.clone()));
                        continue;
                    };
                    let content = matches!(
                        e.mode,
                        EntryMode::Regular | EntryMode::Executable | EntryMode::Symlink
                    )
                    .then(|| {
                        cache
                            .entry(e.oid.clone())
                            .or_insert_with(|| Arc::new(reader.read(&e.oid).unwrap().unwrap()))
                            .clone()
                    });
                    let searchable = content.as_ref().is_some_and(|c| {
                        SkipRules::LEGACY_D2
                            .classify(e.mode, c.len() as u64, path.as_bytes(), c)
                            .reason()
                            .is_none()
                    });
                    entries.push(Entry {
                        repo: repo.repo_id.clone(),
                        rf: rf.name.clone(),
                        path: path.to_string(),
                        mode: e.mode,
                        oid: e.oid.clone(),
                        content,
                        searchable,
                    });
                }
            }
        }
        Fixture {
            full: build(&m, &dir.path().join("full")),
            bob: build(&restrict(&m, bob_sees), &dir.path().join("bob")),
            entries,
            non_utf8,
            subtrees,
            _dir: dir,
        }
    })
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::fixed())
}

fn core(snap: &Arc<dyn IndexSnapshot>, vis: Arc<dyn Visibility>, budgets: Budgets) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        vis,
        clock(),
        CoreConfig {
            budgets,
            ..Default::default()
        },
    )
}

fn ref_sets(snap: &Arc<dyn IndexSnapshot>, budgets: Budgets) -> Core {
    let v = RefSetVisibility::from_rules(
        [
            ("bob", BOB),
            ("carol", CAROL),
            ("alice", &["fixtures/*"][..]),
        ],
        clock().now(),
    )
    .unwrap();
    core(snap, Arc::new(v), budgets)
}

fn all_visible(snap: &Arc<dyn IndexSnapshot>, budgets: Budgets) -> Core {
    core(snap, Arc::new(AllVisible::new(clock().now())), budgets)
}

fn call(core: &Core, who: &str, args: &Value) -> Value {
    match tools::call(
        core,
        &Principal::user(who),
        "where_else",
        args,
        CancelToken::new(),
    ) {
        Ok(o) => o.structured,
        Err(e) => e.to_json(),
    }
}

fn norm(mut v: Value) -> Value {
    if v.get("snapshot").is_some() {
        v["snapshot"] = json!("T");
    }
    v
}

type Row = (String, String, String);

fn rows(v: &Value) -> Vec<Row> {
    v["results"]["occurrences"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| {
            (
                r["repo"].as_str().unwrap().to_string(),
                r["ref"].as_str().unwrap().to_string(),
                r["path"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn is_blob_mode(m: EntryMode) -> bool {
    !matches!(m, EntryMode::Gitlink | EntryMode::Tree)
}

fn canonical(mut v: Vec<Row>) -> Vec<Row> {
    v.sort_by(|a, b| {
        (a.0.as_bytes(), a.1.as_bytes(), a.2.as_bytes()).cmp(&(
            b.0.as_bytes(),
            b.1.as_bytes(),
            b.2.as_bytes(),
        ))
    });
    v
}

/// Brute force: every visible blob entry with this id.
fn exact_truth(f: &Fixture, sees: fn(&str, &str) -> bool, oid: &str) -> Vec<Row> {
    canonical(
        f.entries
            .iter()
            .filter(|e| sees(&e.repo, &e.rf) && is_blob_mode(e.mode) && e.oid == oid)
            .map(|e| (e.repo.clone(), e.rf.clone(), e.path.clone()))
            .collect(),
    )
}

type Who = (&'static str, fn(&str, &str) -> bool);
const WHO: [Who; 3] = [
    ("alice", alice_sees),
    ("bob", bob_sees),
    ("carol", carol_sees),
];

// ------------------------------------------------------------------ exact

#[test]
fn exact_blob_and_file_targets_equal_a_tree_scan() {
    let f = fixture();
    let c = ref_sets(&f.full, Budgets::default());
    let ids: BTreeSet<&str> = f
        .entries
        .iter()
        .filter(|e| is_blob_mode(e.mode))
        .map(|e| e.oid.as_str())
        .collect();
    let mut shared = 0;
    for (who, sees) in WHO {
        for oid in &ids {
            let v = call(&c, who, &json!({"target": {"blob": oid}, "k": 10000}));
            let truth = exact_truth(f, sees, oid);
            assert_eq!(rows(&v), truth, "{who} {oid}: {v}");
            assert_eq!(v["complete"], true, "{v}");
            assert_eq!(v["results"]["occurrence_count"], truth.len());
            if truth.iter().map(|r| &r.0).collect::<BTreeSet<_>>().len() > 1 {
                shared += 1;
            }
            // Uppercase is the same id.
            let up = call(
                &c,
                who,
                &json!({"target": {"blob": oid.to_uppercase()}, "k": 10000}),
            );
            assert_eq!(norm(up), norm(v));
        }
        // Every visible file as a file target: its own blob, everywhere.
        for e in f
            .entries
            .iter()
            .filter(|e| sees(&e.repo, &e.rf) && is_blob_mode(e.mode))
        {
            let v = call(
                &c,
                who,
                &json!({"target": {"file": {"repo": e.repo, "ref": e.rf, "path": e.path}},
                        "k": 10000}),
            );
            assert_eq!(v["results"]["blob"], json!(e.oid), "{v}");
            assert_eq!(rows(&v), exact_truth(f, sees, &e.oid), "{who} {e:?}");
            let me = v["results"]["occurrences"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| {
                    r["ref"] == json!(e.rf)
                        && r["path"] == json!(e.path)
                        && r["repo"] == json!(e.repo)
                })
                .unwrap()
                .clone();
            assert_eq!(me["searchable"], json!(e.searchable), "{who} {e:?}: {me}");
            assert_eq!(me["match"], "exact");
        }
    }
    assert!(shared > 0, "a blob shared across repos must be exercised");
}

#[test]
fn ids_that_are_not_visible_blobs_answer_alike() {
    let f = fixture();
    let c = ref_sets(&f.full, Budgets::default());
    // A blob only bob's hidden refs hold.
    let visible: BTreeSet<&str> = f
        .entries
        .iter()
        .filter(|e| bob_sees(&e.repo, &e.rf))
        .map(|e| e.oid.as_str())
        .collect();
    let hidden: Vec<&Entry> = f
        .entries
        .iter()
        .filter(|e| e.mode == EntryMode::Regular && !visible.contains(e.oid.as_str()))
        .collect();
    assert!(!hidden.is_empty());
    let tree = f
        .full
        .refs()
        .iter()
        .map(|r| r.root_tree.clone())
        .next()
        .unwrap();
    let commit = f.full.refs()[0].commit.clone();
    for mode in [None, Some("near")] {
        for scope in [Value::Null, json!({"repos": ["fixtures/alpha"]})] {
            let ask = |id: &str| {
                let mut a = json!({"target": {"blob": id}});
                if let Some(m) = mode {
                    a["mode"] = json!(m);
                }
                if !scope.is_null() {
                    a["scope"] = scope.clone();
                }
                norm(call(&c, "bob", &a))
            };
            let random = ask("0123456789abcdef0123456789abcdef01234567");
            assert_eq!(random["complete"], true, "{random}");
            assert_eq!(random["results"]["occurrences"], json!([]));
            assert!(!f.subtrees.is_empty());
            // Subtree ids are listed as directories of visible refs: they
            // must still never match a blob target.
            for id in hidden
                .iter()
                .map(|e| e.oid.clone())
                .chain([tree.clone(), commit.clone(), "b".repeat(64)])
                .chain(f.subtrees.iter().cloned())
            {
                assert_eq!(ask(&id), random, "{id} {mode:?}");
            }
        }
    }
    // alice sees the hidden blob.
    let v = call(&c, "alice", &json!({"target": {"blob": hidden[0].oid}}));
    assert!(!rows(&v).is_empty());
}

// ---------------------------------------------------------------- snippet

/// Every line on which `needle` starts, overlapping occurrences included.
fn starts(hay: &[u8], needle: &[u8]) -> Vec<u64> {
    let mut out = BTreeSet::new();
    for i in 0..hay.len().saturating_sub(needle.len() - 1) {
        if hay[i..].starts_with(needle) {
            out.insert(hay[..i].iter().filter(|&&b| b == b'\n').count() as u64 + 1);
        }
    }
    out.into_iter().collect()
}

#[test]
fn snippets_equal_memmem_over_visible_searchable_blobs() {
    let f = fixture();
    let c = ref_sets(&f.full, Budgets::default());
    let mut snippets: BTreeSet<String> = BTreeSet::new();
    for e in f.entries.iter().filter(|e| e.searchable) {
        let Ok(s) = std::str::from_utf8(e.content.as_ref().unwrap()) else {
            continue;
        };
        let ls: Vec<&str> = s.split('\n').collect();
        if ls.len() > 3 {
            snippets.insert(ls[..2].join("\n"));
            snippets.insert(ls[1..4].join("\n"));
            // Crossing a line boundary mid-line.
            let mut mid = ls[1].len() / 2;
            while !ls[1].is_char_boundary(mid) {
                mid -= 1;
            }
            snippets.insert(format!("{}\n{}", &ls[1][mid..], ls[2]));
        }
    }
    snippets.retain(|s| !s.trim().is_empty());
    snippets.insert("\treturn c.base + path, nil\n}".into());
    snippets.insert("}\n".into());
    let mut multi = 0;
    for (who, sees) in WHO {
        for s in &snippets {
            let v = call(&c, who, &json!({"target": {"snippet": s}, "k": 10000}));
            let needle = s.strip_suffix('\n').unwrap_or(s).as_bytes();
            let mut truth: Vec<(String, String, String, u64)> = Vec::new();
            for e in f
                .entries
                .iter()
                .filter(|e| e.searchable && sees(&e.repo, &e.rf))
            {
                for l in starts(e.content.as_ref().unwrap(), needle) {
                    truth.push((e.repo.clone(), e.rf.clone(), e.path.clone(), l));
                }
            }
            truth.sort_by(|a, b| {
                (a.0.as_bytes(), a.1.as_bytes(), a.2.as_bytes(), a.3).cmp(&(
                    b.0.as_bytes(),
                    b.1.as_bytes(),
                    b.2.as_bytes(),
                    b.3,
                ))
            });
            let got: Vec<(String, String, String, u64)> = v["results"]["occurrences"]
                .as_array()
                .unwrap_or_else(|| panic!("{s:?}: {v}"))
                .iter()
                .map(|r| {
                    assert_eq!(r["match"], "exact");
                    (
                        r["repo"].as_str().unwrap().to_string(),
                        r["ref"].as_str().unwrap().to_string(),
                        r["path"].as_str().unwrap().to_string(),
                        r["line"].as_u64().unwrap(),
                    )
                })
                .collect();
            assert_eq!(got, truth, "{who} {s:?}");
            assert_eq!(v["complete"], true);
            if needle.contains(&b'\n') && !truth.is_empty() {
                multi += 1;
            }
        }
    }
    assert!(multi > 0);
}

// ------------------------------------------------------------------- near

#[derive(Debug, PartialEq, Eq)]
struct NearRow {
    repo: String,
    rf: String,
    path: String,
    exact: bool,
    matched: u64,
    of: u64,
}

fn near_rows(v: &Value) -> Vec<NearRow> {
    v["results"]["occurrences"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| NearRow {
            repo: r["repo"].as_str().unwrap().into(),
            rf: r["ref"].as_str().unwrap().into(),
            path: r["path"].as_str().unwrap().into(),
            exact: r["match"] == "exact",
            matched: r["matched"].as_u64().unwrap(),
            of: r["of"].as_u64().unwrap(),
        })
        .collect()
}

fn near_truth(f: &Fixture, sees: fn(&str, &str) -> bool, target: &Entry) -> Vec<NearRow> {
    let fps: BTreeSet<Vec<u8>> = near_fingerprints(target.content.as_ref().unwrap())
        .into_iter()
        .map(String::into_bytes)
        .collect();
    let of = fps.len() as u64;
    let t = near_threshold(fps.len()) as u64;
    let mut out = Vec::new();
    for e in f
        .entries
        .iter()
        .filter(|e| sees(&e.repo, &e.rf) && is_blob_mode(e.mode))
    {
        let exact = e.oid == target.oid;
        let matched = if exact {
            of
        } else if e.searchable {
            let held: BTreeSet<&[u8]> = lanternfish_core::split_lines(e.content.as_ref().unwrap())
                .map(|(_, l)| l.trim_ascii())
                .filter(|l| fps.contains(*l))
                .collect();
            held.len() as u64
        } else {
            0
        };
        if exact || matched >= t {
            out.push(NearRow {
                repo: e.repo.clone(),
                rf: e.rf.clone(),
                path: e.path.clone(),
                exact,
                matched,
                of,
            });
        }
    }
    out.sort_by(|a, b| {
        b.matched.cmp(&a.matched).then_with(|| {
            (a.repo.as_bytes(), a.rf.as_bytes(), a.path.as_bytes()).cmp(&(
                b.repo.as_bytes(),
                b.rf.as_bytes(),
                b.path.as_bytes(),
            ))
        })
    });
    out
}

#[test]
fn near_equals_a_brute_force_with_the_same_fingerprints() {
    let f = fixture();
    let c = ref_sets(&f.full, Budgets::default());
    let mut nontrivial = 0;
    for (who, sees) in WHO {
        for e in f
            .entries
            .iter()
            .filter(|e| e.searchable && sees(&e.repo, &e.rf))
        {
            let fps = near_fingerprints(e.content.as_ref().unwrap());
            let a = json!({"target": {"file": {"repo": e.repo, "ref": e.rf, "path": e.path}},
                           "mode": "near", "k": 10000});
            let v = call(&c, who, &a);
            if fps.len() < 4 {
                assert_eq!(v["error"]["code"], "invalid_argument", "{v}");
                continue;
            }
            let truth = near_truth(f, sees, e);
            assert_eq!(near_rows(&v), truth, "{who} {}@{}:{}", e.repo, e.rf, e.path);
            if truth.iter().any(|r| !r.exact) {
                nontrivial += 1;
            }
            // The blob target answers the same rows.
            let b = call(
                &c,
                who,
                &json!({"target": {"blob": e.oid}, "mode": "near", "k": 10000}),
            );
            assert_eq!(near_rows(&b), truth);
        }
    }
    assert!(
        nontrivial > 0,
        "some near (not exact) match must be exercised"
    );
}

#[test]
fn the_fork_http_client_is_near_only_when_visible() {
    let f = fixture();
    let c = ref_sets(&f.full, Budgets::default());
    let a = json!({"target": {"file": {"repo": "fixtures/alpha", "path": "src/http_client.go"}},
                   "mode": "near"});
    let alice = near_rows(&call(&c, "alice", &a));
    let fork = alice
        .iter()
        .find(|r| r.repo == "fixtures/alpha-fork" && r.rf == "refs/heads/main")
        .expect("alpha-fork's rewritten client is a near match");
    assert!(!fork.exact && fork.matched * 2 >= fork.of, "{fork:?}");
    assert!(
        alice
            .iter()
            .any(|r| r.repo == "fixtures/vendorer" && r.exact),
        "the vendored copy is exact"
    );
    // bob cannot see alpha-fork: no row of it, and his answer equals the one
    // on an index of only his refs.
    let bob = call(&c, "bob", &a);
    assert!(
        near_rows(&bob)
            .iter()
            .all(|r| r.repo != "fixtures/alpha-fork")
    );
    let r = all_visible(&f.bob, Budgets::default());
    assert_eq!(norm(bob), norm(call(&r, "bob", &a)));
    // The fork's own client as a near target: a hidden-only blob for bob,
    // answering like a random id.
    let fork_blob = f
        .entries
        .iter()
        .find(|e| {
            e.repo == "fixtures/alpha-fork"
                && e.rf == "refs/heads/main"
                && e.path == "src/http_client.go"
        })
        .unwrap()
        .oid
        .clone();
    let ask = |id: &str| {
        norm(call(
            &c,
            "bob",
            &json!({"target": {"blob": id}, "mode": "near"}),
        ))
    };
    assert_eq!(
        ask(&fork_blob),
        ask("0123456789abcdef0123456789abcdef01234567")
    );
    assert!(
        !near_rows(&call(
            &c,
            "alice",
            &json!({"target": {"blob": fork_blob}, "mode": "near"})
        ))
        .is_empty()
    );
}

// ------------------------------------------------------- restricted oracle

#[test]
fn restricted_oracle_bob() {
    let f = fixture();
    let mut targets: Vec<Value> = Vec::new();
    let ids: BTreeSet<&str> = f.entries.iter().map(|e| e.oid.as_str()).collect();
    for id in ids {
        targets.push(json!({"blob": id}));
    }
    for e in f.entries.iter().step_by(3) {
        targets.push(json!({"file": {"repo": e.repo, "ref": e.rf, "path": e.path}}));
        if let Some(Ok(s)) = e.content.as_ref().map(|c| std::str::from_utf8(c)) {
            if let Some(l) = s.lines().find(|l| l.trim().len() >= 12) {
                targets.push(json!({"snippet": l}));
            }
        }
    }
    let budgets = [
        Budgets::default(),
        Budgets {
            verify_bytes_batch: 600,
            listing_entries: 30,
            response_bytes: 1 << 10,
            ..Budgets::default()
        },
    ];
    let mut cuts = 0;
    for b in budgets {
        let a = ref_sets(&f.full, b);
        let r = all_visible(&f.bob, b);
        for t in &targets {
            for mode in [None, Some("near")] {
                if mode.is_some() && t.get("snippet").is_some() {
                    continue;
                }
                for extra in [
                    json!({}),
                    json!({"refs": ["main"], "k": 1}),
                    json!({"scope": {"repos": ["fixtures/vendorer", "fixtures/alpha"], "path": "src/**"}}),
                ] {
                    let mut x = json!({"target": t});
                    if let Some(m) = mode {
                        x["mode"] = json!(m);
                    }
                    for (k, v) in extra.as_object().unwrap() {
                        x[k] = v.clone();
                    }
                    let va = norm(call(&a, "bob", &x));
                    let vr = norm(call(&r, "bob", &x));
                    assert_eq!(va, vr, "{b:?} {x}");
                    if va["truncation_reason"]["kind"] == "budget" {
                        cuts += 1;
                    }
                }
            }
        }
    }
    assert!(cuts > 0, "the small budgets must cut");
}

// ------------------------------------------------------- budgets, errors

#[test]
fn listing_and_verification_budgets_are_reported() {
    let f = fixture();
    let tight = all_visible(
        &f.full,
        Budgets {
            listing_entries: 1,
            verify_bytes_batch: 1,
            ..Budgets::default()
        },
    );
    let e = &f.entries[0];
    let v = call(&tight, "alice", &json!({"target": {"blob": e.oid}}));
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(v["truncation_reason"]["kind"], "budget");
    let budget_refs = v["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "budget")
        .count();
    assert!(budget_refs > 0, "{v}");
    let s = call(
        &tight,
        "alice",
        &json!({"target": {"snippet": "package main"}}),
    );
    assert_eq!(s["complete"], false, "{s}");
    assert_eq!(s["truncation_reason"]["kind"], "budget");
    // k_limit.
    let full = all_visible(&f.full, Budgets::default());
    let all = call(
        &full,
        "alice",
        &json!({"target": {"snippet": "package main"}}),
    );
    let one = call(
        &full,
        "alice",
        &json!({"target": {"snippet": "package main"}, "k": 1}),
    );
    assert!(all["results"]["occurrence_count"].as_u64().unwrap() > 1);
    assert_eq!(one["truncation_reason"]["kind"], "k_limit");
    assert_eq!(one["complete"], false);
    assert_eq!(
        one["results"]["occurrences"][0],
        all["results"]["occurrences"][0]
    );
    assert_eq!(
        one["results"]["occurrence_count"],
        all["results"]["occurrence_count"]
    );
}

#[test]
fn argument_errors() {
    let f = fixture();
    let c = all_visible(&f.full, Budgets::default());
    let code = |a: Value| call(&c, "alice", &a)["error"]["code"].clone();
    for (a, want) in [
        (json!({"target": "x"}), "invalid_argument"),
        (json!({"target": {}}), "invalid_argument"),
        (
            json!({"target": {"snippet": "x", "blob": "a"}}),
            "invalid_argument",
        ),
        (
            json!({"target": {"snippet": "x"}, "mode": "exact"}),
            "invalid_argument",
        ),
        (json!({"target": {"snippet": " \n\t"}}), "invalid_argument"),
        (json!({"target": {"snippet": ""}}), "invalid_argument"),
        (
            json!({"target": {"snippet": "x".repeat(5000)}}),
            "invalid_argument",
        ),
        (
            json!({"target": {"snippet": "x\n".repeat(70)}}),
            "invalid_argument",
        ),
        (json!({"target": {"blob": "abc123"}}), "invalid_argument"),
        (
            json!({"target": {"blob": "z".repeat(40)}}),
            "invalid_argument",
        ),
        (
            json!({"target": {"blob": "a".repeat(40)}, "k": 0}),
            "invalid_argument",
        ),
        (
            json!({"target": {"file": {"repo": "fixtures/alpha", "path": "src"}}}),
            "not_a_file",
        ),
        (
            json!({"target": {"file": {"repo": "fixtures/alpha", "path": "nope.go"}}}),
            "unknown_path",
        ),
        (
            json!({"target": {"file": {"repo": "fixtures/nope", "path": "a"}}}),
            "unknown_repo",
        ),
        (
            json!({"target": {"file": {"repo": "fixtures/alpha", "path": "../x"}}}),
            "invalid_path",
        ),
    ] {
        assert_eq!(code(a.clone()), want, "{a}");
    }
    // Near on a path-only file is not_text; on a file with too little
    // distinctive text, invalid_argument.
    let po = f
        .entries
        .iter()
        .find(|e| is_blob_mode(e.mode) && !e.searchable)
        .expect("a path-only file");
    let v = call(
        &c,
        "alice",
        &json!({"target": {"file": {"repo": po.repo, "ref": po.rf, "path": po.path}}, "mode": "near"}),
    );
    assert_eq!(v["error"]["code"], "not_text", "{v}");
    let small = f
        .entries
        .iter()
        .find(|e| e.searchable && near_fingerprints(e.content.as_ref().unwrap()).len() < 4)
        .expect("a file with few fingerprints");
    let v = call(
        &c,
        "alice",
        &json!({"target": {"file": {"repo": small.repo, "ref": small.rf, "path": small.path}}, "mode": "near"}),
    );
    assert_eq!(v["error"]["code"], "invalid_argument", "{v}");
    // The exact answer for a path-only file still lists it.
    let v = call(
        &c,
        "alice",
        &json!({"target": {"file": {"repo": po.repo, "ref": po.rf, "path": po.path}}}),
    );
    assert!(rows(&v).contains(&(po.repo.clone(), po.rf.clone(), po.path.clone())));
}

#[test]
fn concise_text_names_every_row() {
    let f = fixture();
    let c = all_visible(&f.full, Budgets::default());
    let out = tools::call(
        &c,
        &Principal::user("alice"),
        "where_else",
        &json!({"target": {"file": {"repo": "fixtures/alpha", "path": "src/http_client.go"}}, "mode": "near"}),
        CancelToken::new(),
    )
    .unwrap();
    for r in out.structured["results"]["occurrences"].as_array().unwrap() {
        let id = format!(
            "{}@{}:{} {}",
            r["repo"].as_str().unwrap(),
            r["ref"].as_str().unwrap(),
            r["path"].as_str().unwrap(),
            r["match"].as_str().unwrap()
        );
        assert!(out.text.contains(&id), "{id}\n{}", out.text);
    }
}

/// A blob at a path that is not UTF-8 cannot be named: it is counted in a
/// `non_utf8_path` skip and the answer is incomplete, never short.
#[test]
fn unnameable_occurrences_are_counted() {
    let f = fixture();
    let c = all_visible(&f.full, Budgets::default());
    assert!(!f.non_utf8.is_empty(), "the fixtures have a non-UTF-8 path");
    for (repo, rf, oid) in &f.non_utf8 {
        let v = call(&c, "alice", &json!({"target": {"blob": oid}}));
        assert_eq!(v["complete"], false, "{v}");
        let s: Vec<&Value> = v["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["reason"] == "non_utf8_path")
            .collect();
        assert!(
            s.iter()
                .any(|s| s["scope"]["repo"] == json!(repo) && s["scope"]["ref"] == json!(rf)),
            "{v}"
        );
        assert_eq!(
            rows(&v),
            exact_truth(f, alice_sees, oid),
            "named occurrences are still listed"
        );
    }
}

/// `(repo, ref, count)` of every `non_utf8_path` entry of an answer.
fn non_utf8_entries(v: &Value) -> Vec<(String, String, u64)> {
    non_utf8::entries(&v["skipped"])
}

/// R107 (audit A1): a snippet whose only occurrence is in a file at a
/// non-UTF-8 path (`fixtures/edge`'s `bad-\xff.txt`) is disclosed, never a
/// complete "nowhere"; a snippet not in that file adds no entry.
#[test]
fn a_snippet_in_a_non_utf8_path_file_is_never_a_silent_miss() {
    let f = fixture();
    let c = all_visible(&f.full, Budgets::default());
    let v = call(&c, "alice", &json!({"target": {"snippet": non_utf8::LINE}}));
    assert_eq!(rows(&v), Vec::<Row>::new(), "{v}");
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(non_utf8_entries(&v), non_utf8::want(true), "{v}");
    let v = call(
        &c,
        "alice",
        &json!({"target": {"snippet": "func healthHandler"}}),
    );
    assert_eq!(non_utf8_entries(&v), non_utf8::want(false), "{v}");
}

/// Run git in `dir` with `stdin`, returning stdout bytes.
fn git_io(dir: &Path, args: &[&str], stdin: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut child = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.test")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.test")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    out.stdout
}

/// Add a file at the raw (non-UTF-8) path `name` to `branch` of the bare
/// mirror of `repo` in `m` (APFS refuses such names in a work tree), and
/// point the manifest at the new commit.
fn add_raw_file(m: &mut Manifest, repo: &str, branch: &str, name: &[u8], body: &[u8]) {
    let r = m.repos.iter_mut().find(|r| r.repo_id == repo).unwrap();
    let mirror = r.mirror_path.clone();
    let full = format!("refs/heads/{branch}");
    let trim = |b: Vec<u8>| String::from_utf8(b).unwrap().trim().to_string();
    let blob = trim(git_io(&mirror, &["hash-object", "-w", "--stdin"], body));
    let mut entries = git_io(&mirror, &["ls-tree", "-z", &full], b"");
    entries.extend_from_slice(format!("100644 blob {blob}\t").as_bytes());
    entries.extend_from_slice(name);
    entries.push(0);
    let tree = trim(git_io(&mirror, &["mktree", "-z"], &entries));
    let parent = trim(git_io(&mirror, &["rev-parse", &full], b""));
    let commit = trim(git_io(
        &mirror,
        &["commit-tree", &tree, "-p", &parent, "-m", "raw path"],
        b"",
    ));
    git_io(&mirror, &["update-ref", &full, &commit], b"");
    let rf = r.refs.iter_mut().find(|x| x.name == full).unwrap();
    rf.commit = commit;
    rf.root_tree = tree;
}

/// R107 (audit A1): near mode discloses a near copy in a file at a
/// non-UTF-8 path, judged by the same fingerprint threshold (a file there
/// holding one fingerprint is not counted).
#[test]
fn a_near_copy_in_a_non_utf8_path_file_is_never_a_silent_miss() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let lines: Vec<String> = (0..8)
        .map(|i| format!("let alpha_value_number_{i:02} = compute({i});"))
        .collect();
    let target = lines.join("\n") + "\n";
    let mut m = corpus::make_corpus(
        &dir.path().join("mirrors"),
        "near",
        vec![(
            "h/acme/w",
            "main",
            vec![
                ("main", vec![("a.txt", target.clone())]),
                ("dev", vec![("a.txt", target.clone())]),
            ],
        )],
    );
    // main: a near copy (not the same blob, so exact mode cannot see it).
    let copy = format!("{target}// one more line\n");
    add_raw_file(
        &mut m,
        "h/acme/w",
        "main",
        b"copy-\xff.txt",
        copy.as_bytes(),
    );
    // dev: one fingerprint only, under the threshold.
    let one = format!("{}\n", lines[0]);
    add_raw_file(&mut m, "h/acme/w", "dev", b"one-\xfe.txt", one.as_bytes());
    let snap = build(&m, &dir.path().join("idx"));
    let c = all_visible(&snap, Budgets::default());
    let v = call(
        &c,
        "alice",
        &json!({"target": {"file": {"repo": "h/acme/w", "path": "a.txt"}}, "mode": "near"}),
    );
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(
        non_utf8_entries(&v),
        vec![("h/acme/w".to_string(), "refs/heads/main".to_string(), 1)],
        "{v}"
    );
    // Both named copies of a.txt are still listed.
    assert_eq!(rows(&v).len(), 2, "{v}");
}

/// R107 on R114 stage B: the non-UTF-8 listing is gated on the stored
/// per-ref count, so a file at a non-UTF-8 path that an **update** adds
/// must raise that count in the overlay generation, and a path-less answer
/// over it discloses the match.
#[test]
fn a_non_utf8_file_added_by_an_update_is_disclosed() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let base = corpus::make_corpus(
        &dir.path().join("mirrors"),
        "upd",
        vec![(
            "h/acme/u",
            "main",
            vec![("main", vec![("a.txt", "plain text\n".to_string())])],
        )],
    );
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    let mut e = SpikeEngine::legacy_d2();
    e.index(&base, &idx).unwrap();
    let mut m = base.clone();
    add_raw_file(
        &mut m,
        "h/acme/u",
        "main",
        b"new-\xff.txt",
        b"UPDATE_ADDED_MARKER here\n",
    );
    e.update(&m, &idx).unwrap();
    let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
    let c = all_visible(&snap, Budgets::default());
    let v = call(
        &c,
        "alice",
        &json!({"target": {"snippet": "UPDATE_ADDED_MARKER here\n"}}),
    );
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(
        non_utf8_entries(&v),
        vec![("h/acme/u".to_string(), "refs/heads/main".to_string(), 1)],
        "{v}"
    );
}

// ------------------------------------------------- more than one cut

/// Budgets that stop the snippet search part way, or let it finish.
fn stops() -> Vec<Budgets> {
    (0..12)
        .map(|i| Budgets {
            verify_bytes_batch: 60 << i,
            ..Budgets::default()
        })
        .collect()
}

fn also(v: &Value) -> Vec<&str> {
    v["truncation_reason"]["also"]
        .as_array()
        .map_or(Vec::new(), |a| {
            assert!(!a.is_empty(), "absent, never empty: {v}");
            a.iter().map(|x| x.as_str().unwrap()).collect()
        })
}

/// A budget cut, then `k` or the response size: the second cut is named
/// too, and only when it dropped a row.
#[test]
fn every_cut_is_named_next_to_a_budget_cut() {
    let f = fixture();
    let (mut with_k, mut with_cap, mut with_both, mut alone) = (0, 0, 0, 0);
    for b in stops() {
        for response_bytes in [200, 700, 256 << 10] {
            let c = all_visible(
                &f.full,
                Budgets {
                    response_bytes,
                    ..b
                },
            );
            for k in [1, 3, 1000] {
                let v = call(
                    &c,
                    "alice",
                    &json!({"target": {"snippet": "package main"}, "k": k}),
                );
                let found = v["results"]["occurrence_count"].as_u64().unwrap() as usize;
                let shown = rows(&v).len();
                let k_cut = found > k;
                let cap_cut = shown < found.min(k);
                let kind = v["truncation_reason"]["kind"].as_str();
                let mut want = Vec::new();
                if k_cut {
                    want.push("k_limit");
                }
                if cap_cut {
                    want.push("cap");
                }
                want.retain(|w| Some(*w) != kind);
                assert_eq!(also(&v), want, "{v}");
                if kind == Some("budget") {
                    match (k_cut, cap_cut) {
                        (true, true) => with_both += 1,
                        (true, false) => with_k += 1,
                        (false, true) => with_cap += 1,
                        (false, false) => alone += 1,
                    }
                    assert_eq!(v["complete"], false);
                }
            }
        }
    }
    assert!(
        with_k > 0 && with_cap > 0 && with_both > 0 && alone > 0,
        "{with_k} {with_cap} {with_both} {alone}"
    );
}

/// `k` cut, then the response size: the first is still named, and the
/// text says both.
#[test]
fn a_cap_cut_does_not_hide_the_k_cut() {
    let f = fixture();
    let c = all_visible(
        &f.full,
        Budgets {
            response_bytes: 200,
            ..Budgets::default()
        },
    );
    let a = json!({"target": {"snippet": "package main"}, "k": 2});
    let v = call(&c, "alice", &a);
    assert!(rows(&v).len() < 2, "{v}");
    assert_eq!(v["truncation_reason"]["kind"], "cap", "{v}");
    assert_eq!(also(&v), ["k_limit"], "{v}");
    // A lower `k` shows no more: the hint does not say to.
    let hint = v["truncation_reason"]["hint"].as_str().unwrap();
    assert!(!hint.contains("k,") && hint.contains("narrow"), "{hint}");
    let one = call(
        &c,
        "alice",
        &json!({"target": {"snippet": "package main"}, "k": 1000}),
    );
    assert!(also(&one).is_empty(), "{one}");
    let hint = one["truncation_reason"]["hint"].as_str().unwrap();
    assert!(hint.contains("lower k"), "{hint}");
    let text = tools::call(
        &c,
        &Principal::user("alice"),
        "where_else",
        &a,
        CancelToken::new(),
    )
    .unwrap()
    .text;
    assert!(text.contains("complete: false (cap + k_limit: "), "{text}");
}

/// Hidden equals absent with two cuts at once: bob, who cannot see
/// `alpha-fork` and `alpha@feature-x`, gets byte for byte the answer of a
/// server that does not have them, under a budget cut and a `k` cut, a
/// `k` cut alone, and at the `k` where only hidden rows would be cut.
#[test]
fn two_cuts_at_once_say_nothing_of_a_hidden_ref() {
    let f = fixture();
    let (mut both, mut hidden_would_cut) = (0, 0);
    for b in stops() {
        for response_bytes in [700, 256 << 10] {
            let b = Budgets {
                response_bytes,
                ..b
            };
            let (a, r) = (ref_sets(&f.full, b), all_visible(&f.bob, b));
            let open = all_visible(&f.full, b);
            for k in 1..=12 {
                let x = json!({"target": {"snippet": "package main"}, "k": k});
                let va = norm(call(&a, "bob", &x));
                assert_eq!(va, norm(call(&r, "bob", &x)), "{b:?} {x}");
                if va["truncation_reason"]["kind"] == "budget" && also(&va).contains(&"k_limit") {
                    both += 1;
                }
                // The hidden rows are ones that would change the cuts.
                let all = call(&open, "alice", &x);
                hidden_would_cut +=
                    usize::from(all["truncation_reason"] != va["truncation_reason"]);
            }
        }
    }
    assert!(both > 0, "no answer had both cuts");
    assert!(hidden_would_cut > 0, "the hidden refs never mattered");
}
