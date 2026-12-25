//! Ranked order, phases R1 and R2: the exactness property and the
//! determinism tests (docs/design/ranking.md §7.1, §7.2).
//!
//! - **Exactness.** For seeded random (query, scope, principal, k,
//!   `per_repo_limit`, mode) on seeded random corpora of real git repos,
//!   `search_code` with `order: "rank"` and unlimited budgets returns
//!   exactly the first k groups of an independently written **reference
//!   ranker**: the matching groups come from the canonical exhaustive
//!   answer (itself oracle-tested by `fuzz_oracle.rs`), and the reference
//!   re-scores each from the corpus spec's own bytes with its own line
//!   splitting, span, category, depth and BM25 code. It shares only the
//!   weight table and the fixed-point `log2` with the engine. With
//!   `per_repo_limit` N it keeps each repo's N best groups, then takes k.
//!   R2's inputs: under `open` (the principal `all` sees every ref) the
//!   reference counts N, `avgdl` and each content's distinct repos from
//!   the corpus spec itself, and takes each atom's `df` from the index's
//!   own candidate set (`IndexSnapshot::plan`, the input the design
//!   names, §3.2) among the live docs; half of the worlds are built with
//!   nav, and there the reference reads each group's definition spans
//!   from the doc's nav record and tests containment itself. Also
//!   asserted: `complete`,
//!   `truncation_reason`, `exact_topk`, `match_count`, the `rank` field,
//!   the `category` label, and prefix stability (top k = first k of top
//!   2k).
//! - **Every evaluation variant is exact too** (design §7.8): each score
//!   variant's table (BM25 alone, one term zeroed), over the default
//!   arm's table and over the whole `r1` table (`rank_eval.weights`),
//!   through the engine equals the same reference ranker run with that
//!   table.
//! - **The `r1` variant is `search_ranked1`** (R36): on the default arm,
//!   `rank_eval: {"weights": "r1"}` (unforced, forced `strict`, forced
//!   `open`) answers with the rows, order, counts and envelope kind that
//!   `search_ranked1` gives for the same request, which are the `r1`
//!   reference's; BM25 alone over `r1` is the reference's `r1` BM25 in
//!   both profiles.
//! - **`r1` stays `r1`** (the frozen arm `search_ranked1`, D44): under
//!   `open` and on nav worlds, `r1`'s table equals the `r1` reference (no
//!   `open` input, no definition term), through the engine and through
//!   `search_ranked1`'s `search_code`.
//! - **All-zero weights give canonical order**, with and without
//!   `per_repo_limit`.
//! - **The score goldens** (`tests/golden/rank_scores_r1.txt`, unchanged,
//!   and `rank_scores_r2.txt`): integer scores of a fixed corpus and fixed
//!   queries, so a weight or formula change is a deliberate, reviewed diff
//!   (`LANTERNFISH_BLESS=1`). They pin the degenerate BM25 inputs: a
//!   full-scan atom (`df = N`), a doc with one line, an empty-line doc, a
//!   long-line (noise) doc, and a one-doc generation; `r2`'s adds both
//!   profiles, atoms whose raw idf truncates below the floor, a two-atom
//!   query with different idfs, blobs in one, two and three repos, and the
//!   definition term with nav available and not.
//!
//! `LANTERNFISH_RANK_CASES` (default 600) sets the draws per run; the
//! ignored `rank_exactness_sweep` runs 10^4.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/golden.rs"]
mod golden;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use corpus::{RepoSpec, build_index, make_corpus};
use lanternfish_core::Engine;
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig, RunOpts};
use lanternfish_server::principal::Principal;
use lanternfish_server::rank::{
    EvalVariant, Profile, R1, R2, RankConfig, RankOpts, ScoreVariant, WeightVersion, Weights,
    log2_q8,
};
use lanternfish_server::search_code::{SearchCodeArgs, compile, search_code};
use lanternfish_server::snapshot::{IndexSnapshot, NavLookup, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::RefSetVisibility;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
#[path = "support/rank_reference.rs"]
mod rank_reference;
use rank_reference::{Extra, ref_atoms_of, ref_category, ref_lines, ref_score};
use serde_json::{Value, json};

// ------------------------------------------------------------------ corpus

const REPOS: [&str; 3] = ["r/one", "r/three", "r/two"];

/// `bob` cannot see r/two's `dev` branch.
const BOB: &[&str] = &["r/*", "!r/two@refs/heads/dev"];

const PATHS: &[&str] = &[
    "src/foo.go",
    "src/lib/bar.rs",
    "vendor/x/foo.go",
    "tests/foo_test.go",
    "docs/guide.md",
    "README.md",
    "web/app.min.js",
    "a/b/c/d/e/f/g/h/deep.go",
    "foo.txt",
    "build/out.c",
    "foo/foo.py",
    "pkg/FooTest.java",
    "Foo.go",
    "x_generated.go",
];

/// Definition-shaped lines (Go, Rust, Python, JavaScript), so a nav
/// world's records have definitions named like the patterns.
const DEFS: &[&str] = &[
    "func foo() {}",
    "func Foo(x int) int { return x }",
    "fn foo_bar() {}",
    "fn foo() -> u32 { 1 }",
    "def foo():\n    return bar",
    "class Foo:\n    pass",
    "type Foo struct{}",
    "function bar() { return foo; }",
    "const foo = 1;",
];

const WORDS: &[&str] = &[
    "foo", "Foo", "FOO", "fooBar", "bar_foo", "bar", "baz", "x.foo", "(foo)", "food", "a", "the",
    "_foo_", "f00", "Bar", "qux",
];

fn line(rng: &mut ChaCha8Rng) -> String {
    let n = rng.random_range(0..7);
    (0..n)
        .map(|_| WORDS[rng.random_range(0..WORDS.len())])
        .collect::<Vec<_>>()
        .join(" ")
}

fn body(rng: &mut ChaCha8Rng) -> String {
    let mut s = String::new();
    match rng.random_range(0..12) {
        // Intrinsic noise: a long line, or a generated marker.
        0 => s.push_str(&format!("{}\n", "foo ".repeat(300))),
        1 => s.push_str("// Code generated by gen. DO NOT EDIT.\n"),
        2 => return String::new(),
        _ => {}
    }
    for _ in 0..rng.random_range(1..14) {
        if rng.random_bool(0.2) {
            s.push_str(DEFS[rng.random_range(0..DEFS.len())]);
        } else {
            s.push_str(&line(rng));
        }
        s.push('\n');
    }
    if rng.random_bool(0.2) {
        s.pop();
    }
    s
}

struct World {
    _dir: tempfile::TempDir,
    snap: Arc<dyn IndexSnapshot>,
    core: Core,
    /// (repo, ref, path) → content.
    files: HashMap<(String, String, String), String>,
    /// repo → default ref.
    defaults: HashMap<String, String>,
}

impl World {
    /// The corpus spec's own `open` statistics (no deleted refs here, so
    /// every blob is live): N, `avgdl` (mean capped line count, at least
    /// 1), and each content's distinct repos.
    fn open_stats(&self, w: &Weights) -> (u64, u64, HashMap<String, u64>) {
        let mut repos: HashMap<String, BTreeSet<String>> = HashMap::new();
        for ((repo, _, _), c) in &self.files {
            repos.entry(c.clone()).or_default().insert(repo.clone());
        }
        let n = repos.len() as u64;
        let lines: u64 = repos
            .keys()
            .map(|c| (ref_lines(c.as_bytes()).len() as u64).min(w.dl_cap))
            .sum();
        let avgdl = lines.checked_div(n).unwrap_or(0).max(1);
        let counts = repos
            .into_iter()
            .map(|(c, r)| (c, r.len() as u64))
            .collect();
        (n, avgdl, counts)
    }

    /// The name spans of the definitions of `k`'s doc under its path's
    /// grammar, from the index's nav record (`None`: no record: nav
    /// unavailable, no grammar).
    fn defs(&self, k: &GKey) -> Option<Vec<(usize, usize)>> {
        let g = lanternfish_nav::grammar_of(&k.2)?;
        let repo = self.snap.repo_by_id(&k.0).unwrap();
        let rf = self.snap.ref_by_name(repo, &k.1).unwrap();
        let doc = self.snap.lookup(rf, &k.2).unwrap()?;
        match self.snap.nav(doc, g) {
            NavLookup::Record(r) => Some(
                r.defs
                    .iter()
                    .map(|d| (d.start as usize, (d.start + d.len) as usize))
                    .collect(),
            ),
            _ => None,
        }
    }
}

/// The reference's own idf (§3.2): `log2(1 + (N − df + 0.5) / (df +
/// 0.5))` as `log2((2N + 2) / (2 df + 1))`, scaled by 2^16 before the
/// one division, floored at 1 (1,024).
fn ref_idf(n: u64, df: u64) -> u64 {
    let x = ((2 * n + 2) << 16) / (2 * df + 1);
    ((log2_q8(x) - 16 * 256) * 4).max(1024)
}

/// Each draw's `Extra` for `who` under `w`.
struct Inputs {
    open: bool,
    w: Weights,
    /// Per positive atom: its candidates among the live docs.
    dfs: Vec<u64>,
    stats: (u64, u64, HashMap<String, u64>),
}

impl Inputs {
    fn new(wd: &World, a: &Value, w: Weights, profile: Profile) -> Inputs {
        let args: SearchCodeArgs = serde_json::from_value(a.clone()).unwrap();
        let c = compile(&args).unwrap();
        let all: roaring::RoaringBitmap = (0..wd.snap.refs().len() as u32).collect();
        let live = wd.snap.docs_of_refs(&all).unwrap();
        let dfs = c
            .program
            .atoms()
            .iter()
            .enumerate()
            .filter(|(i, _)| c.program.is_positive(*i))
            .map(|(_, q)| match wd.snap.plan(q).unwrap().cands {
                Some(cs) => cs.iter().filter(|d| live.contains(**d)).count() as u64,
                None => live.len(),
            })
            .collect();
        let stats = wd.open_stats(&w);
        assert_eq!(stats.0, live.len(), "the spec's blobs are the live docs");
        Inputs {
            open: profile == Profile::Open,
            w,
            dfs,
            stats,
        }
    }

    fn extra(&self, wd: &World, k: &GKey) -> Extra {
        let content = &wd.files[k];
        Extra {
            corpus: (self.open && self.w.open_corpus).then(|| {
                (
                    self.dfs
                        .iter()
                        .map(|&df| ref_idf(self.stats.0, df))
                        .collect(),
                    self.stats.1,
                )
            }),
            repos: self.open.then(|| self.stats.2[content]),
            defs: wd.defs(k),
        }
    }
}

fn world_of(specs: Vec<RepoSpec>) -> World {
    world_with(specs, false)
}

/// [`world_of`], with nav built and served when `nav`.
fn world_with(specs: Vec<RepoSpec>, nav: bool) -> World {
    let mut files = HashMap::new();
    let mut defaults = HashMap::new();
    for (repo, def, branches) in &specs {
        defaults.insert(repo.to_string(), format!("refs/heads/{def}"));
        for (b, fs) in branches {
            for (p, c) in fs {
                files.insert(
                    (repo.to_string(), format!("refs/heads/{b}"), p.to_string()),
                    c.clone(),
                );
            }
        }
    }
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = make_corpus(dir.path(), "rank", specs);
    let snap: Arc<dyn IndexSnapshot> = if nav {
        let nb = NavBuild::in_process();
        let scheme = nb.scheme();
        let idx = dir.path().join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2()
            .with_nav(nb)
            .index(&m, &idx)
            .unwrap();
        let s = SpikeSnapshot::open(&m, &idx, 1)
            .unwrap()
            .with_nav(scheme)
            .unwrap();
        assert!(s.nav_available());
        Arc::new(s)
    } else {
        build_index(&m, &dir.path().join("idx"))
    };
    let core = core_on(&snap, None);
    World {
        _dir: dir,
        snap,
        core,
        files,
        defaults,
    }
}

/// A core over `snap` (`verify`: both verify byte budgets, else
/// `Budgets::parity`'s).
fn core_on(snap: &Arc<dyn IndexSnapshot>, verify: Option<u64>) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    let vis =
        RefSetVisibility::from_rules([("all", &["*/*"][..]), ("bob", BOB)], clock.now()).unwrap();
    let mut budgets = Budgets {
        response_bytes: usize::MAX / 2,
        line_bytes: usize::MAX / 2,
        ..Budgets::parity()
    };
    if let Some(v) = verify {
        budgets.verify_bytes_interactive = v;
        budgets.verify_bytes_batch = v;
    }
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        Arc::new(vis),
        clock,
        CoreConfig {
            budgets: budgets.without_wall_time(),
            ..Default::default()
        },
    )
}

