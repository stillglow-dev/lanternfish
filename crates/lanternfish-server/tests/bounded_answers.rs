//! What a call holds in memory is bounded, and so an answer can be cut.
//! Then, over random repositories and calls:
//!
//! - **Hidden equals absent.** With budgets that cut almost anywhere, a
//!   caller with hidden refs gets, byte for byte, what an index without
//!   those refs answers: where a cut falls, and every count, depend on
//!   what the caller sees alone.
//! - **Never short in silence.** A cut answer is the start of the whole
//!   one, says `complete: false`, and names each ref it left files out of.
//! - **The time budget holds inside one file's places** too, of which there
//!   can be very many.
//! - **Counting is not cut** by the room for results: `repo_counts` and
//!   `search_sets` hold none.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/raw_repo.rs"]
mod raw_repo;
#[path = "support/world.rs"]
mod world;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use corpus::{build_graph, build_index};
use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry, SkipRules};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig, RunOpts};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::rank::{Profile, ProfileSetting, RankConfig, RankOpts};
use lanternfish_server::search_code::{SearchCodeArgs, compile};
use lanternfish_server::snapshot::{IndexSnapshot, RepoInfo, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::trees::{MirrorTrees, TreeItem, TreeListing, TreeSource};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use raw_repo::Repo;
use serde_json::{Value, json};
use world::{WORDS, without, world};

struct Side {
    snap: Arc<dyn IndexSnapshot>,
    graph: PathBuf,
}

impl Side {
    fn new(m: &Manifest, dir: &Path, name: &str) -> Side {
        Side {
            snap: build_index(m, &dir.join(name)),
            graph: build_graph(m, &dir.join(format!("{name}.db"))),
        }
    }

    /// The answer to the user `u`, who sees all but `hidden`.
    fn ask(&self, budgets: Budgets, hidden: &[(String, String)], call: &Call) -> Value {
        self.ask_until(budgets, hidden, call, CancelToken::new())
    }

    fn ask_until(
        &self,
        budgets: Budgets,
        hidden: &[(String, String)],
        call: &Call,
        stop: CancelToken,
    ) -> Value {
        let core = self.core(budgets, hidden, call.tool);
        let user = Principal::user("u");
        let mut v = match tools::call(&core, &user, call.tool, &call.args, stop) {
            Ok(o) => json!({"ok": o.structured, "text": o.text}),
            Err(e) => json!({"err": e.to_json()}),
        };
        without_tokens(&mut v);
        v
    }

    /// A server with the arm that has `tool`.
    fn core(&self, budgets: Budgets, hidden: &[(String, String)], tool: &str) -> Core {
        let rules: Vec<String> = ["h0/*".to_owned(), "h1/*".to_owned()]
            .into_iter()
            .chain(hidden.iter().map(|(r, n)| format!("!{r}@{n}")))
            .collect();
        let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
        let now = ManualClock::fixed().now();
        let db = || Some(DepsDb::open(&self.graph).unwrap());
        let toolset = match tool {
            "lf_deps_dependents" => Toolset::new(Arm::Deps1Union, db()),
            "search_sets" | "verify_claims" => Toolset::new(Arm::Full, db()),
            _ => Toolset::new(Arm::Default, None).and_then(|t| t.with_nav(true)),
        };
        Core::with_config(
            Arc::new(StaticSource::new(self.snap.clone())),
            Arc::new(RefSetVisibility::from_rules([("u", &rules[..])], now).unwrap()),
            Arc::new(ManualClock::fixed()),
            CoreConfig {
                toolset: toolset.unwrap(),
                budgets,
                // `auto` tells who sees every ref.
                rank: RankConfig {
                    profile: ProfileSetting::Strict,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    }
}

/// Snapshot tokens and cursors are random.
fn without_tokens(v: &mut Value) {
    match v {
        Value::Array(a) => a.iter_mut().for_each(without_tokens),
        Value::Object(o) => o.values_mut().for_each(without_tokens),
        Value::String(s) => {
            while let Some(at) = s.find("lfs1.").or_else(|| s.find("lfc1.")) {
                let token = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
                let len = s[at..].find(|c| !token(c)).unwrap_or(s.len() - at);
                s.replace_range(at..at + len, "token");
            }
        }
        _ => {}
    }
}

/// Where `a` and `b` part.
fn parting(a: &Value, b: &Value) -> String {
    let (a, b) = (a.to_string(), b.to_string());
    let at = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    let near = |s: &str| {
        let part = &s.as_bytes()[at.saturating_sub(200)..(at + 300).min(s.len())];
        String::from_utf8_lossy(part).into_owned()
    };
    format!("\n  {}\n  {}", near(&a), near(&b))
}

#[derive(Debug)]
struct Call {
    tool: &'static str,
    args: Value,
}

fn pick<T: Clone>(rng: &mut ChaCha8Rng, of: &[T]) -> T {
    of[rng.random_range(0..of.len())].clone()
}

fn refs(rng: &mut ChaCha8Rng) -> Value {
    json!([pick(rng, &["refs/**", "refs/**", "refs/heads/**"])])
}

fn call(rng: &mut ChaCha8Rng, m: &Manifest) -> Call {
    let word = pick(rng, &WORDS);
    let repo = pick(rng, &m.repos);
    let k = pick(rng, &[json!(1), json!(3), json!(10), json!(null)]);
    match rng.random_range(0..12) {
        0..=3 => {
            let mut args = json!({"query": word, "refs": refs(rng), "k": k,
                "mode": pick(rng, &["matches", "files", "repo_counts"])});
            if args["mode"] == "repo_counts" {
                args["k"] = json!(null);
            } else if rng.random_bool(0.3) {
                args["order"] = json!("rank");
            } else if rng.random_bool(0.3) {
                args["per_repo_limit"] = json!(rng.random_range(1..4));
            }
            if rng.random_bool(0.2) {
                args["scope"] = json!({"path": pick(rng, &["src/**", "**/*.go"])});
            }
            Call {
                tool: "search_code",
                args,
            }
        }
        4 | 5 => {
            let file = json!({"file": {"repo": repo.repo_id, "ref": repo.refs[0].name,
                "path": "id.txt"}});
            let mut args = json!({"target": pick(rng, &[file, json!({"snippet": word})]),
                "refs": refs(rng), "k": rng.random_range(1..20)});
            if args["target"].get("file").is_some() && rng.random_bool(0.5) {
                args["mode"] = json!("near");
            }
            Call {
                tool: "where_else",
                args,
            }
        }
        6 => Call {
            tool: "search_sets",
            args: json!({"terms": {"A": {"query": word}, "B": {"path": "**/pom.xml"}},
                "expr": pick(rng, &["A AND B", "A AND NOT B", "NOT A"]), "refs": refs(rng)}),
        },
        7 => Call {
            tool: "verify_claims",
            args: json!({"claims": [
                {"repo": repo.repo_id, "kind": "contains", "subject": {"query": word}},
                {"repo": repo.repo_id, "kind": "vendors", "subject": {"snippet": word}},
            ]}),
        },
        8 | 9 => Call {
            tool: pick(rng, &["lf_nav_definitions", "lf_nav_references"]),
            args: json!({"symbol": word, "scope": "scope", "refs": refs(rng)}),
        },
        10 => Call {
            tool: "lf_deps_dependents",
            args: json!({"coordinate": format!("maven:org.a:lib{}", rng.random_range(0..3))}),
        },
        _ => Call {
            tool: "glob",
            args: json!({"pattern": pick(rng, &["**", "**/*.go"]), "refs": refs(rng), "k": 200}),
        },
    }
}

/// Budgets that cut, each a little or a lot.
fn tight(rng: &mut ChaCha8Rng) -> Budgets {
    let mut b = Budgets::default().without_wall_time();
    if rng.random_bool(0.7) {
        b.held_bytes = rng.random_range(1..12_000);
    }
    if rng.random_bool(0.3) {
        // The part of the room that is shared: nobody else is here.
        b.held_free_bytes = rng.random_range(1..4_000);
        b.held_shared_bytes = rng.random_range(1..16_000);
    }
    if rng.random_bool(0.5) {
        b.counted_places = rng.random_range(0..60);
    }
    if rng.random_bool(0.3) {
        b.verify_bytes_interactive = rng.random_range(1..800);
        b.verify_bytes_batch = rng.random_range(1..800);
    }
    if rng.random_bool(0.3) {
        b.listing_entries = rng.random_range(1..80);
    }
    b
}

#[test]
fn where_an_answer_is_cut_does_not_depend_on_what_is_hidden() {
    let mut cut: BTreeMap<&str, usize> = BTreeMap::new();
    for seed in 0..6 {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let dir = tempfile::tempdir().unwrap();
        let m = world(&mut rng, dir.path());
        // Whole repositories, and refs other than the default one, which a
        // manifest cannot do without.
        let mut hidden: Vec<(String, String)> = Vec::new();
        for r in &m.repos[1..] {
            let whole = rng.random_bool(0.3);
            for f in &r.refs {
                if whole || (f.name != r.default_branch && rng.random_bool(0.4)) {
                    hidden.push((r.repo_id.clone(), f.name.clone()));
                }
            }
        }
        assert!(!hidden.is_empty());
        let seen = without(&m, &hidden);
        let full = Side::new(&m, dir.path(), "full");
        let absent = Side::new(&seen, dir.path(), "absent");
        for i in 0..150 {
            let budgets = tight(&mut rng);
            let call = call(&mut rng, &seen);
            let got = full.ask(budgets, &hidden, &call);
            let want = absent.ask(budgets, &[], &call);
            assert!(
                got == want,
                "seed {seed}, call {i}: {call:?} {budgets:?}{}",
                parting(&got, &want)
            );
            if got["ok"].to_string().contains("\"budget\"") {
                *cut.entry(call.tool).or_default() += 1;
            }
        }
    }
    // The test is about cuts: every kind of call was cut now and then.
    assert_eq!(cut.len(), 8, "{cut:?}");
    assert!(cut.values().all(|n| *n >= 2), "{cut:?}");
}

/// A navigation answer that is cut twice, in the search and among the files
/// it found, does not make a number of a count it does not have.
#[test]
fn an_unknown_count_stays_unknown() {
    let entries = |v: &Value| -> BTreeMap<String, Option<u64>> {
        let all = v["ok"]["skipped"].as_array().unwrap().iter();
        all.filter(|e| e["reason"] == "budget")
            .map(|e| (e["scope"].to_string(), e["count"].as_u64()))
            .collect()
    };
    let g = Repo::new();
    let b = g.blob("func needle() {}\n");
    let files: Vec<(String, String)> = (0..9).map(|i| (format!("f{i}.go"), b.clone())).collect();
    let side = of_trees(&g, &[g.tree(&files)]);
    let call = Call {
        tool: "lf_nav_references",
        args: json!({"symbol": "needle"}),
    };
    // Room for some of the files, and no look at how many are left.
    let budgets = Budgets {
        held_bytes: 1_500,
        counted_places: 0,
        ..Budgets::default().without_wall_time()
    };
    let once = side.ask(budgets, &[], &call);
    let found = once["ok"]["results"]["coverage"]["files"].as_u64();
    assert!(found > Some(1) && found < Some(9), "{once}");
    assert_eq!(entries(&once).into_values().collect::<Vec<_>>(), [None]);
    let budgets = Budgets {
        nav_occurrences: 1,
        ..budgets
    };
    let twice = side.ask(budgets, &[], &call);
    assert_eq!(twice["ok"]["results"]["coverage"]["files"], 1, "{twice}");
    assert_eq!(entries(&twice), entries(&once), "{twice}");
}

type Row = (String, String, String);

fn rows(v: &Value) -> Vec<Row> {
    let s = |v: &Value| v.as_str().unwrap().to_owned();
    let mut rows: Vec<Row> = v["ok"]["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| (s(&r["repo"]), s(&r["ref"]), s(&r["path"])))
        .collect();
    rows.dedup();
    rows
}

/// The `budget` entries: the count of each ref.
fn left_out(v: &Value) -> BTreeMap<(String, String), Option<u64>> {
    let s = |v: &Value| v.as_str().unwrap().to_owned();
    v["ok"]["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["reason"] == "budget")
        .map(|e| {
            let at = &e["scope"];
            ((s(&at["repo"]), s(&at["ref"])), e["count"].as_u64())
        })
        .collect()
}

#[test]
fn a_cut_answer_is_the_start_of_the_whole_one_and_counts_the_rest() {
    let (mut cuts, mut uncounted) = (0, 0);
    for seed in 100..104 {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let dir = tempfile::tempdir().unwrap();
        let m = world(&mut rng, dir.path());
        let side = Side::new(&m, dir.path(), "idx");
        let plain = Budgets {
            response_bytes: 64 << 20,
            ..Budgets::default().without_wall_time()
        };
        for i in 0..80 {
            let order = pick(&mut rng, &["canonical", "rank"]);
            let mut args = json!({"query": pick(&mut rng, &WORDS), "refs": ["refs/**"],
                "k": null, "mode": "files", "order": order});
            let k = rng.random_bool(0.3).then(|| rng.random_range(1..12));
            args["k"] = json!(k);
            let budgets = Budgets {
                held_bytes: rng.random_range(1..12_000),
                counted_places: pick(&mut rng, &[u64::MAX, u64::MAX, 5]),
                ..plain
            };
            let call = Call {
                tool: "search_code",
                args,
            };
            let at = format!("seed {seed}, call {i}: {call:?} {budgets:?}");
            let (whole, got) = (side.ask(plain, &[], &call), side.ask(budgets, &[], &call));
            if got == whole {
                continue;
            }
            cuts += 1;
            let (all, some) = (rows(&whole), rows(&got));
            assert!(!some.is_empty(), "{at}");
            assert_eq!(some[..], all[..some.len()], "{at}");
            assert_eq!(got["ok"]["complete"], json!(false), "{at}");
            assert_eq!(got["ok"]["truncation_reason"]["kind"], "budget", "{at}");
            // Every ref with a file left out has its entry. A count is of
            // what was not looked into too, so never too small.
            let left = left_out(&got);
            let mut missing: BTreeMap<(String, String), u64> = BTreeMap::new();
            for (repo, rf, _) in all[some.len()..].iter().cloned() {
                *missing.entry((repo, rf)).or_default() += 1;
            }
            assert!(missing.keys().all(|r| left.contains_key(r)), "{at}: {got}");
            for (r, n) in &left {
                match n {
                    None => uncounted += 1,
                    Some(n) => {
                        let least = missing.get(r).copied().unwrap_or(0);
                        assert!(*n >= least, "{at}: {r:?} {got}");
                    }
                }
            }

            // Whatever the order, the same files, and only in the scope.
            let of = |order: &str, scope: Value| {
                let args = json!({"query": call.args["query"], "refs": ["refs/**"], "k": null,
                    "mode": "files", "order": order, "scope": scope});
                let call = Call {
                    tool: "search_code",
                    args,
                };
                rows(&side.ask(plain, &[], &call))
                    .into_iter()
                    .collect::<BTreeSet<Row>>()
            };
            let mut within = of("canonical", json!({}));
            within.retain(|r| r.2.starts_with("src/"));
            for order in ["canonical", "rank"] {
                assert_eq!(of(order, json!({"path": "src/**"})), within, "{at} {order}");
            }

            // Counts hold no files.
            let counts = Call {
                tool: "search_code",
                args: json!({"query": call.args["query"], "refs": ["refs/**"],
                    "mode": "repo_counts"}),
            };
            assert_eq!(
                side.ask(plain, &[], &counts),
                side.ask(budgets, &[], &counts),
                "{at}"
            );
        }
    }
    assert!(cuts > 60 && uncounted > 10, "{cuts} cut, {uncounted}");
}

/// A branch that came with an update is stored as what it changes in the
/// default branch, which the caller may not see. A cut names the branches
/// that have files left, whatever the default branch holds.
#[test]
fn a_cut_does_not_tell_what_a_hidden_default_branch_holds() {
    let world = |same: bool| {
        let g = Repo::new();
        let hit = g.blob("needle\n");
        let other = g.blob("something else\n");
        let list = |names: &[&str], blob: &str| -> Vec<(String, String)> {
            let of = |n: &&str| (n.to_string(), blob.to_owned());
            names.iter().map(of).collect()
        };
        let many = ["a", "b", "c", "d", "e", "f"];
        let mut hidden = list(&many, &other);
        hidden.push(("x".into(), if same { &hit } else { &other }.clone()));
        let repo = |id: &str, refs: &[(&str, &str)]| RepoEntry {
            repo_id: id.into(),
            host: "h0".into(),
            clone_url: format!("https://h0.invalid/{id}.git"),
            mirror_path: g.git_dir.clone(),
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs: refs
                .iter()
                .enumerate()
                .map(|(n, (name, root))| RefEntry {
                    name: format!("refs/heads/{name}"),
                    commit: g.commit(root, &[], raw_repo::PLAIN, "c\n", n),
                    root_tree: (*root).to_owned(),
                })
                .collect(),
        };
        let (seen, main) = (g.tree(&list(&many, &hit)), g.tree(&hidden));
        let open = g.tree(&list(&many, &other));
        let manifest = |b: &[(&str, &str)]| Manifest {
            format_version: 1,
            tier: "t".into(),
            repos: vec![repo("h0/a", &[("main", &seen)]), repo("h0/b", b)],
        };
        let dir = g.dir.path().join("idx");
        std::fs::create_dir_all(&dir).unwrap();
        let mut engine = SpikeEngine::legacy_d2();
        engine.index(&manifest(&[("main", &main)]), &dir).unwrap();
        let m = manifest(&[("main", &main), ("open", &open)]);
        let stats = engine.update(&m, &dir).unwrap();
        assert_eq!(stats.extra["incremental"], true);
        let side = Side {
            snap: Arc::new(SpikeSnapshot::open(&m, &dir, 1).unwrap()),
            graph: build_graph(&m, &g.dir.path().join("graph.db")),
        };
        (g, side)
    };
    let ((_a, same), (_b, not)) = (world(true), world(false));
    let hidden = [("h0/b".to_owned(), "refs/heads/main".to_owned())];
    let budgets = Budgets {
        held_bytes: 300,
        counted_places: 0,
        ..Budgets::default().without_wall_time()
    };
    let calls = [
        json!({"query": "needle", "refs": ["refs/**"], "k": null}),
        json!({"query": "needle", "refs": ["refs/**"], "k": null, "order": "rank"}),
        json!({"query": "needle", "refs": ["refs/**"], "k": null, "per_repo_limit": 5}),
        json!({"query": "needle", "refs": ["refs/**"]}),
    ];
    for args in calls {
        let call = Call {
            tool: "search_code",
            args,
        };
        let got = same.ask(budgets, &hidden, &call);
        assert_eq!(got["ok"]["truncation_reason"]["kind"], "budget", "{got}");
        assert_eq!(got, not.ask(budgets, &hidden, &call), "{call:?}");
        assert!(!got.to_string().contains("h0/b"), "{got}");
    }
}

/// The repository `h0/r` with one ref per root tree, and its index.
fn of_trees(g: &Repo, roots: &[String]) -> Side {
    let refs = roots
        .iter()
        .enumerate()
        .map(|(n, root)| RefEntry {
            name: format!("refs/heads/b{n}"),
            commit: g.commit(root, &[], raw_repo::PLAIN, "c\n", n),
            root_tree: root.clone(),
        })
        .collect();
    let m = Manifest {
        format_version: 1,
        tier: "t".into(),
        repos: vec![RepoEntry {
            repo_id: "h0/r".into(),
            host: "h0".into(),
            clone_url: "https://h0.invalid/r.git".into(),
            mirror_path: g.git_dir.clone(),
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/b0".into(),
            refs,
        }],
    };
    m.validate().unwrap();
    Side::new(&m, g.dir.path(), "idx")
}

#[test]
fn the_time_budget_holds_inside_the_places_of_one_file() {
    let g = Repo::new();
    let mut tree = g.file("f.txt", "needle\n");
    for _ in 0..3 {
        let list: String = (0..20)
            .map(|i| format!("040000 tree {tree}\td{i:02}\n"))
            .collect();
        tree = g.piped(&["mktree"], list.as_bytes());
    }
    let side = of_trees(&g, &[tree.clone(), tree]);
    // What comes after the stop is still answered, up to this many places.
    let budgets = Budgets {
        counted_places: 2_000,
        ..Budgets::default()
    };
    let core = side.core(budgets, &[], "search_code");
    let ctx = core.begin(&Principal::user("u"), None).unwrap();
    let scope = ctx
        .scope_where(None, Some(&["refs/**".to_owned()]), &|_| true)
        .unwrap();
    let args: SearchCodeArgs = serde_json::from_value(json!({"query": "needle"})).unwrap();
    let program = compile(&args).unwrap().program;
    let rank = RankOpts::new(Profile::Strict);
    for (rank, per_repo_limit) in [(None, None), (Some(rank), None), (None, Some(15_000))] {
        let mut partly = 0;
        for checks in 0..12 {
            let opts = RunOpts {
                cancel: CancelToken::deadline_after_checks(checks),
                rank,
                per_repo_limit,
                ..RunOpts::new(None)
            };
            let o = ctx.run(&program, &scope, &opts).unwrap();
            let at = format!("{rank:?} {per_repo_limit:?} {checks}: {}", o.groups.len());
            let mut missing: BTreeMap<&str, i64> = BTreeMap::new();
            for rf in ["refs/heads/b0", "refs/heads/b1"] {
                let some = o.groups.iter().filter(|g| ctx.ref_name(&g.rf).1 == rf);
                missing.insert(rf, 8_000 - some.count() as i64);
            }
            missing.retain(|_, n| *n > 0);
            // Under a limit per repository the last thousand is its own.
            if !o.timed_out {
                assert!(missing.is_empty() || o.groups.len() == 15_000, "{at}");
                continue;
            }
            assert!(!o.complete, "{at}");
            let named: Vec<&str> = o
                .skipped
                .iter()
                .filter(|s| s.reason == "budget")
                .map(|s| s.scope.ref_name.as_deref().unwrap())
                .collect();
            if per_repo_limit.is_none() {
                assert!(missing.keys().all(|r| named.contains(r)), "{at} {named:?}");
            }
            assert!(!named.is_empty(), "{at}");
            partly += usize::from(!o.groups.is_empty());
        }
        assert!(
            partly > 0,
            "{rank:?} {per_repo_limit:?}: never stopped inside"
        );
    }
}

/// [`MirrorTrees`], counting the blobs read.
#[derive(Debug, Default)]
struct CountedReads(MirrorTrees, AtomicUsize);

impl TreeSource for CountedReads {
    fn list(
        &self,
        repo: &RepoInfo,
        tree: &str,
        rules: &SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> anyhow::Result<Arc<TreeListing>> {
        self.0.list(repo, tree, rules, indexed)
    }
    fn listed(&self, repo: &RepoInfo, tree: &str, rules: &SkipRules) -> Option<Arc<TreeListing>> {
        self.0.listed(repo, tree, rules)
    }
    fn find(
        &self,
        repo: &RepoInfo,
        tree: &str,
        path: &str,
        rules: &SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> anyhow::Result<Option<TreeItem>> {
        self.0.find(repo, tree, path, rules, indexed)
    }
    fn read_blob(&self, repo: &RepoInfo, oid: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.1.fetch_add(1, Ordering::Relaxed);
        self.0.read_blob(repo, oid)
    }
    fn contains(
        &self,
        repo: &RepoInfo,
        commit: &str,
        tips: &[&str],
        cancel: &CancelToken,
    ) -> anyhow::Result<Vec<Option<bool>>> {
        self.0.contains(repo, commit, tips, cancel)
    }
}

/// A listing looks into so many files only. What one of the others is does
/// not depend on whether its tree was listed before, and a blob that is no
/// text is not read at every place it stands at.
#[test]
fn a_file_the_listing_did_not_look_into() {
    let g = Repo::new();
    let binary = g.blob("\0\u{1}");
    let list: Vec<(String, String)> = (0..5_000)
        .map(|i| (format!("f{i:04}"), binary.clone()))
        .collect();
    let side = of_trees(&g, &[g.tree(&list)]);
    let trees = Arc::new(CountedReads::default());
    let core = Core::with_config(
        Arc::new(StaticSource::new(side.snap.clone())),
        Arc::new(AllVisible::new(ManualClock::fixed().now())),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            trees: Some(trees.clone()),
            ..Default::default()
        },
    );
    let ask = |tool: &str, args: Value| {
        let user = Principal::user("u");
        match tools::call(&core, &user, tool, &args, CancelToken::new()) {
            Ok(o) => {
                let mut v = json!({"ok": o.structured});
                without_tokens(&mut v);
                v
            }
            Err(e) => json!({"err": e.to_json()}),
        }
    };
    let last = json!({"repo": "h0/r", "path": "f4999"});
    let target = json!({"target": {"file": last}, "mode": "near"});
    let calls = [("read_file", last.clone()), ("where_else", target)];
    let before = calls.clone().map(|(tool, a)| ask(tool, a));
    let entry = |name: &str| {
        let v = ask("glob", json!({"pattern": name}));
        v["ok"]["results"][0]["reason"].clone()
    };
    assert_eq!(entry("f0000"), "binary");
    assert_eq!(entry("f4999"), "unclassified");
    assert_eq!(calls.map(|(tool, a)| ask(tool, a)), before);

    trees.1.store(0, Ordering::Relaxed);
    let near = ask(
        "where_else",
        json!({"target": {"blob": binary}, "mode": "near"}),
    );
    assert_eq!(near["ok"]["complete"], json!(false), "{near}");
    assert_eq!(near["ok"]["skipped"][0]["reason"], "budget", "{near}");
    let reads = trees.1.load(Ordering::Relaxed);
    assert!((1..=257).contains(&reads), "{reads}");
}

/// Refs that share a tree pay for its listing once.
#[test]
fn a_glob_is_charged_for_each_tree_once() {
    let g = Repo::new();
    let b = g.blob("text\n");
    let tree = g.tree(&["a", "b", "c"].map(|n| (n.to_owned(), b.clone())));
    let side = of_trees(&g, &[tree.clone(), tree]);
    let call = Call {
        tool: "glob",
        args: json!({"pattern": "*", "refs": ["refs/**"]}),
    };
    for (listing_entries, files) in [(3, 6), (2, 0)] {
        let budgets = Budgets {
            listing_entries,
            ..Budgets::default()
        };
        let v = side.ask(budgets, &[], &call);
        assert_eq!(rows(&v).len(), files, "{v}");
        assert_eq!(v["ok"]["complete"], json!(files == 6), "{v}");
    }
}