/// A random world; with nav built on odd seeds.
fn random_world(seed: u64) -> World {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut specs = Vec::new();
    // A pool of bodies, so the same blob sits at several paths and refs.
    let pool: Vec<String> = (0..10).map(|_| body(&mut rng)).collect();
    for repo in REPOS {
        let branches: &[&str] = if rng.random_bool(0.7) {
            &["dev", "main"]
        } else {
            &["main"]
        };
        let def = branches[rng.random_range(0..branches.len())];
        let mut bs = Vec::new();
        for b in branches {
            let mut fs = Vec::new();
            let mut used = BTreeSet::new();
            for _ in 0..rng.random_range(3..10) {
                let p = PATHS[rng.random_range(0..PATHS.len())];
                if !used.insert(p) {
                    continue;
                }
                let c = if rng.random_bool(0.4) {
                    pool[rng.random_range(0..pool.len())].clone()
                } else {
                    body(&mut rng)
                };
                fs.push((p, c));
            }
            bs.push((*b, fs));
        }
        specs.push((repo, def, bs));
    }
    // Make sure r/two has a dev branch, so bob has something hidden.
    if specs[2].2.len() == 1 {
        let fs = specs[2].2[0].1.clone();
        specs[2].2.insert(0, ("dev", fs));
    }
    world_with(specs, seed % 2 == 1)
}

// --------------------------------------------------------------- reference

// ------------------------------------------------------------------ draws

/// `(literal or regex pattern, is_regex)`.
const PATTERNS: &[(&str, bool)] = &[
    ("foo", false),
    ("Foo", false),
    ("bar", false),
    ("fo", false),
    ("o", false),
    ("bar_foo", false),
    ("x.foo", false),
    ("fo+", true),
    ("[a-z]+_foo", true),
    ("f.o", true),
    ("\\bfoo\\b", true),
    ("(?:Foo|bar)", true),
];

/// A random request: its args and its positive atoms `(pattern, regex,
/// case_sensitive)`.
fn draw(rng: &mut ChaCha8Rng) -> (Value, Vec<(String, bool, bool)>) {
    let cs = rng.random_bool(0.5);
    let pick = |rng: &mut ChaCha8Rng| PATTERNS[rng.random_range(0..PATTERNS.len())];
    let mut a;
    let atoms;
    match rng.random_range(0..5) {
        0 => {
            // Two positive literal atoms, OR or AND.
            let (p1, _) = pick(rng);
            let (p2, _) = pick(rng);
            let lit = |p: &str| p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            let (p1, p2) = if lit(p1) && lit(p2) {
                (p1, p2)
            } else {
                ("foo", "bar")
            };
            let op = if rng.random_bool(0.5) { " or " } else { " " };
            a = json!({"query": format!("{p1}{op}{p2}"), "syntax": "zoekt", "regex": false,
                       "case_sensitive": cs});
            atoms = vec![(p1.to_string(), false, cs), (p2.to_string(), false, cs)];
        }
        1 => {
            // A positive and a negative atom.
            a = json!({"query": "foo -baz", "syntax": "zoekt", "regex": false,
                       "case_sensitive": cs});
            atoms = vec![("foo".to_string(), false, cs)];
        }
        _ => {
            let (p, re) = pick(rng);
            a = json!({"query": p, "regex": re, "case_sensitive": cs});
            atoms = vec![(p.to_string(), re, cs)];
        }
    }
    if rng.random_bool(0.5) {
        a["refs"] = json!(["refs/**"]);
    }
    if rng.random_bool(0.2) {
        a["scope"] = json!({"path": "**/*.go"});
    }
    a["k"] = if rng.random_bool(0.15) {
        Value::Null
    } else {
        json!(rng.random_range(1..9))
    };
    if rng.random_bool(0.4) {
        a["per_repo_limit"] = json!(rng.random_range(1..=3));
    }
    if rng.random_bool(0.3) {
        a["mode"] = json!("files");
    }
    (a, atoms)
}

fn call(core: &Core, who: &str, a: &Value) -> Value {
    let args: SearchCodeArgs = serde_json::from_value(a.clone()).unwrap();
    serde_json::to_value(
        search_code(core, &Principal::user(who), &args, CancelToken::new()).unwrap(),
    )
    .unwrap()
}

type GKey = (String, String, String);

fn keys(v: &Value) -> Vec<GKey> {
    v["results"]
        .as_array()
        .unwrap()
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

/// Check one draw for one principal.
fn check_draw(wd: &World, who: &str, a: &Value, atoms: &[(String, bool, bool)], tag: &str) {
    let w = Weights::current();
    let profile = if who == "all" {
        Profile::Open
    } else {
        Profile::Strict
    };
    let inputs = Inputs::new(wd, a, w, profile);
    // The matching set: the canonical exhaustive answer.
    let mut all = a.clone();
    let obj = all.as_object_mut().unwrap();
    obj.remove("per_repo_limit");
    obj.insert("k".into(), Value::Null);
    let canon = call(&wd.core, who, &all);
    assert_eq!(canon["complete"], json!(true), "{tag}: {canon}");
    let ref_atoms = ref_atoms_of(atoms);
    let mut scored: Vec<(Reverse<u64>, GKey, u64)> = keys(&canon)
        .into_iter()
        .map(|k| {
            let content = &wd.files[&k];
            let default = wd.defaults[&k.0] == k.1;
            let x = inputs.extra(wd, &k);
            let (s, n) = ref_score(&w, &ref_atoms, content, &k.2, default, &x);
            (Reverse(s), k, n)
        })
        .collect();
    scored.sort();
    // per_repo_limit: each repo's N best, then k.
    let n = a["per_repo_limit"].as_u64().map(|n| n as usize);
    let mut per: BTreeMap<String, usize> = BTreeMap::new();
    let mut capped = false;
    let survivors: Vec<&(Reverse<u64>, GKey, u64)> = scored
        .iter()
        .filter(|(_, k, _)| {
            let c = per.entry(k.0.clone()).or_default();
            *c += 1;
            match n {
                Some(n) if *c > n => {
                    capped = true;
                    false
                }
                _ => true,
            }
        })
        .collect();
    let k = a["k"].as_u64().map(|k| k as usize);
    let want: Vec<GKey> = survivors
        .iter()
        .take(k.unwrap_or(usize::MAX))
        .map(|(_, k, _)| k.clone())
        .collect();
    let ranked = {
        let mut r = a.clone();
        r["order"] = json!("rank");
        call(&wd.core, who, &r)
    };
    let got = keys(&ranked);
    assert_eq!(got, want, "{tag}: ranked rows differ from the reference");
    // Envelope.
    let over = k.is_some_and(|k| survivors.len() > k);
    let kind = ranked["truncation_reason"]["kind"].as_str();
    let want_kind = if over {
        Some("k_limit")
    } else if capped {
        Some("repo_cap")
    } else {
        None
    };
    assert_eq!(kind, want_kind, "{tag}: {ranked}");
    assert_eq!(ranked["complete"], json!(!over && !capped), "{tag}");
    assert_eq!(ranked["exact_topk"], json!(!capped), "{tag}");
    assert_eq!(ranked["order"], json!("rank"), "{tag}");
    assert_eq!(
        ranked["rank"],
        json!({"profile": profile.as_str(), "version": "r2"}),
        "{tag}"
    );
    for row in ranked["results"].as_array().unwrap() {
        assert_eq!(
            row["category"].as_str(),
            Some(ref_category(row["path"].as_str().unwrap())),
            "{tag}"
        );
        assert!(row.get("score").is_none(), "{tag}: a score was returned");
    }
    let lines: HashMap<&GKey, u64> = scored.iter().map(|(_, k, n)| (k, *n)).collect();
    for (row, key) in ranked["results"].as_array().unwrap().iter().zip(&got) {
        assert_eq!(row["match_count"].as_u64(), Some(lines[key]), "{tag}");
    }
    // Prefix stability: the first k of the exact top 2k.
    if let Some(k) = k
        && !capped
    {
        let mut r = a.clone();
        r["order"] = json!("rank");
        r["k"] = json!(2 * k);
        let twice = keys(&call(&wd.core, who, &r));
        assert_eq!(&twice[..got.len()], &got[..], "{tag}: not prefix-stable");
    }
}

fn cases() -> usize {
    std::env::var("LANTERNFISH_RANK_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(600)
}

/// The fixed seed of the property runs (`LANTERNFISH_RANK_SEED`
/// overrides it).
fn seed() -> u64 {
    std::env::var("LANTERNFISH_RANK_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x7a4e_0001_5eed_0001)
}

fn run_exactness(n: usize) {
    let seed = seed();
    let worlds = 6;
    let mut nonempty = 0;
    for wi in 0..worlds {
        let wd = random_world(seed ^ wi as u64);
        let mut rng = ChaCha8Rng::seed_from_u64(seed.wrapping_add(wi as u64 * 7919));
        for i in 0..n / worlds {
            let (a, atoms) = draw(&mut rng);
            for who in ["all", "bob"] {
                let tag = format!("world {wi} case {i} {who} {a}");
                check_draw(&wd, who, &a, &atoms, &tag);
            }
            let mut c = a.clone();
            c.as_object_mut().unwrap().remove("per_repo_limit");
            c["k"] = Value::Null;
            if !call(&wd.core, "all", &c)["results"]
                .as_array()
                .unwrap()
                .is_empty()
            {
                nonempty += 1;
            }
        }
    }
    assert!(
        nonempty * 2 >= n / worlds * worlds,
        "too many empty draws: {nonempty}"
    );
}

/// The reference's first k cap survivors of `a` for `who` under `w`.
fn reference_top(
    wd: &World,
    who: &str,
    a: &Value,
    atoms: &[(String, bool, bool)],
    w: &Weights,
    profile: Profile,
) -> Vec<GKey> {
    let inputs = Inputs::new(wd, a, *w, profile);
    let mut all = a.clone();
    let obj = all.as_object_mut().unwrap();
    obj.remove("per_repo_limit");
    obj.insert("k".into(), Value::Null);
    let canon = call(&wd.core, who, &all);
    let ref_atoms = ref_atoms_of(atoms);
    let mut scored: Vec<(Reverse<u64>, GKey)> = keys(&canon)
        .into_iter()
        .map(|k| {
            let default = wd.defaults[&k.0] == k.1;
            let x = inputs.extra(wd, &k);
            let (s, _) = ref_score(w, &ref_atoms, &wd.files[&k], &k.2, default, &x);
            (Reverse(s), k)
        })
        .collect();
    scored.sort();
    let n = a["per_repo_limit"].as_u64().map(|n| n as usize);
    let mut per: BTreeMap<String, usize> = BTreeMap::new();
    scored
        .into_iter()
        .filter(|(_, k)| {
            let c = per.entry(k.0.clone()).or_default();
            *c += 1;
            n.is_none_or(|n| *c <= n)
        })
        .map(|(_, k)| k)
        .take(a["k"].as_u64().map_or(usize::MAX, |k| k as usize))
        .collect()
}

#[test]
fn evaluation_variants_equal_the_reference_ranker() {
    let seed = seed() ^ 0x7e7a;
    let n = (cases() / 6).max(12);
    let worlds = 3;
    for wi in 0..worlds {
        let wd = random_world(seed ^ wi as u64);
        let mut rng = ChaCha8Rng::seed_from_u64(seed.wrapping_add(wi as u64 * 104_729));
        for i in 0..n / worlds {
            let (a, atoms) = draw(&mut rng);
            // Every variant under `strict` for both principals, and under
            // `open` for the one who sees every ref (the only one `auto`
            // gives `open`; R2's `open` terms are in play there).
            for (who, profile) in [
                ("all", Profile::Strict),
                ("all", Profile::Open),
                ("bob", Profile::Strict),
            ] {
                // Each variant over the default arm's table and over the
                // whole `r1` table (`rank_eval.weights`, R36).
                for (base, table) in [(None, Weights::current()), (Some(WeightVersion::R1), R1)] {
                    for v in ScoreVariant::ALL {
                        let w = v.weights(table);
                        let want = reference_top(&wd, who, &a, &atoms, &w, profile);
                        let e = EvalVariant {
                            weights: base,
                            score: v,
                            profile: None,
                        };
                        let (got, _, _) =
                            run_with(&wd, who, &a, Some(RankOpts::with_eval(profile, e)));
                        assert_eq!(
                            got, want,
                            "world {wi} case {i} {who} {profile:?} {base:?} {v:?} {a}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn ranked_rows_equal_the_reference_ranker() {
    run_exactness(cases());
}

#[test]
#[ignore]
fn rank_exactness_sweep() {
    run_exactness(10_000);
}

// ----------------------------------------------------------- budget stops

/// One `Ctx::run` on `core`: its rows by name, verified blobs (ranked
/// runs only, through the trace hook), truncation, the `budget` entries
/// of `skipped[]` as `(repo, ref, count)`, and verified documents.
type Traced = (
    Vec<GKey>,
    Vec<String>,
    Option<String>,
    Vec<(String, String, u64)>,
    u64,
);

fn traced(core: &Core, who: &str, a: &Value, rank: bool) -> Traced {
    let args: SearchCodeArgs = serde_json::from_value(a.clone()).unwrap();
    let c = compile(&args).unwrap();
    let ctx = core.begin(&Principal::user(who), None).unwrap();
    let scope = ctx
        .scope_where(
            args.scope.as_ref().and_then(|s| s.repos.as_deref()),
            args.refs.as_deref(),
            &|r| c.program.repo_may_pass(r),
        )
        .unwrap();
    let o = ctx
        .run(
            &c.program,
            &scope,
            &RunOpts {
                k: c.k,
                class: c.class,
                line_text: false,
                shown: None,
                cancel: CancelToken::new(),
                per_repo_limit: c.per_repo_limit,
                post: None,
                rank: rank.then(|| RankOpts {
                    trace: true,
                    ..RankOpts::new(Profile::Strict)
                }),
            },
        )
        .unwrap();
    let rows = o
        .groups
        .iter()
        .map(|g| {
            let (repo, rf) = ctx.ref_name(&g.rf);
            (repo.to_string(), rf.to_string(), g.path.clone())
        })
        .collect();
    let mut budget: Vec<(String, String, u64)> = o
        .skipped
        .iter()
        .filter(|s| s.reason == "budget")
        .map(|s| {
            (
                s.scope.repo.clone().unwrap_or_default(),
                s.scope.ref_name.clone().unwrap_or_default(),
                s.count.unwrap_or(0),
            )
        })
        .collect();
    budget.sort();
    (
        rows,
        o.verified,
        o.truncation.map(|t| format!("{t:?}")),
        budget,
        o.stats.verified_docs,
    )
}

/// The blob key of a group.
fn blob_of(snap: &dyn IndexSnapshot, k: &GKey) -> String {
    let repo = snap.repo_by_id(&k.0).unwrap();
    let rf = snap.ref_by_name(repo, &k.1).unwrap();
    let doc = snap.lookup(rf, &k.2).unwrap().unwrap();
    snap.blob_key(doc).unwrap().to_string()
}

/// A ranked budget stop (§4.5, §4.2, §8.3): the rows are the best k (cap
/// survivors) of the **verified prefix** only, by the reference ranker;
/// and the `budget` counts of `skipped[]`, the truncation and the verified
/// documents equal those of an exhaustive canonical run with no
/// `per_repo_limit` under the same budget (ranked order has no k stop and
/// no `dominated` skip, so with `per_repo_limit` it still counts every
/// unverified, visible, in-scope occurrence).
#[test]
fn ranked_budget_stops_rank_the_verified_prefix() {
    let w = Weights::current();
    let mut rng = ChaCha8Rng::seed_from_u64(seed() ^ 0xb0d6);
    let (mut stops, mut capped_stops, mut rows_seen) = (0, 0, 0);
    for wi in 0..3 {
        let wd = random_world(seed() ^ (200 + wi));
        for verify in [150, 400, 900] {
            let tight = core_on(&wd.snap, Some(verify));
            for _ in 0..40 {
                let (a, atoms) = draw(&mut rng);
                let ref_atoms = ref_atoms_of(&atoms);
                for who in ["all", "bob"] {
                    let tag = format!("world {wi} verify {verify} {who} {a}");
                    let (got, verified, trunc, budget, docs) = traced(&tight, who, &a, true);
                    // The canonical exhaustive run with no cap, same budget.
                    let mut flat = a.clone();
                    flat.as_object_mut().unwrap().remove("per_repo_limit");
                    flat["k"] = Value::Null;
                    let (_, _, c_trunc, c_budget, c_docs) = traced(&tight, who, &flat, false);
                    assert_eq!(
                        trunc.is_some_and(|t| t.contains("Budget")),
                        c_trunc.is_some_and(|t| t.contains("Budget")),
                        "{tag}"
                    );
                    assert_eq!(budget, c_budget, "{tag}: budget counts");
                    assert_eq!(docs, c_docs, "{tag}: verified documents");
                    assert_eq!(docs as usize, verified.len(), "{tag}");
                    if budget.is_empty() {
                        continue;
                    }
                    stops += 1;
                    capped_stops += usize::from(a.get("per_repo_limit").is_some());
                    // The reference: every matching group (unbudgeted
                    // canonical answer) whose blob was verified, ranked.
                    let verified: BTreeSet<String> = verified.into_iter().collect();
                    let canon = call(&wd.core, who, &flat);
                    let inputs = Inputs::new(&wd, &a, w, Profile::Strict);
                    let mut scored: Vec<(Reverse<u64>, GKey)> = keys(&canon)
                        .into_iter()
                        .filter(|k| verified.contains(&blob_of(wd.snap.as_ref(), k)))
                        .map(|k| {
                            let default = wd.defaults[&k.0] == k.1;
                            let x = inputs.extra(&wd, &k);
                            let (s, _) =
                                ref_score(&w, &ref_atoms, &wd.files[&k], &k.2, default, &x);
                            (Reverse(s), k)
                        })
                        .collect();
                    scored.sort();
                    let n = a["per_repo_limit"].as_u64().map(|n| n as usize);
                    let mut per: BTreeMap<String, usize> = BTreeMap::new();
                    let want: Vec<GKey> = scored
                        .into_iter()
                        .filter(|(_, k)| {
                            let c = per.entry(k.0.clone()).or_default();
                            *c += 1;
                            n.is_none_or(|n| *c <= n)
                        })
                        .map(|(_, k)| k)
                        .take(a["k"].as_u64().map_or(usize::MAX, |k| k as usize))
                        .collect();
                    assert_eq!(got, want, "{tag}: rows of the verified prefix");
                    rows_seen += got.len();
                }
            }
        }
    }
    assert!(stops > 20, "too few budget stops: {stops}");
    assert!(
        capped_stops > 5,
        "too few capped budget stops: {capped_stops}"
    );
    assert!(rows_seen > 20, "{rows_seen}");
}

// ------------------------------------------------------- all-zero weights

/// Ranked rows under `w` through `Ctx::run` (the weight table is a
/// `RunOpts` input; `search_code` always uses the current one).
fn run_with(
    wd: &World,
    who: &str,
    a: &Value,
    rank: Option<RankOpts>,
) -> (Vec<GKey>, Vec<u64>, Option<String>) {
    let args: SearchCodeArgs = serde_json::from_value(a.clone()).unwrap();
    let c = compile(&args).unwrap();
    let ctx = wd.core.begin(&Principal::user(who), None).unwrap();
    let scope = ctx
        .scope_where(
            args.scope.as_ref().and_then(|s| s.repos.as_deref()),
            args.refs.as_deref(),
            &|r| c.program.repo_may_pass(r),
        )
        .unwrap();
    let o = ctx
        .run(
            &c.program,
            &scope,
            &RunOpts {
                k: c.k,
                class: c.class,
                line_text: true,
                shown: None,
                cancel: CancelToken::new(),
                per_repo_limit: c.per_repo_limit,
                post: None,
                rank,
            },
        )
        .unwrap();
    let rows = o
        .groups
        .iter()
        .map(|g| {
            let (repo, rf) = ctx.ref_name(&g.rf);
            (repo.to_string(), rf.to_string(), g.path.clone())
        })
        .collect();
    let scores = o.groups.iter().map(|g| g.score).collect();
    (rows, scores, o.truncation.map(|t| format!("{t:?}")))
}

#[test]
fn all_zero_weights_give_canonical_order() {
    let zero = RankOpts {
        weights: Weights::all_zero(),
        profile: Profile::Strict,
        trace: false,
        eval: None,
    };
    let mut rng = ChaCha8Rng::seed_from_u64(seed() ^ 0x2e40);
    let mut compared = 0;
    for wi in 0..3 {
        let wd = random_world(seed() ^ (100 + wi));
        for _ in 0..60 {
            let (a, _) = draw(&mut rng);
            for who in ["all", "bob"] {
                let (canon, _, ct) = run_with(&wd, who, &a, None);
                let (ranked, scores, rt) = run_with(&wd, who, &a, Some(zero));
                assert_eq!(ranked, canon, "{who} {a}");
                assert!(scores.iter().all(|s| *s == 0), "{a}");
                // Canonical verification stops early; ranked never does,
                // so only the order and the rows are compared, plus the
                // truncation kind when canonical saw no cut.
                if ct.is_none() {
                    assert_eq!(rt, ct, "{who} {a}");
                }
                compared += canon.len();
            }
        }
    }
    assert!(compared > 100, "{compared}");
}

// ------------------------------------------------------------ score golden

/// The fixed corpus of the score golden: every category, the default and
/// a non-default branch, a long-line and a marker doc, a one-line doc and
/// an empty doc.
fn golden_world() -> World {
    let f = |p: &'static str, c: &str| (p, c.to_string());
    world_of(vec![
        (
            "g/app",
            "main",
            vec![
                (
                    "dev",
                    vec![f("src/handler.go", "func Handler() {}\nhandler := 1\n")],
                ),
                (
                    "main",
                    vec![
                        f("src/handler.go", "func Handler() {}\nhandler := 1\n"),
                        f("vendor/lib/handler.go", "func Handler() {}\n"),
                        f("src/handler_test.go", "TestHandler(handler)\n"),
                        f("docs/handler.md", "The handler handles.\n"),
                        f(
                            "web/handler.min.js",
                            &format!("{}\n", "handler;".repeat(200)),
                        ),
                        f("gen/x.go", "// Code generated. DO NOT EDIT.\nHandler\n"),
                        f("one.go", "handler"),
                        f("empty.go", ""),
                        f("a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/deep.go", "xhandlerx\n"),
                    ],
                ),
            ],
        ),
        ("g/solo", "main", vec![("main", vec![f("only.rs", "e\n")])]),
    ])
}

#[test]
fn score_golden_r1() {
    let wd = golden_world();
    // `r1` as measured, whatever the default arm's table is now.
    let w = R1;
    let opts = RankOpts::with_weights(R1, Profile::Strict);
    let queries = [
        json!({"query": "handler", "case_sensitive": false, "refs": ["refs/**"], "k": null}),
        json!({"query": "Handler", "refs": ["refs/**"], "k": null}),
        json!({"query": "hand.er", "regex": true, "k": null}),
        // A full-scan atom (too short for a gram): every in-scope doc is a
        // candidate.
        json!({"query": "e", "k": null}),
        json!({"query": "handler or nothing", "syntax": "zoekt", "regex": false,
               "case_sensitive": false, "k": null}),
    ];
    let mut out = format!(
        "# rank score golden, weights {} (D_max {})\n",
        w.version,
        w.d_max(Profile::Strict)
    );
    for q in &queries {
        out.push_str(&format!("\n{q}\n"));
        let (rows, scores, _) = run_with(&wd, "all", q, Some(opts));
        assert!(!rows.is_empty(), "{q}");
        for ((repo, rf, path), s) in rows.iter().zip(scores) {
            out.push_str(&format!("{s}\t{repo}@{rf}:{path}\n"));
        }
    }
    // A one-doc generation.
    let one = world_of(vec![(
        "g/one",
        "main",
        vec![("main", vec![("a.go", "x\n".to_string())])],
    )]);
    let q = json!({"query": "x", "k": null});
    out.push_str(&format!("\none-doc generation: {q}\n"));
    let (rows, scores, _) = run_with(&one, "all", &q, Some(opts));
    assert_eq!(rows.len(), 1);
    for ((repo, rf, path), s) in rows.iter().zip(scores) {
        out.push_str(&format!("{s}\t{repo}@{rf}:{path}\n"));
    }
    golden::check_golden("rank_scores_r1.txt", &out);
}

/// The fixed corpus of the `r2` golden: [`golden_world`]'s files under a
/// Go grammar where they define `Handler`, a blob in one, two and three
/// repos, and docs that make an atom common (raw idf below the floor).
fn golden_world_r2(nav: bool) -> World {
    let f = |p: &'static str, c: &str| (p, c.to_string());
    let shared = "func Handler() {}\nhandler := 1\n";
    let twice = "func helper() { handler() }\n";
    world_with(
        vec![
            (
                "g/app",
                "main",
                vec![
                    ("dev", vec![f("src/handler.go", shared)]),
                    (
                        "main",
                        vec![
                            f("src/handler.go", shared),
                            f("src/helper.go", twice),
                            f("vendor/lib/handler.go", "func Handler() {}\n"),
                            f("src/handler_test.go", "TestHandler(handler)\n"),
                            f("docs/handler.md", "The handler handles.\n"),
                            f("one.go", "handler"),
                            f("empty.go", ""),
                            f("common1.go", "the handler is common\n"),
                            f("common2.go", "the common one\n"),
                            f("common3.go", "common, the\n"),
                        ],
                    ),
                ],
            ),
            (
                "g/fork",
                "main",
                vec![(
                    "main",
                    vec![f("src/handler.go", shared), f("lib/helper.go", twice)],
                )],
            ),
            (
                "g/third",
                "main",
                vec![("main", vec![f("x/handler.go", shared)])],
            ),
        ],
        nav,
    )
}

/// The `r2` score golden: both profiles (`strict` forced, `open` for the
/// principal who sees every ref), with nav available and not.
#[test]
fn score_golden_r2() {
    let w = R2;
    let queries = [
        json!({"query": "handler", "case_sensitive": false, "refs": ["refs/**"], "k": null}),
        json!({"query": "Handler", "refs": ["refs/**"], "k": null}),
        // A full-scan atom: df = N, idf at the floor.
        json!({"query": "e", "k": null}),
        // Two atoms with different idfs: `common` (3 of the 10 live docs)
        // and `the` (4).
        json!({"query": "common the", "syntax": "zoekt", "regex": false, "k": null}),
        // `handler` is in 7 of the 10 (raw idf below the floor of 1) and
        // `common` in 3: one atom floored, one not.
        json!({"query": "handler or common", "syntax": "zoekt", "regex": false,
               "case_sensitive": false, "k": null}),
    ];
    let mut out = format!(
        "# rank score golden, weights {} (D_max strict {}, open {})\n",
        w.version,
        w.d_max(Profile::Strict),
        w.d_max(Profile::Open)
    );
    for nav in [false, true] {
        let wd = golden_world_r2(nav);
        let live = wd.snap.live_stats().unwrap();
        out.push_str(&format!(
            "\n## nav {}; live docs {}, avgdl {}\n",
            if nav { "available" } else { "unavailable" },
            live.n(),
            live.avgdl()
        ));
        for q in &queries {
            for profile in [Profile::Strict, Profile::Open] {
                out.push_str(&format!("\n{q} {}\n", profile.as_str()));
                let (rows, scores, _) =
                    run_with(&wd, "all", q, Some(RankOpts::with_weights(w, profile)));
                assert!(!rows.is_empty(), "{q}");
                for ((repo, rf, path), s) in rows.iter().zip(scores) {
                    out.push_str(&format!("{s}\t{repo}@{rf}:{path}\n"));
                }
            }
        }
    }
    // A one-doc generation under `open`: N = 1, df = 1, idf at the floor.
    let one = world_of(vec![(
        "g/one",
        "main",
        vec![("main", vec![("a.go", "x\n".to_string())])],
    )]);
    let q = json!({"query": "x", "k": null});
    out.push_str(&format!("\none-doc generation: {q} open\n"));
    let (rows, scores, _) = run_with(
        &one,
        "all",
        &q,
        Some(RankOpts::with_weights(w, Profile::Open)),
    );
    assert_eq!(rows.len(), 1);
    for ((repo, rf, path), s) in rows.iter().zip(scores) {
        out.push_str(&format!("{s}\t{repo}@{rf}:{path}\n"));
    }
    golden::check_golden("rank_scores_r2.txt", &out);
}

/// `r1` stays `r1` (D44 item 2; the frozen arm `search_ranked1`): on nav
/// worlds and under `open`, `r1`'s table scores exactly as the `r1`
/// reference with no `open` input and no definition term, through the
/// engine, and `search_ranked1`'s `search_code` answers with those rows
/// and `version: "r1"`.
#[test]
fn r1_under_open_and_nav_is_r1() {
    let seed = seed() ^ 0x0f1e;
    let mut compared = 0;
    for wi in 0..2u64 {
        // Odd seeds build nav.
        let wd = random_world((seed & !1) + 2 * wi + 1);
        assert!(wd.snap.nav_available());
        let ranked1 = Core::with_config(
            Arc::new(StaticSource::new(wd.snap.clone())),
            Arc::new(
                RefSetVisibility::from_rules(
                    [("all", &["*/*"][..]), ("bob", BOB)],
                    ManualClock::fixed().now(),
                )
                .unwrap(),
            ),
            Arc::new(ManualClock::fixed()),
            CoreConfig {
                budgets: Budgets {
                    response_bytes: usize::MAX / 2,
                    line_bytes: usize::MAX / 2,
                    ..Budgets::parity()
                }
                .without_wall_time(),
                toolset: Toolset::new(Arm::SearchRanked1, None).unwrap(),
                ..Default::default()
            },
        );
        let mut rng = ChaCha8Rng::seed_from_u64(seed.wrapping_add(wi));
        for i in 0..40 {
            let (a, atoms) = draw(&mut rng);
            for (who, profile) in [("all", Profile::Open), ("bob", Profile::Strict)] {
                let tag = format!("world {wi} case {i} {who} {a}");
                let mut plain = Extra::default();
                // No `open` input, no definition term: `r1`.
                let ref_atoms = ref_atoms_of(&atoms);
                let mut all = a.clone();
                let obj = all.as_object_mut().unwrap();
                obj.remove("per_repo_limit");
                obj.insert("k".into(), Value::Null);
                let canon = call(&wd.core, who, &all);
                let mut scored: Vec<(Reverse<u64>, GKey)> = keys(&canon)
                    .into_iter()
                    .map(|k| {
                        let default = wd.defaults[&k.0] == k.1;
                        plain.defs = wd.defs(&k);
                        let (s, _) =
                            ref_score(&R1, &ref_atoms, &wd.files[&k], &k.2, default, &plain);
                        (Reverse(s), k)
                    })
                    .collect();
                scored.sort();
                let n = a["per_repo_limit"].as_u64().map(|n| n as usize);
                let mut per: BTreeMap<String, usize> = BTreeMap::new();
                let want: Vec<GKey> = scored
                    .into_iter()
                    .filter(|(_, k)| {
                        let c = per.entry(k.0.clone()).or_default();
                        *c += 1;
                        n.is_none_or(|n| *c <= n)
                    })
                    .map(|(_, k)| k)
                    .take(a["k"].as_u64().map_or(usize::MAX, |k| k as usize))
                    .collect();
                let (got, _, _) = run_with(&wd, who, &a, Some(RankOpts::with_weights(R1, profile)));
                assert_eq!(got, want, "{tag}: r1 through the engine");
                // `search_ranked1`: ranked without `order`, `r1`, no
                // category label.
                let v = call(&ranked1, who, &a);
                assert_eq!(keys(&v), want, "{tag}: search_ranked1");
                assert_eq!(
                    v["rank"],
                    json!({"profile": profile.as_str(), "version": "r1"}),
                    "{tag}"
                );
                compared += want.len();
            }
        }
    }
    assert!(compared > 100, "{compared}");
}

/// A core over `wd`'s index on `arm`, with the visibility of
/// [`core_on`] and unlimited budgets; `rank_eval` served when `eval`.
fn arm_core(wd: &World, arm: Arm, eval: bool) -> Core {
    arm_core_with(
        wd,
        arm,
        eval,
        Budgets {
            response_bytes: usize::MAX / 2,
            line_bytes: usize::MAX / 2,
            ..Budgets::parity()
        },
    )
}

/// [`arm_core`] under `budgets` (wall time off).
fn arm_core_with(wd: &World, arm: Arm, eval: bool, budgets: Budgets) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    let vis =
        RefSetVisibility::from_rules([("all", &["*/*"][..]), ("bob", BOB)], clock.now()).unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(wd.snap.clone())),
        Arc::new(vis),
        clock,
        CoreConfig {
            budgets: budgets.without_wall_time(),
            toolset: Toolset::new(arm, None).unwrap(),
            rank: RankConfig {
                eval_variants: eval,
                ..RankConfig::default()
            },
            ..Default::default()
        },
    )
}

/// `search_code` through the agent transport (`/v1`, MCP), as an agent
/// sends it.
fn agent(core: &Core, who: &str, a: &Value) -> Value {
    tools::call_as(
        core,
        &Principal::user(who),
        "search_code",
        a,
        CancelToken::new(),
        false,
    )
    .unwrap_or_else(|e| panic!("{a}: {}", e.to_json()))
    .structured
}

/// What both arms must agree on: every row (the default arm's `category`
/// label removed: `search_ranked1`'s rows never carry it, §8.6), the
/// counts, `complete`, `exact_topk`, the truncation kind, and the rank
/// block's profile and version. Not compared: the cursor and the hint
/// that names it (the frozen arm has no cursors), and `rank.eval`.
fn agreed(v: &Value) -> Value {
    let rows: Vec<Value> = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let mut r = r.clone();
            r.as_object_mut().unwrap().remove("category");
            r
        })
        .collect();
    json!({
        "results": rows,
        "complete": v["complete"],
        "exact_topk": v["exact_topk"],
        "kind": v["truncation_reason"]["kind"],
        "order": v["order"],
        "profile": v["rank"]["profile"],
        "version": v["rank"]["version"],
    })
}

/// R36: the default arm's `rank_eval: {"weights": "r1"}` is the frozen
/// arm `search_ranked1`, request for request, on random worlds with and
/// without nav, for a caller who sees everything (`auto` gives `open`)
/// and a restricted one (`strict`), with `per_repo_limit`, `k`, `files`
/// and scopes; both equal the independent `r1` reference ranker. Forced
/// `strict` and forced `open` give the same rows (`r1` has no `open`-only
/// input). BM25 alone over `r1` equals the reference's `r1` BM25 in both
/// profiles. Controls, so the equalities are not vacuous: on some draws
/// the default arm's own order (`r2`) differs from `r1`'s, and `r2`'s BM25
/// alone under `open` differs from `r1`'s.
#[test]
fn the_r1_variant_equals_search_ranked1() {
    let seed = seed() ^ 0x0036;
    let (mut compared, mut r2_differs, mut bm25_differs) = (0, 0, 0);
    for wi in 0..4u64 {
        // Odd seeds build nav: two worlds of each.
        let wd = random_world(seed.wrapping_add(wi));
        let frozen = arm_core(&wd, Arm::SearchRanked1, false);
        let default = arm_core(&wd, Arm::Default, true);
        let mut rng = ChaCha8Rng::seed_from_u64(seed.wrapping_add(wi * 7_919));
        for i in 0..30 {
            let (a, atoms) = draw(&mut rng);
            for (who, profile) in [("all", Profile::Open), ("bob", Profile::Strict)] {
                let tag = format!("world {wi} case {i} {who} {a}");
                let call_default = |eval: Option<Value>| {
                    let mut q = a.clone();
                    q["order"] = json!("rank");
                    if let Some(e) = eval {
                        q["rank_eval"] = e;
                    }
                    agent(&default, who, &q)
                };
                let want = reference_top(&wd, who, &a, &atoms, &R1, profile);
                let f = agent(&frozen, who, &a);
                assert_eq!(
                    keys(&f),
                    want,
                    "{tag}: search_ranked1 against the reference"
                );
                assert_eq!(
                    f["rank"],
                    json!({"profile": profile.as_str(), "version": "r1"})
                );
                let forced: &[Option<&str>] = if who == "all" {
                    &[None, Some("strict"), Some("open")]
                } else {
                    &[None, Some("strict")]
                };
                for p in forced {
                    let mut eval = json!({"weights": "r1"});
                    if let Some(p) = p {
                        eval["profile"] = json!(p);
                    }
                    let g = call_default(Some(eval.clone()));
                    assert_eq!(g["rank"]["eval"], eval, "{tag}");
                    let mut want_env = agreed(&f);
                    if let Some(p) = p {
                        want_env["profile"] = json!(p);
                    }
                    assert_eq!(
                        agreed(&g),
                        want_env,
                        "{tag}: r1 {p:?} against search_ranked1"
                    );
                    compared += want.len();
                }
                // BM25 alone over `r1`, both profiles: the `r1` BM25
                // reference, which under `open` reads nothing more.
                let w = ScoreVariant::Bm25.weights(R1);
                let want_bm = reference_top(&wd, who, &a, &atoms, &w, Profile::Strict);
                assert_eq!(
                    reference_top(&wd, who, &a, &atoms, &w, profile),
                    want_bm,
                    "{tag}"
                );
                let g = call_default(Some(json!({"weights": "r1", "score": "bm25"})));
                assert_eq!(keys(&g), want_bm, "{tag}: bm25 over r1");
                assert_eq!(g["rank"]["version"], json!("r1"));
                // Controls.
                r2_differs += usize::from(keys(&call_default(None)) != want);
                if who == "all" {
                    let b2 = call_default(Some(json!({"score": "bm25"})));
                    assert_eq!(b2["rank"]["version"], json!("r2"));
                    bm25_differs += usize::from(keys(&b2) != want_bm);
                }
            }
        }
    }
    assert!(compared > 200, "{compared}");
    assert!(
        r2_differs > 0,
        "r2 never differed from r1: the comparison is vacuous"
    );
    assert!(
        bm25_differs > 0,
        "r2's BM25 under open never differed from r1's"
    );
}

/// An answer with what a pin may change taken out: `rank.eval` (the echo
/// of the selection), and the cursor and snapshot token, which are random
/// per lease and per answer; everything else (rows, counts, `complete`,
/// `exact_topk`, the truncation, the generation, `rank.profile` and
/// `rank.version`) must be equal.
fn unpinned_view(v: &Value) -> Value {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("cursor");
        o.remove("snapshot");
    }
    if let Some(r) = v["rank"].as_object_mut() {
        r.remove("eval");
    }
    v
}

/// R38: on the default arm, `rank_eval: {"weights": "r2"}` is the request
/// without the pin, on random worlds with and without nav, for a caller
/// who sees everything (`auto` gives `open`, so the `open`-only inputs
/// are read) and a restricted one (`strict`), with `per_repo_limit`, `k`,
/// `files` and scopes, unlimited and under a small response cap (so cap
/// truncation and cursors occur): the whole answer but `rank.eval`, the
/// cursor and the snapshot token, and the next page reached through each
/// one's own cursor. Also: forced `strict` / `open` pinned equal the same
/// forced profile unpinned, and BM25 alone and no-definition pinned equal
/// them unpinned. Controls, so the equalities are not vacuous: `r2`
/// differs from `r1` on some draws, `open` from `strict` for the caller
/// who sees everything, and (on nav worlds) the definition term moves
/// some answers; cap-truncated pages with cursors occurred.
#[test]
fn the_pinned_r2_table_equals_the_unpinned_one() {
    let seed = seed() ^ 0x0038;
    let (mut compared, mut paged) = (0, 0);
    let (mut r1_differs, mut open_differs, mut def_differs) = (0, 0, 0);
    for wi in 0..4u64 {
        // Odd seeds build nav: two worlds of each.
        let wd = random_world(seed.wrapping_add(wi));
        let roomy = arm_core(&wd, Arm::Default, true);
        let capped = arm_core_with(
            &wd,
            Arm::Default,
            true,
            Budgets {
                response_bytes: 1_500,
                ..Budgets::parity()
            },
        );
        let mut rng = ChaCha8Rng::seed_from_u64(seed.wrapping_add(wi * 7_919));
        for i in 0..30 {
            let (a, _) = draw(&mut rng);
            for (who, profile) in [("all", Profile::Open), ("bob", Profile::Strict)] {
                for (ci, core) in [&roomy, &capped].into_iter().enumerate() {
                    let tag = format!("world {wi} case {i} core {ci} {who} {a}");
                    let ask = |eval: Option<Value>, cursor: Option<&Value>| {
                        let mut q = a.clone();
                        q["order"] = json!("rank");
                        if let Some(e) = eval {
                            q["rank_eval"] = e;
                        }
                        if let Some(c) = cursor {
                            q["cursor"] = c.clone();
                        }
                        agent(core, who, &q)
                    };
                    let forced: &[Option<&str>] = if who == "all" {
                        &[None, Some("strict"), Some("open")]
                    } else {
                        &[None, Some("strict")]
                    };
                    for score in [None, Some("bm25"), Some("no_definition")] {
                        for p in forced {
                            let mut unpinned = json!({});
                            if let Some(s) = score {
                                unpinned["score"] = json!(s);
                            }
                            if let Some(p) = p {
                                unpinned["profile"] = json!(p);
                            }
                            let mut pinned = unpinned.clone();
                            pinned["weights"] = json!("r2");
                            let u_eval = (unpinned != json!({})).then(|| unpinned.clone());
                            let u = ask(u_eval.clone(), None);
                            let g = ask(Some(pinned.clone()), None);
                            assert_eq!(g["rank"]["eval"], pinned, "{tag}");
                            assert_eq!(g["rank"]["version"], json!("r2"), "{tag}");
                            assert_eq!(
                                g["rank"]["profile"],
                                json!(p.unwrap_or(profile.as_str())),
                                "{tag}"
                            );
                            assert_eq!(unpinned_view(&g), unpinned_view(&u), "{tag} {pinned}");
                            assert_eq!(g.get("cursor").is_some(), u.get("cursor").is_some());
                            compared += 1;
                            // The next page, each through its own cursor.
                            if let (Some(gc), Some(uc)) = (g.get("cursor"), u.get("cursor")) {
                                let g2 = ask(Some(pinned.clone()), Some(gc));
                                let u2 = ask(u_eval, Some(uc));
                                assert_eq!(g2["rank"], g["rank"], "{tag}");
                                assert_eq!(
                                    unpinned_view(&g2),
                                    unpinned_view(&u2),
                                    "{tag} {pinned}: next page"
                                );
                                paged += 1;
                            }
                        }
                    }
                    if ci == 0 {
                        let full = ask(Some(json!({"weights": "r2"})), None);
                        let r1 = ask(Some(json!({"weights": "r1"})), None);
                        r1_differs += usize::from(keys(&full) != keys(&r1));
                        let nodef = ask(
                            Some(json!({"weights": "r2", "score": "no_definition"})),
                            None,
                        );
                        def_differs += usize::from(keys(&full) != keys(&nodef));
                        if who == "all" {
                            let strict =
                                ask(Some(json!({"weights": "r2", "profile": "strict"})), None);
                            open_differs += usize::from(keys(&full) != keys(&strict));
                        }
                    }
                }
            }
        }
    }
    assert!(compared > 1_000, "{compared}");
    assert!(paged > 20, "too few cursors were followed: {paged}");
    assert!(r1_differs > 0, "r2 never differed from r1: vacuous");
    assert!(open_differs > 0, "open never differed from strict: vacuous");
    assert!(def_differs > 0, "the definition term never moved an answer");
}

#[path = "support/rank_t0.rs"]
mod t0;
