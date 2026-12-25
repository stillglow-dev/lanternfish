//! `search_sets` (design agent-tools §3, §6).
//!
//! - **rg oracle (fixtures).** For pairs of terms, four expression shapes,
//!   `within: ref|repo|file` and default/all refs, the matched rows equal
//!   the rows that per-(repo, ref) sets derived from `RgOracle` make true
//!   (evaluated two-valued by an independent evaluator here), less the
//!   unknown rows; every rg-true row is matched or unknown (zero false
//!   negatives); every unknown row is justified (`path_only_in_scope`);
//!   per-term `holds`, counts and the `first` evidence line agree with rg.
//!   Run for alice (everything) and for bob against rg on his visible-only
//!   manifest.
//! - **Leaks.** bob's whole responses on the full index (and graph) with
//!   `RefSetVisibility` equal the responses on an index and graph built from
//!   his visible refs only, after numbering snapshot and cursor tokens:
//!   fixtures (a hidden fork that matches A or B, a hidden branch) and a
//!   synthetic corpus (a hidden repo matching A, B and a dep term, a hidden
//!   `scope.repos` entry, a hidden ref, small budgets, paging walks), plus a
//!   taint scan.
//! - **Asymmetry.** Text only in a file over the size cap is unknown, never
//!   false (so `NOT A` never matches it); a budget cut in the middle of B for
//!   `A AND NOT B` is unknown, deterministic, and flagged `budget`.
//! - **T0** (`--ignored`, needs `LF_T0_MANIFEST`, `LF_T0_INDEX`,
//!   `LF_T0_RG`): the rg oracle over the existing T0 index.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/golden.rs"]
mod golden;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use corpus::{RepoSpec, build_graph, build_index, make_corpus, restrict};
use golden::check_golden;
use lanternfish_core::fixtures;
use lanternfish_core::{Engine, Hit, Manifest, Query, QueryClass, SearchOpts};
use lanternfish_index::SpikeEngine;
use lanternfish_oracle::RgOracle;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::sets;
use lanternfish_server::snapshot::{IndexSnapshot, RepoInfo, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::trees::{MirrorTrees, NotListed, TreeListing, TreeSource};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use serde_json::{Value, json};

fn t0() -> std::time::SystemTime {
    ManualClock::fixed().now()
}

// ===================================================================
// Shared helpers
// ===================================================================

/// Number snapshot and cursor tokens by first appearance across `answers`.
fn normalize(answers: &[Value]) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut note = |t: &str| {
        if !seen.contains_key(t) {
            seen.insert(t.to_string(), seen.len());
            tokens.push(t.to_string());
        }
    };
    for a in answers {
        let s = a.to_string();
        for prefix in ["lfs1.", "lfc1."] {
            let mut rest = s.as_str();
            while let Some(i) = rest.find(prefix) {
                let tail = &rest[i..];
                let end = tail
                    .find(|c: char| {
                        !(c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
                    })
                    .unwrap_or(tail.len());
                note(&tail[..end]);
                rest = &tail[end..];
            }
        }
    }
    answers
        .iter()
        .map(|a| {
            let mut s = a.to_string();
            for (i, t) in tokens.iter().enumerate() {
                s = s.replace(t.as_str(), &format!("<token {i}>"));
            }
            s
        })
        .collect()
}

fn rows_of<'a>(env: &'a Value, bucket: &str) -> &'a [Value] {
    env["results"][bucket]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| panic!("no results.{bucket}: {env}"))
}

/// `(repo, full ref)` of a row (`ref` empty for `within: repo`).
fn row_key(r: &Value) -> (String, String) {
    (
        r["repo"].as_str().unwrap().to_string(),
        r.get("ref")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    )
}

/// Parse `repo@shortref:path#Lline: text` into `(repo, shortref, path, line)`.
fn parse_first(s: &str) -> (String, String, String, u64) {
    let (at, rest) = s.split_once(':').unwrap();
    let (repo, rf) = at.split_once('@').unwrap();
    let (path, rest) = rest.split_once("#L").unwrap();
    let line = rest.split(':').next().unwrap().parse().unwrap();
    (repo.into(), rf.into(), path.into(), line)
}

fn short(rf: &str) -> &str {
    rf.strip_prefix("refs/heads/").unwrap_or(rf)
}

// ===================================================================
// Fixtures + rg oracle
// ===================================================================

struct FxBuilt {
    manifest: Manifest,
    snap: Arc<dyn IndexSnapshot>,
    rg: RgOracle,
}

struct Fx {
    _dir: tempfile::TempDir,
    full: FxBuilt,
    bob: FxBuilt,
}

const FX_BOB: &[&str] = &[
    "fixtures/*",
    "!fixtures/alpha-fork",
    "!fixtures/alpha@refs/heads/feature-x",
];

fn fx_bob_sees(repo: &str, rf: &str) -> bool {
    repo.starts_with("fixtures/")
        && repo != "fixtures/alpha-fork"
        && !(repo == "fixtures/alpha" && rf == "refs/heads/feature-x")
}

fn fx_build(m: &Manifest, dir: &Path) -> FxBuilt {
    let idx = dir.join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(m, &idx).unwrap();
    let snap = SpikeSnapshot::open(m, &idx, 1).unwrap();
    let rg_dir = dir.join("rg");
    std::fs::create_dir_all(&rg_dir).unwrap();
    let mut rg = RgOracle::legacy_d2();
    rg.index(m, &rg_dir).unwrap();
    FxBuilt {
        manifest: m.clone(),
        snap: Arc::new(snap),
        rg,
    }
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = fixtures::build(&dir.path().join("fixtures")).unwrap();
        Fx {
            full: fx_build(&m, &dir.path().join("full")),
            bob: fx_build(&restrict(&m, fx_bob_sees), &dir.path().join("bob")),
            _dir: dir,
        }
    })
}

fn plain_core(snap: &Arc<dyn IndexSnapshot>, vis: Arc<dyn Visibility>, budgets: Budgets) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        vis,
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            budgets,
            ..Default::default()
        },
    )
}

/// `search_sets` without a graph (fixtures have none).
fn sets_call(core: &Core, who: &str, args: &Value) -> Value {
    match sets::call(core, None, &Principal::user(who), args, CancelToken::new()) {
        Ok(v) => v,
        Err(e) => json!({"error": e.to_json()}),
    }
}

/// A content term.
#[derive(Clone, Copy)]
struct Pat {
    p: &'static str,
    re: bool,
    cs: bool,
}

const PATS: [Pat; 7] = [
    Pat {
        p: "retries",
        re: false,
        cs: false,
    },
    Pat {
        p: "feature",
        re: false,
        cs: false,
    },
    Pat {
        p: "func",
        re: false,
        cs: true,
    },
    Pat {
        p: "Handler",
        re: false,
        cs: true,
    },
    Pat {
        p: "TOO_LARGE_MARKER",
        re: false,
        cs: true,
    },
    Pat {
        p: "[A-Z_]+_MARKER",
        re: true,
        cs: true,
    },
    Pat {
        p: "package",
        re: false,
        cs: true,
    },
];

fn term_json(t: Pat) -> Value {
    json!({"query": t.p, "regex": t.re, "case_sensitive": t.cs})
}

type HitKey = (String, String, String, u64);

/// rg hits of a term: `(repo, ref, path, line)`.
fn rg_hits(b: &FxBuilt, t: Pat) -> BTreeSet<HitKey> {
    let q = Query {
        id: "t".into(),
        class: QueryClass::C1,
        pattern: t.p.into(),
        is_regex: t.re,
        case_sensitive: t.cs,
        filters: Default::default(),
        k: None,
    };
    let hits: Vec<Hit> = b.rg.search(&q, &SearchOpts::exhaustive()).unwrap().hits;
    hits.into_iter()
        .map(|h| (h.repo, h.ref_name, h.path, h.line_number))
        .collect()
}

/// An expression shape: the `expr` text, how many terms, and an
/// independent two-valued evaluator.
struct Shape {
    expr: &'static str,
    terms: usize,
    eval: fn(&[bool]) -> bool,
    file_ok: bool,
}

const SHAPES: [Shape; 4] = [
    Shape {
        expr: "A AND NOT B",
        terms: 2,
        eval: |t| t[0] && !t[1],
        file_ok: true,
    },
    Shape {
        expr: "A OR B",
        terms: 2,
        eval: |t| t[0] || t[1],
        file_ok: true,
    },
    Shape {
        expr: "A B",
        terms: 2,
        eval: |t| t[0] && t[1],
        file_ok: true,
    },
    Shape {
        expr: "NOT A",
        terms: 1,
        eval: |t| !t[0],
        file_ok: false,
    },
];

/// The universe of a manifest: `(repo, ref)` in canonical order.
fn universe(m: &Manifest, all_refs: bool) -> Vec<(String, String)> {
    let mut v = Vec::new();
    for r in &m.repos {
        for rf in &r.refs {
            if all_refs || rf.name == r.default_branch {
                v.push((r.repo_id.clone(), rf.name.clone()));
            }
        }
    }
    v.sort_by(|a, b| (a.0.as_bytes(), a.1.as_bytes()).cmp(&(b.0.as_bytes(), b.1.as_bytes())));
    v
}

/// Check one answer against rg truth. `within` is `ref`, `repo` or `file`.
fn check_oracle(
    ctxt: &str,
    env: &Value,
    b: &FxBuilt,
    pats: &[Pat],
    shape: &Shape,
    within: &str,
    all_refs: bool,
) {
    assert!(env.get("error").is_none(), "{ctxt}: {env}");
    let names = ["A", "B"];
    let u = universe(&b.manifest, all_refs);
    let hits: Vec<BTreeSet<HitKey>> = pats.iter().map(|p| rg_hits(b, *p)).collect();
    let in_ref = |t: usize, repo: &str, rf: &str| {
        hits[t]
            .iter()
            .filter(|h| h.0 == repo && h.1 == rf)
            .collect::<Vec<_>>()
    };
    // Expected rows: key -> per-term truth (ref/repo), or the formula's
    // matching (path, line)s (file).
    let mut truth: BTreeMap<(String, String), bool> = BTreeMap::new();
    let mut term_truth: BTreeMap<(String, String), Vec<bool>> = BTreeMap::new();
    let mut file_lines: BTreeMap<(String, String), BTreeSet<(String, u64)>> = BTreeMap::new();
    match within {
        "ref" => {
            for (repo, rf) in &u {
                let tv: Vec<bool> = (0..pats.len())
                    .map(|t| !in_ref(t, repo, rf).is_empty())
                    .collect();
                truth.insert((repo.clone(), rf.clone()), (shape.eval)(&tv));
                term_truth.insert((repo.clone(), rf.clone()), tv);
            }
        }
        "repo" => {
            let repos: BTreeSet<&String> = u.iter().map(|(r, _)| r).collect();
            for repo in repos {
                let tv: Vec<bool> = (0..pats.len())
                    .map(|t| {
                        u.iter()
                            .filter(|(r, _)| r == repo)
                            .any(|(r, f)| !in_ref(t, r, f).is_empty())
                    })
                    .collect();
                truth.insert((repo.clone(), String::new()), (shape.eval)(&tv));
                term_truth.insert((repo.clone(), String::new()), tv);
            }
        }
        _ => {
            for (repo, rf) in &u {
                let mut per_path: BTreeMap<&str, Vec<BTreeSet<u64>>> = BTreeMap::new();
                for t in 0..pats.len() {
                    for h in in_ref(t, repo, rf) {
                        per_path
                            .entry(h.2.as_str())
                            .or_insert_with(|| vec![BTreeSet::new(); pats.len()])[t]
                            .insert(h.3);
                    }
                }
                let mut lines = BTreeSet::new();
                for (path, ls) in &per_path {
                    let tv: Vec<bool> = ls.iter().map(|s| !s.is_empty()).collect();
                    if (shape.eval)(&tv) {
                        // Positive atoms: A always; B only when not negated.
                        let positive: &[usize] = if shape.expr.contains("NOT B") {
                            &[0]
                        } else {
                            &[0, 1]
                        };
                        for &t in positive {
                            if t < ls.len() {
                                for l in &ls[t] {
                                    lines.insert((path.to_string(), *l));
                                }
                            }
                        }
                    }
                }
                truth.insert((repo.clone(), rf.clone()), !lines.is_empty());
                file_lines.insert((repo.clone(), rf.clone()), lines);
            }
        }
    }
    let matched: BTreeMap<(String, String), &Value> = rows_of(env, "matched")
        .iter()
        .map(|r| (row_key(r), r))
        .collect();
    let unknown: BTreeMap<(String, String), &Value> = rows_of(env, "unknown")
        .iter()
        .map(|r| (row_key(r), r))
        .collect();
    let r = &env["results"];
    assert_eq!(r["universe"], json!(truth.len()), "{ctxt}: universe");
    assert_eq!(r["matched_total"], json!(matched.len()), "{ctxt}");
    assert_eq!(r["unknown_total"], json!(unknown.len()), "{ctxt}");
    for (k, row) in &matched {
        assert!(truth[k], "{ctxt}: {k:?} matched but rg says false: {row}");
        assert!(!unknown.contains_key(k), "{ctxt}: {k:?} in both buckets");
    }
    for (k, t) in &truth {
        if *t {
            assert!(
                matched.contains_key(k) || unknown.contains_key(k),
                "{ctxt}: FALSE NEGATIVE {k:?} is true by rg but neither matched nor unknown"
            );
        }
    }
    // Every unknown row is justified, and only by path-only files (the
    // parity budgets never cut).
    for (k, row) in &unknown {
        let whys: Vec<&str> = match row.get("terms").and_then(Value::as_object) {
            Some(m) => m.values().filter_map(|t| t["why"].as_str()).collect(),
            None => row["why"].as_str().into_iter().collect(),
        };
        assert!(!whys.is_empty(), "{ctxt}: unjustified unknown {k:?}: {row}");
        assert!(
            whys.iter().all(|w| *w == "path_only_in_scope"),
            "{ctxt}: {k:?}: {row}"
        );
        // Only the edge repo holds blocking path-only files (over the cap,
        // LFS, a non-UTF-8 path): nothing else may be left unknown.
        assert!(
            k.0 == "fixtures/edge" || ctxt.starts_with("T0"),
            "{ctxt}: {k:?} unknown outside the edge repo: {row}"
        );
    }
    // Terms, counts and first evidence of the matched rows.
    for (k, row) in &matched {
        if within == "file" {
            let lines = &file_lines[k];
            let (p, l) = lines.iter().next().unwrap();
            let (fr, ff, fp, fl) = parse_first(row["first"].as_str().unwrap());
            assert_eq!(
                (fr.as_str(), ff.as_str(), fp.as_str(), fl),
                (k.0.as_str(), short(&k.1), p.as_str(), *l),
                "{ctxt}: first"
            );
            let files: BTreeSet<&String> = lines.iter().map(|(p, _)| p).collect();
            assert_eq!(row["files"], json!(files.len()), "{ctxt}: {k:?} files");
            assert_eq!(row["lines"], json!(lines.len()), "{ctxt}: {k:?} lines");
            continue;
        }
        let tv = &term_truth[k];
        for (t, name) in names.iter().enumerate().take(pats.len()) {
            let o = &row["terms"][*name];
            match &o["holds"] {
                Value::Bool(h) => assert_eq!(*h, tv[t], "{ctxt}: {k:?} {name}"),
                other => assert_eq!(other, "unknown", "{ctxt}"),
            }
            if o["holds"] != json!(true) {
                continue;
            }
            let refs: Vec<&(String, String)> = u
                .iter()
                .filter(|(r, f)| *r == k.0 && (within == "repo" || *f == k.1))
                .collect();
            let first_ref = refs
                .iter()
                .find(|(r, f)| !in_ref(t, r, f).is_empty())
                .unwrap();
            let want = in_ref(t, &first_ref.0, &first_ref.1)
                .into_iter()
                .map(|h| (h.2.clone(), h.3))
                .min()
                .unwrap();
            let (fr, ff, fp, fl) = parse_first(o["first"].as_str().unwrap());
            assert_eq!(
                (fr.as_str(), ff.as_str(), fp.as_str(), fl),
                (k.0.as_str(), short(&first_ref.1), want.0.as_str(), want.1),
                "{ctxt}: {name} first"
            );
            let all: Vec<&HitKey> = refs.iter().flat_map(|(r, f)| in_ref(t, r, f)).collect();
            let files: BTreeSet<(&String, &String)> = all.iter().map(|h| (&h.1, &h.2)).collect();
            assert_eq!(o["lines"], json!(all.len()), "{ctxt}: {name} lines");
            assert_eq!(o["files"], json!(files.len()), "{ctxt}: {name} files");
        }
    }
}

fn oracle_args(pats: &[Pat], shape: &Shape, within: &str, all_refs: bool) -> Value {
    let names = ["A", "B"];
    let terms: serde_json::Map<String, Value> = pats
        .iter()
        .enumerate()
        .map(|(i, p)| (names[i].to_string(), term_json(*p)))
        .collect();
    let mut a = json!({
        "terms": terms, "expr": shape.expr, "within": within,
        "counts": true, "limit": 1000, "response_format": "detailed",
    });
    if all_refs {
        a["refs"] = json!(["refs/**"]);
    }
    a
}

fn oracle_cases() -> Vec<(Vec<Pat>, &'static Shape, &'static str, bool)> {
    let mut v = Vec::new();
    for shape in &SHAPES {
        for (i, a) in PATS.iter().enumerate() {
            let partners: Vec<Option<&Pat>> = if shape.terms == 1 {
                vec![None]
            } else {
                PATS.iter()
                    .enumerate()
                    .filter(|(j, _)| *j != i)
                    .map(|(_, b)| Some(b))
                    .collect()
            };
            for b in partners {
                let pats: Vec<Pat> = std::iter::once(*a).chain(b.copied()).collect();
                for within in ["ref", "repo", "file"] {
                    if within == "file" && !shape.file_ok {
                        continue;
                    }
                    for all_refs in [false, true] {
                        v.push((pats.clone(), shape, within, all_refs));
                    }
                }
            }
        }
    }
    v
}

#[test]
fn matched_rows_equal_rg_sets_with_zero_false_negatives() {
    let f = fx();
    let core = plain_core(
        &f.full.snap,
        Arc::new(AllVisible::new(t0())),
        Budgets::parity(),
    );
    let mut unknown_seen = 0;
    for (pats, shape, within, all_refs) in oracle_cases() {
        let a = oracle_args(&pats, shape, within, all_refs);
        let env = sets_call(&core, "alice", &a);
        let ctxt = format!(
            "alice {} {within} all={all_refs} {:?}",
            shape.expr,
            pats.iter().map(|p| p.p).collect::<Vec<_>>()
        );
        check_oracle(&ctxt, &env, &f.full, &pats, shape, within, all_refs);
        unknown_seen += rows_of(&env, "unknown").len();
    }
    // The fixture's edge repo has a file over the size cap, an LFS pointer
    // and a non-UTF-8 path: some rows must be unknown, never false.
    assert!(unknown_seen > 0);
}

#[test]
fn bob_matches_rg_on_his_visible_manifest_and_leaks_nothing() {
    let f = fx();
    let vis = RefSetVisibility::from_rules([("bob", FX_BOB)], t0()).unwrap();
    let a_core = plain_core(&f.full.snap, Arc::new(vis), Budgets::parity());
    let r_core = plain_core(
        &f.bob.snap,
        Arc::new(AllVisible::new(t0())),
        Budgets::parity(),
    );
    let mut a_all = Vec::new();
    let mut r_all = Vec::new();
    for (pats, shape, within, all_refs) in oracle_cases() {
        let a = oracle_args(&pats, shape, within, all_refs);
        let env = sets_call(&a_core, "bob", &a);
        let ctxt = format!("bob {} {within} all={all_refs}", shape.expr);
        check_oracle(&ctxt, &env, &f.bob, &pats, shape, within, all_refs);
        a_all.push(env);
        r_all.push(sets_call(&r_core, "bob", &a));
    }
    let (na, nr) = (normalize(&a_all), normalize(&r_all));
    for (i, (x, y)) in na.iter().zip(&nr).enumerate() {
        assert_eq!(
            x, y,
            "case {i}: full index differs from the visible-only index"
        );
    }
    for s in &na {
        assert!(!s.contains("alpha-fork") && !s.contains("feature-x"), "{s}");
    }
}

// ===================================================================
// Synthetic corpus (graph, path-only file, hidden repo)
// ===================================================================

fn pom(g: &str, a: &str, deps: &[(&str, &str)]) -> String {
    let d: String = deps
        .iter()
        .map(|(g, a)| {
            format!(
                "\n    <dependency><groupId>{g}</groupId><artifactId>{a}</artifactId><version>1</version></dependency>"
            )
        })
        .collect();
    format!(
        "<project>\n  <groupId>{g}</groupId>\n  <artifactId>{a}</artifactId>\n  <version>1</version>\n  <dependencies>{d}\n  </dependencies>\n</project>\n"
    )
}

fn specs() -> Vec<RepoSpec> {
    let big = format!("{}\nSECRETPHRASE\n", "x".repeat((1 << 20) + 16));
    let app_main = vec![
        ("pom.xml", pom("org.a", "app", &[("org.s", "starter")])),
        (
            "src/App.java",
            "package org.a;\n\nclass App {\n    RetryPolicy policy;\n}\n".to_string(),
        ),
        ("data/huge.txt", big),
        // A large B candidate ahead of every other in canonical order, so a
        // small budget cuts B before it settles anything.
        (
            "src/Big.java",
            format!(
                "// {}\nclass Big {{ CircuitBreaker b; }}\n",
                "y".repeat(4000)
            ),
        ),
    ];
    let mut app_other = app_main.clone();
    app_other.push((
        "src/Cb.java",
        "class Cb {\n    CircuitBreaker breaker;\n}\n".into(),
    ));
    vec![
        ("h/app", "main", vec![("main", app_main), ("other", app_other)]),
        (
            "h/lib",
            "main",
            vec![(
                "main",
                vec![
                    (
                        "build.gradle.kts",
                        "plugins {\n    java\n}\n".to_string(),
                    ),
                    (
                        "src/Lib.java",
                        "class Lib {\n    RetryPolicy r;\n    CircuitBreaker c;\n}\n".into(),
                    ),
                ],
            )],
        ),
        (
            "h/plain",
            "main",
            vec![("main", vec![("README.md", "plain readme\n".to_string())])],
        ),
        (
            "h/hid",
            "main",
            vec![(
                "main",
                vec![
                    ("pom.xml", pom("org.h", "hidlib", &[("org.s", "starter")])),
                    (
                        "src/Hid.java",
                        "class Hid {\n    RetryPolicy hiddenpolicy;\n}\n".into(),
                    ),
                ],
            )],
        ),
        (
            "h/starter",
            "main",
            vec![("main", vec![("pom.xml", pom("org.s", "starter", &[]))])],
        ),
        (
            "h/conv",
            "main",
            vec![(
                "main",
                vec![
                    ("settings.gradle.kts", "rootProject.name = \"conv\"\n".into()),
                    (
                        "build.gradle.kts",
                        "plugins {\n    id(\"acme.conventions\")\n}\n\ndependencies {\n    implementation(\"org.x:y:1.0\")\n}\n".into(),
                    ),
                    (
                        "buildSrc/src/main/kotlin/acme.conventions.gradle.kts",
                        "plugins {\n    java\n}\n".into(),
                    ),
                ],
            )],
        ),
    ]
}

const BOB: &[&str] = &["h/*", "!h/hid", "!h/app@refs/heads/other"];
fn bob_sees(repo: &str, rf: &str) -> bool {
    !(repo == "h/hid" || (repo == "h/app" && rf == "refs/heads/other"))
}
const BOB_TAINT: &[&str] = &[
    "h/hid",
    "hiddenpolicy",
    "Hid.java",
    "org.h",
    "refs/heads/other",
    "@other",
    "Cb.java",
];

struct Side {
    snap: Arc<dyn IndexSnapshot>,
    graph: PathBuf,
}

struct Sc {
    _dir: tempfile::TempDir,
    full: Side,
    bob: Side,
}

fn sc() -> &'static Sc {
    static F: OnceLock<Sc> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = make_corpus(&dir.path().join("mirrors"), "setsfix", specs());
        let side = |m: &Manifest, name: &str| Side {
            snap: build_index(m, &dir.path().join(format!("idx-{name}"))),
            graph: build_graph(m, &dir.path().join(format!("{name}.db"))),
        };
        Sc {
            full: side(&m, "full"),
            bob: side(&restrict(&m, bob_sees), "bob"),
            _dir: dir,
        }
    })
}

fn full_core(side: &Side, vis: Arc<dyn Visibility>, budgets: Budgets) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(side.snap.clone())),
        vis,
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Full, Some(DepsDb::open(&side.graph).unwrap())).unwrap(),
            budgets,
            ..Default::default()
        },
    )
}

fn alice_core(budgets: Budgets) -> Core {
    full_core(&sc().full, Arc::new(AllVisible::new(t0())), budgets)
}

fn bob_a(budgets: Budgets) -> Core {
    let vis = RefSetVisibility::from_rules([("bob", BOB)], t0()).unwrap();
    full_core(&sc().full, Arc::new(vis), budgets)
}

fn bob_r(budgets: Budgets) -> Core {
    full_core(&sc().bob, Arc::new(AllVisible::new(t0())), budgets)
}

/// Through the dispatcher: structured and text.
fn answer(core: &Core, who: &str, args: &Value) -> Value {
    match tools::call(
        core,
        &Principal::user(who),
        "search_sets",
        args,
        CancelToken::new(),
    ) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

fn ok(v: &Value) -> &Value {
    assert!(v.get("ok").is_some(), "{v}");
    &v["ok"]
}

fn keys(env: &Value, bucket: &str) -> Vec<(String, String)> {
    rows_of(env, bucket).iter().map(row_key).collect()
}

fn k(repo: &str, rf: &str) -> (String, String) {
    (repo.into(), rf.into())
}

#[test]
fn text_only_in_a_file_over_the_cap_is_unknown_never_false() {
    let core = alice_core(Budgets::default());
    let a = |expr: &str, path: Option<&str>| {
        let mut a =
            json!({"terms": {"A": {"query": "SECRETPHRASE"}}, "expr": expr, "within": "ref"});
        if let Some(p) = path {
            a["scope"] = json!({"path": p});
        }
        a
    };
    let v = answer(&core, "alice", &a("NOT A", None));
    let env = ok(&v);
    assert!(
        !keys(env, "matched").contains(&k("h/app", "refs/heads/main")),
        "{env}"
    );
    let u = rows_of(env, "unknown");
    let app = u
        .iter()
        .find(|r| row_key(r) == k("h/app", "refs/heads/main"))
        .unwrap();
    assert_eq!(app["terms"]["A"]["why"], "path_only_in_scope");
    assert!(
        env["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["reason"] == "unknown_membership")
    );
    // Others are definitely without it.
    assert!(keys(env, "matched").contains(&k("h/plain", "refs/heads/main")));
    // Out of the scope.path, the big file cannot hide it: definite.
    let v = answer(&core, "alice", &a("NOT A", Some("src/**")));
    assert!(keys(ok(&v), "matched").contains(&k("h/app", "refs/heads/main")));
    assert!(rows_of(ok(&v), "unknown").is_empty());
    // Positive: unknown too, never matched, never dropped.
    let v = answer(&core, "alice", &a("A", None));
    assert!(keys(ok(&v), "matched").is_empty());
    assert_eq!(keys(ok(&v), "unknown"), vec![k("h/app", "refs/heads/main")]);
    assert!(
        v["text"].as_str().unwrap().contains("? unknown"),
        "{}",
        v["text"]
    );
}

#[test]
fn a_budget_cut_in_b_is_unknown_deterministic_and_flagged() {
    let args = json!({
        "terms": {"A": {"query": "RetryPolicy"}, "B": {"query": "CircuitBreaker"}},
        "expr": "A AND NOT B", "within": "ref", "refs": ["refs/**"],
        "scope": {"path": "src/**"},
    });
    let truth = answer(&alice_core(Budgets::parity()), "alice", &args);
    let want: BTreeSet<_> = keys(ok(&truth), "matched").into_iter().collect();
    assert_eq!(want, [k("h/hid", "refs/heads/main")].into(), "{truth}");
    let mut b_cut = false;
    for cap in [1u64, 32, 64, 96, 128, 160, 200, 256, 512, 4096, 1 << 20] {
        let budgets = Budgets {
            verify_bytes_batch: cap,
            ..Budgets::default()
        };
        let core = alice_core(budgets);
        let one = answer(&core, "alice", &args);
        let two = answer(&core, "alice", &args);
        let n = normalize(&[one.clone(), two]);
        assert_eq!(n[0], n[1], "cap {cap}: not deterministic");
        let env = ok(&one);
        let m: BTreeSet<_> = keys(env, "matched").into_iter().collect();
        let u: BTreeSet<_> = keys(env, "unknown").into_iter().collect();
        assert!(m.is_subset(&want), "cap {cap}: over-claim {env}");
        for w in &want {
            assert!(
                m.contains(w) || u.contains(w),
                "cap {cap}: false negative {w:?}"
            );
        }
        let budget_row = rows_of(env, "unknown")
            .iter()
            .any(|r| r["terms"]["A"]["holds"] == json!(true) && r["terms"]["B"]["why"] == "budget");
        b_cut |= budget_row;
        let any_budget = rows_of(env, "unknown").iter().any(|r| {
            r["terms"]
                .as_object()
                .unwrap()
                .values()
                .any(|t| t["why"] == "budget")
        });
        if any_budget {
            assert_eq!(env["complete"], json!(false), "cap {cap}");
            assert_eq!(env["truncation_reason"]["kind"], "budget", "cap {cap}");
            assert!(
                env["skipped"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s["reason"] == "budget")
            );
        }
    }
    assert!(b_cut, "no cap cut B while A was settled");
}

#[test]
fn counts_cut_by_the_budget_are_flagged_as_lower_bounds() {
    // `class` holds in h/app@main's App.java, verified first; its Big.java
    // (4 KB) comes next in canonical order, so a small budget stops the
    // run there: the row is matched, its counts are lower bounds.
    let args = json!({
        "terms": {"A": {"query": "class"}},
        "expr": "A", "within": "ref", "counts": true, "scope": {"path": "src/**"},
    });
    let mut seen = false;
    for cap in [64u64, 128, 160, 200, 256, 512, 1024] {
        let core = alice_core(Budgets {
            verify_bytes_batch: cap,
            ..Budgets::default()
        });
        let v = answer(&core, "alice", &args);
        let env = ok(&v);
        for r in rows_of(env, "matched") {
            for t in r["terms"].as_object().unwrap().values() {
                if t["exact"] == json!(false) {
                    seen = true;
                    assert_eq!(env["complete"], json!(false), "cap {cap}");
                    assert_eq!(env["truncation_reason"]["kind"], "budget");
                    let (repo, rf) = row_key(r);
                    assert!(
                        env["skipped"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|s| s["reason"] == "budget"
                                && s["scope"]["repo"] == json!(repo)
                                && s["scope"]["ref"] == json!(rf)),
                        "cap {cap}: {env}"
                    );
                    assert!(v["text"].as_str().unwrap().contains("(at least)"));
                }
            }
        }
    }
    assert!(seen, "no cap cut a counted term on a matched row");
}

#[test]
fn path_and_dep_terms() {
    let core = alice_core(Budgets::default());
    let v = answer(
        &core,
        "alice",
        &json!({"terms": {"P": {"path": "pom.xml"}, "G": {"path": "**/*.gradle.kts"}},
                "expr": "G AND NOT P", "counts": true}),
    );
    let env = ok(&v);
    assert_eq!(
        keys(env, "matched"),
        vec![k("h/conv", ""), k("h/lib", "")],
        "{env}"
    );
    let lib = &rows_of(env, "matched")[1];
    assert_eq!(lib["terms"]["G"]["first"], "h/lib@main:build.gradle.kts");
    assert_eq!(lib["terms"]["P"]["holds"], json!(false));
    let conv = &rows_of(env, "matched")[0];
    assert_eq!(conv["terms"]["G"]["files"], json!(3), "{conv}");

    let dep = json!({"terms": {"D": {"dep": "maven:org.s:starter", "via": "direct"}}, "expr": "D"});
    let env = answer(&core, "alice", &dep);
    let m = keys(ok(&env), "matched");
    assert_eq!(m, vec![k("h/app", ""), k("h/hid", "")], "{env}");
    let first = rows_of(ok(&env), "matched")[0]["terms"]["D"]["first"]
        .as_str()
        .unwrap();
    assert!(first.starts_with("h/app@main:pom.xml#L"), "{first}");
    // NOT D: the convention-plugin build cannot be complete: unknown, never
    // false (so never matched).
    let mut not_d = dep.clone();
    not_d["expr"] = json!("NOT D");
    let env = answer(&core, "alice", &not_d);
    assert!(
        !keys(ok(&env), "matched").contains(&k("h/conv", "")),
        "{env}"
    );
    assert!(
        keys(ok(&env), "unknown").contains(&k("h/conv", "")),
        "{env}"
    );
    assert!(!keys(ok(&env), "matched").contains(&k("h/app", "")));
    // Mixed: content AND dep AND NOT path.
    let env = answer(
        &core,
        "alice",
        &json!({"terms": {"A": {"query": "RetryPolicy"}, "D": {"dep": "maven:org.s:starter", "via": "direct"},
                          "G": {"path": "**/*.gradle.kts"}},
                "expr": "A AND D AND NOT G"}),
    );
    assert_eq!(
        keys(ok(&env), "matched"),
        vec![k("h/app", ""), k("h/hid", "")],
        "{env}"
    );
}

#[test]
fn within_repo_lifts_terms_before_not() {
    // On refs/**, h/app has `breaker` (Cb.java) on `other` only: at repo level B
    // holds, so `A AND NOT B` must not match h/app (per-ref evaluation
    // then aggregation would). scope.path keeps h/app's file over the
    // size cap out (else B is unknown there).
    let core = alice_core(Budgets::default());
    let env = answer(
        &core,
        "alice",
        &json!({"terms": {"A": {"query": "RetryPolicy"}, "B": {"query": "breaker"}},
                "expr": "A AND NOT B", "refs": ["refs/**"], "scope": {"path": "src/**"}}),
    );
    let m = keys(ok(&env), "matched");
    assert_eq!(m, vec![k("h/hid", ""), k("h/lib", "")], "{env}");
    let env = answer(
        &core,
        "alice",
        &json!({"terms": {"A": {"query": "RetryPolicy"}, "B": {"query": "breaker"}},
                "expr": "A AND NOT B", "refs": ["refs/**"], "within": "ref",
                "scope": {"path": "src/**"}}),
    );
    assert_eq!(
        keys(ok(&env), "matched"),
        vec![
            k("h/app", "refs/heads/main"),
            k("h/hid", "refs/heads/main"),
            k("h/lib", "refs/heads/main")
        ]
    );
}

#[test]
fn pages_concatenate_to_the_whole_answer() {
    let core = alice_core(Budgets::default());
    let base = json!({"terms": {"A": {"query": "class"}, "B": {"query": "SECRETPHRASE"}},
                      "expr": "A OR NOT B", "within": "ref", "refs": ["refs/**"]});
    let whole = answer(&core, "alice", &base);
    let whole = ok(&whole);
    let all: Vec<Value> = rows_of(whole, "matched")
        .iter()
        .chain(rows_of(whole, "unknown"))
        .cloned()
        .collect();
    assert!(all.len() >= 4, "{whole}");
    let mut got = Vec::new();
    let mut a = base.clone();
    a["limit"] = json!(1);
    let mut pages = 0;
    loop {
        let v = answer(&core, "alice", &a);
        let env = ok(&v).clone();
        assert_eq!(
            env["results"]["matched_total"],
            whole["results"]["matched_total"]
        );
        assert_eq!(
            env["results"]["unknown_total"],
            whole["results"]["unknown_total"]
        );
        got.extend(rows_of(&env, "matched").iter().cloned());
        got.extend(rows_of(&env, "unknown").iter().cloned());
        pages += 1;
        match env["results"]["cursor"].as_str() {
            Some(c) => {
                assert_eq!(env["complete"], json!(false));
                assert!(
                    v["text"].as_str().unwrap().contains("cursor: lfc1."),
                    "{}",
                    v["text"]
                );
                a["cursor"] = json!(c);
            }
            None => break,
        }
        assert!(pages < 50);
    }
    assert_eq!(got, all);
    assert_eq!(pages, all.len());
    // A cursor is bound to its arguments.
    let mut first = base.clone();
    first["limit"] = json!(1);
    let p1 = answer(&core, "alice", &first);
    let c = ok(&p1)["results"]["cursor"].as_str().unwrap().to_string();
    let mut changed = base.clone();
    changed["expr"] = json!("A AND NOT B");
    changed["cursor"] = json!(c);
    assert!(answer(&core, "alice", &changed).get("err").is_some());
    // `output: repos` is ids only for matched rows.
    let mut ids = base.clone();
    ids["output"] = json!("repos");
    let v = answer(&core, "alice", &ids);
    assert!(
        rows_of(ok(&v), "matched").iter().all(Value::is_string),
        "{v}"
    );
}

#[test]
fn argument_errors_are_refused_before_any_run() {
    let core = alice_core(Budgets::default());
    let bad = |a: Value| -> String {
        let v = answer(&core, "alice", &a);
        assert!(v.get("err").is_some(), "{a}: {v}");
        v["err"].to_string()
    };
    let q = json!({"query": "x"});
    bad(json!({"terms": {}, "expr": "A"}));
    bad(
        json!({"terms": {"A": q, "B": q, "C": q, "D": q, "E": q, "F": q, "G": q, "H": q, "I": q}, "expr": "A"}),
    );
    assert!(bad(json!({"terms": {"A": q, "B": q}, "expr": "A"})).contains("not used"));
    assert!(bad(json!({"terms": {"AND": q}, "expr": "AND"})).contains("term name"));
    assert!(bad(json!({"terms": {"A": q}, "expr": "A OR C"})).contains("not a term"));
    assert!(bad(json!({"terms": {"A": {"nope": 1}}, "expr": "A"})).contains("needs query"));
    assert!(bad(json!({"terms": {"A": {"dep": "nonsense"}}, "expr": "A"})).contains("term A"));
    assert!(
        bad(json!({"terms": {"A": {"query": "("  , "regex": true}}, "expr": "A"}))
            .contains("term A")
    );
    assert!(
        bad(json!({"terms": {"A": {"path": "x"}}, "expr": "A", "within": "file"}))
            .contains("not a content term")
    );
    assert!(bad(json!({"terms": {"A": {"query": "x", "scope": {"path": "src/**"}}, "B": q}, "expr": "A B", "within": "file"})).contains("own scope.path"));
    assert!(
        bad(json!({"terms": {"A": q}, "expr": "NOT A", "within": "file"})).contains("not negated")
    );
    bad(json!({"terms": {"A": q}, "expr": "A", "limit": 0}));
    bad(json!({"terms": {"A": q}, "expr": "A", "refs": []}));
    // D63: a term's `rev:` is refused, never dropped: the refs of a
    // search_sets call are its own `refs` argument. With or without one.
    for refs in [Value::Null, json!(["refs/**"])] {
        let mut a = json!({"terms": {"A": {"query": "rev:main x", "syntax": "zoekt"}},
                           "expr": "A"});
        if !refs.is_null() {
            a["refs"] = refs;
        }
        let v = answer(&core, "alice", &a);
        assert_eq!(v["err"]["error"]["code"], "unsupported_query", "{v}");
        assert_eq!(
            v["err"]["error"]["detail"], "term A: rev: is not supported in this query",
            "{v}"
        );
    }
    // A ref glob without a namespace: in `refs` the hint names what works
    // there; in a term's `rev:` it does not name a `rev:` that is refused.
    let v = answer(
        &core,
        "alice",
        &json!({"terms": {"A": q}, "expr": "A", "refs": ["release-*"]}),
    );
    assert_eq!(v["err"]["error"]["code"], "invalid_ref", "{v}");
    let hint = v["err"]["error"]["hint"].as_str().unwrap_or_default();
    assert!(hint.contains("`refs/**` is every visible"), "{v}");
    for rev in ["release-*", "!main", "*"] {
        let t = json!({"query": format!("rev:{rev} x"), "syntax": "zoekt"});
        let v = answer(&core, "alice", &json!({"terms": {"A": t}, "expr": "A"}));
        assert_eq!(
            v["err"]["error"]["hint"],
            "drop the rev: term; the refs come from this tool's own arguments",
            "{rev}: {v}"
        );
    }
    // R31, and R6's L3 and L4: a term of a migrated query is refused here as
    // by search_code, with the parser's hint (which gives the term back in
    // quotes), and in quotes it is text.
    let commit = |t: &str| {
        format!(
            "to search for this text, write `\"{t}\"`; commit and diff search is not available \
             on this server's tool set; otherwise drop the term (compare_revisions lists the \
             changes between two refs)"
        )
    };
    for (query, detail, hint) in [
        (
            "context:global x",
            "term A: `context:` is not in the query subset",
            "to search for this text, write `\"context:global\"`; search contexts are not \
             available, so otherwise drop the term and name the repos with repo: terms, or with \
             scope.repos and refs where the call has them"
                .to_string(),
        ),
        (
            "author:alice x",
            "term A: `author:` is not in the query subset",
            commit("author:alice"),
        ),
        (
            "x -m:oMath",
            "term A: `m:` is not in the query subset",
            // The rewrite keeps the `-` (backlog R60).
            commit("m:oMath").replacen("write `\"", "write `-\"", 1),
        ),
        (
            "type:diff x",
            "term A: `type:` is not in the query subset",
            commit("type:diff"),
        ),
        (
            "Repo:x x",
            "term A: `Repo:` is not a field",
            "to search for this text, write `\"Repo:x\"`; field names are lower-case, so for \
             the field write `repo:`"
                .to_string(),
        ),
        // Backlog R40 (D74): a reserved name in another case.
        (
            "Author:alice x",
            "term A: `Author:` is not in the query subset",
            "to search for this text, write `\"Author:alice\"`; field names are lower-case, and \
             `author:` is not in the query subset either"
                .to_string(),
        ),
        // Not sent to a `rev:` that a term refuses.
        (
            "Rev:main x",
            "term A: `Rev:` is not a field",
            "to search for this text, write `\"Rev:main\"`; field names are lower-case, and the \
             field is `rev:` where the call takes it (search_code and explain_query; elsewhere \
             the refs are the call's own)"
                .to_string(),
        ),
        (
            "repo:^h/[a-z]+$@v1 x",
            "term A: `repo:^h/[a-z]+$@v1` names a revision",
            "name the revision apart from repo: (search_code takes a `rev:` term or the refs \
             parameter); to match a repo id that contains `@`, write it as `[@]`"
                .to_string(),
        ),
    ] {
        let v = answer(
            &core,
            "alice",
            &json!({"terms": {"A": {"query": query, "syntax": "zoekt"}}, "expr": "A"}),
        );
        assert_eq!(
            v["err"]["error"],
            json!({"code": "unsupported_query", "detail": detail, "hint": hint}),
            "{query}: {v}"
        );
    }
    for query in [
        "\"author:alice\" x",
        "\"Repo:x\" x",
        "\"context:global\"",
        "message::Kind",
        "message: x",
        "(x or File:)",
    ] {
        let v = answer(
            &core,
            "alice",
            &json!({"terms": {"A": {"query": query, "syntax": "zoekt"}}, "expr": "A"}),
        );
        assert!(v.get("err").is_none(), "{query}: {v}");
    }
    // The same term without `rev:` is accepted.
    let v = answer(
        &core,
        "alice",
        &json!({"terms": {"A": {"query": "repo:x x", "syntax": "zoekt"}}, "expr": "A"}),
    );
    assert!(v.get("err").is_none(), "{v}");
    bad(json!({"terms": {"A": q}, "expr": "A", "bogus": 1}));
}

// ------------------------------------------------------------------ leaks

fn leak_battery() -> Vec<(Value, Budgets)> {
    let q = |s: &str| json!({"query": s});
    let ab = json!({"A": q("RetryPolicy"), "B": q("CircuitBreaker")});
    let mut v: Vec<Value> = Vec::new();
    for within in ["repo", "ref", "file"] {
        for expr in ["A AND NOT B", "A OR B", "A B"] {
            for refs in [None, Some(json!(["refs/**"])), Some(json!(["other"]))] {
                let mut a = json!({"terms": ab, "expr": expr, "within": within, "counts": true});
                if let Some(r) = refs {
                    a["refs"] = r;
                }
                v.push(a);
            }
        }
    }
    for scope in [
        json!(["h/hid"]),
        json!(["h/nosuch"]),
        json!(["h/app", "h/hid"]),
    ] {
        v.push(json!({"terms": ab, "expr": "A AND NOT B", "scope": {"repos": scope}}));
    }
    v.push(json!({"terms": {"A": q("hiddenpolicy")}, "expr": "A"}));
    v.push(json!({"terms": {"A": q("hiddenpolicy")}, "expr": "NOT A", "within": "ref"}));
    v.push(json!({"terms": {"A": q("SECRETPHRASE")}, "expr": "NOT A", "refs": ["refs/**"]}));
    v.push(json!({"terms": {"D": {"dep": "maven:org.s:starter", "via": "direct"}}, "expr": "D"}));
    v.push(
        json!({"terms": {"D": {"dep": "maven:org.s:starter"}}, "expr": "NOT D", "within": "ref"}),
    );
    v.push(json!({"terms": {"D": {"dep": "maven:org.h:hidlib", "via": "direct"}}, "expr": "D OR NOT D"}));
    v.push(json!({"terms": {"P": {"path": "src/*.java"}, "A": q("RetryPolicy")}, "expr": "P AND NOT A", "refs": ["refs/**"]}));
    v.push(json!({"terms": {"P": {"path": "**/Hid.java"}}, "expr": "P OR NOT P"}));
    v.push(
        json!({"terms": ab, "expr": "A OR B", "output": "repos", "response_format": "detailed"}),
    );
    let mut out: Vec<(Value, Budgets)> = v.into_iter().map(|a| (a, Budgets::default())).collect();
    for cap in [1u64, 64, 128, 256] {
        out.push((
            json!({"terms": ab, "expr": "A AND NOT B", "within": "ref", "refs": ["refs/**"]}),
            Budgets {
                verify_bytes_batch: cap,
                ..Budgets::default()
            },
        ));
    }
    out.push((
        json!({"terms": {"G": {"path": "**"}}, "expr": "G", "within": "ref"}),
        Budgets {
            listing_entries: 6,
            ..Budgets::default()
        },
    ));
    out
}

/// One call, or a paging walk (limit 1) when `walk`.
fn run(core: &Core, a: &Value, walk: bool) -> Vec<Value> {
    if !walk {
        return vec![answer(core, "bob", a)];
    }
    let mut a = a.clone();
    a["limit"] = json!(1);
    let mut out = Vec::new();
    for _ in 0..30 {
        let v = answer(core, "bob", &a);
        let next = v["ok"]["results"]["cursor"].as_str().map(str::to_string);
        out.push(v);
        match next {
            Some(c) => a["cursor"] = json!(c),
            None => break,
        }
    }
    out
}

#[test]
fn hidden_equals_absent_on_the_synthetic_corpus() {
    let mut a_all = Vec::new();
    let mut r_all = Vec::new();
    let mut texts = Vec::new();
    for (args, budgets) in leak_battery() {
        let (a_core, r_core) = (bob_a(budgets), bob_r(budgets));
        for walk in [false, true] {
            let a = run(&a_core, &args, walk);
            let r = run(&r_core, &args, walk);
            assert_eq!(a.len(), r.len(), "{args}: page counts differ");
            let (na, nr) = (normalize(&a), normalize(&r));
            assert_eq!(na, nr, "{args} walk={walk}: hidden differs from absent");
            let caller = args.to_string();
            for s in &na {
                for t in BOB_TAINT {
                    if !caller.contains(t) {
                        assert!(!s.contains(t), "{args}: taint {t:?} in {s}");
                    }
                }
            }
            if !walk {
                texts.push(format!(
                    "## {args}\n{}\n",
                    a[0]["text"].as_str().unwrap_or_default()
                ));
            }
            a_all.extend(a);
            r_all.extend(r);
        }
    }
    // A hidden scope.repos entry reads like an absent one.
    let core = bob_a(Budgets::default());
    let ab = json!({"A": {"query": "RetryPolicy"}});
    let hid = answer(
        &core,
        "bob",
        &json!({"terms": ab, "expr": "A", "scope": {"repos": ["h/hid"]}}),
    );
    let none = answer(
        &core,
        "bob",
        &json!({"terms": ab, "expr": "A", "scope": {"repos": ["h/zzz"]}}),
    );
    let n = normalize(&[hid, none]);
    assert_eq!(n[0].replace("h/hid", "h/zzz"), n[1]);
    let joined = normalize(&[json!(texts.join("\n"))]).remove(0);
    let text: String = serde_json::from_str(&joined).unwrap();
    check_golden("search_sets_concise.txt", &text);
}

// ===================================================================
// T0 (manual)
// ===================================================================

#[test]
#[ignore = "needs LF_T0_MANIFEST, LF_T0_INDEX and LF_T0_RG"]
fn t0_matches_rg_sets() {
    let var = |k: &str| PathBuf::from(std::env::var(k).unwrap_or_else(|_| panic!("set {k}")));
    let m = Manifest::load(var("LF_T0_MANIFEST")).unwrap();
    let snap: Arc<dyn IndexSnapshot> =
        Arc::new(SpikeSnapshot::open(&m, &var("LF_T0_INDEX"), 1).unwrap());
    let mut rg = RgOracle::legacy_d2();
    rg.open(&m, &var("LF_T0_RG")).unwrap();
    let b = FxBuilt {
        manifest: m,
        snap: snap.clone(),
        rg,
    };
    let core = plain_core(&snap, Arc::new(AllVisible::new(t0())), Budgets::parity());
    let pats = [
        Pat {
            p: "CircuitBreaker",
            re: false,
            cs: true,
        },
        Pat {
            p: "deprecated",
            re: false,
            cs: false,
        },
        Pat {
            p: "TODO",
            re: false,
            cs: true,
        },
        Pat {
            p: "func [A-Z][a-zA-Z]*Handler\\(",
            re: true,
            cs: true,
        },
    ];
    for (i, a) in pats.iter().enumerate() {
        for bb in pats.iter().skip(i + 1) {
            for shape in &SHAPES[..2] {
                for within in ["repo", "file"] {
                    let ps = vec![*a, *bb];
                    let args = oracle_args(&ps, shape, within, false);
                    let t = std::time::Instant::now();
                    let env = sets_call(&core, "alice", &args);
                    let el = t.elapsed();
                    let ctxt = format!("T0 {} {within} {} / {}", shape.expr, a.p, bb.p);
                    check_oracle(&ctxt, &env, &b, &ps, shape, within, false);
                    eprintln!(
                        "{ctxt}: matched {} unknown {} of {}; {:.2?} (non-gating, macOS dev box)",
                        env["results"]["matched_total"],
                        env["results"]["unknown_total"],
                        env["results"]["universe"],
                        el
                    );
                }
            }
        }
    }
}

/// Trees of `h/plain` are too large to list.
#[derive(Debug, Default)]
struct PlainTooLarge(MirrorTrees);

impl TreeSource for PlainTooLarge {
    fn list(
        &self,
        repo: &RepoInfo,
        tree: &str,
        rules: &lanternfish_core::SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> anyhow::Result<Arc<TreeListing>> {
        if repo.id == "h/plain" {
            return Err(NotListed("test").into());
        }
        self.0.list(repo, tree, rules, indexed)
    }
    fn read_blob(&self, repo: &RepoInfo, oid: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.0.read_blob(repo, oid)
    }
    fn contains(
        &self,
        repo: &RepoInfo,
        commit: &str,
        tips: &[&str],
        cancel: &lanternfish_server::admission::CancelToken,
    ) -> anyhow::Result<Vec<Option<bool>>> {
        self.0.contains(repo, commit, tips, cancel)
    }
}

/// A set and a claim that need the listing of a tree too large for one are
/// unknown there for `budget`; the other repositories are settled.
#[test]
fn a_tree_too_large_to_list_leaves_only_its_own_row_open() {
    let side = &sc().full;
    let core = Core::with_config(
        Arc::new(StaticSource::new(side.snap.clone())),
        Arc::new(AllVisible::new(t0())),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Full, Some(DepsDb::open(&side.graph).unwrap())).unwrap(),
            trees: Some(Arc::new(PlainTooLarge::default())),
            ..Default::default()
        },
    );
    let a = json!({"terms": {"A": {"path": "**/pom.xml"}}, "expr": "NOT A"});
    let (want, got) = (
        answer(&alice_core(Budgets::default()), "u", &a),
        answer(&core, "u", &a),
    );
    let (want, env) = (ok(&want), ok(&got));
    assert_eq!(want["complete"], json!(true), "{want}");
    assert_eq!(env["complete"], json!(false), "{env}");
    let budget: Vec<&Value> = env["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == json!("budget"))
        .map(|s| &s["scope"]["repo"])
        .collect();
    assert_eq!(budget, vec![&json!("h/plain")], "{env}");

    let none = json!({"query": "NoSuchThingAnywhere"});
    let claims: Vec<Value> = ["h/lib", "h/plain"]
        .iter()
        .map(|r| json!({"repo": r, "kind": "contains", "subject": none}))
        .collect();
    let a = json!({"claims": claims});
    let v = tools::call(
        &core,
        &Principal::user("u"),
        "verify_claims",
        &a,
        CancelToken::new(),
    )
    .map_err(|e| e.to_json())
    .unwrap();
    let r = &v.structured["results"];
    eprintln!("{r}");
    assert_eq!(r[0]["verdict"], json!("contradicted"), "{r}");
    assert_eq!(r[1]["reason_code"], json!("budget"), "{r}");
}

/// Dep checks are charged to the call's graph budget: once it is spent,
/// every later ref is unknown (`budget`) without a graph read, the
/// envelope says so, and the cut is the same on every run.
#[test]
fn dep_terms_stop_at_the_graph_budget() {
    let core = alice_core(Budgets {
        graph_units: 1,
        ..Budgets::default()
    });
    let args = json!({"terms": {"D": {"dep": "maven:org.s:starter", "via": "direct"}}, "expr": "D",
                      "within": "ref"});
    let a = answer(&core, "alice", &args);
    let b = answer(&core, "alice", &args);
    assert_eq!(normalize(std::slice::from_ref(&a)), normalize(&[b]));
    let env = ok(&a);
    // The first ref in canonical order is checked; the rest are not.
    assert_eq!(
        keys(env, "matched"),
        vec![k("h/app", "refs/heads/main")],
        "{env}"
    );
    let unknown = rows_of(env, "unknown");
    assert!(!unknown.is_empty(), "{env}");
    for r in unknown {
        assert_eq!(
            r["why"].as_str().or(r["terms"]["D"]["why"].as_str()),
            Some("budget"),
            "{r}"
        );
    }
    assert_eq!(env["complete"], json!(false));
    assert_eq!(env["truncation_reason"]["kind"], json!("budget"));
    // With the default budget the same question settles every row.
    let full = answer(&alice_core(Budgets::default()), "alice", &args);
    assert!(
        rows_of(ok(&full), "unknown")
            .iter()
            .all(|r| r["terms"]["D"]["why"] != json!("budget"))
    );
}

/// A `within: repo` row lists at most `MAX_ROW_REFS` ref names and counts
/// the rest, so a repo with many in-scope refs cannot make one row larger
/// than the response cap.
#[test]
fn a_repo_row_lists_a_bounded_number_of_refs() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let n = sets::MAX_ROW_REFS + 9;
    let branches: Vec<corpus::Branch> = (0..n)
        .map(|i| {
            let name: &'static str = Box::leak(format!("release-{i:03}").into_boxed_str());
            (name, vec![("a.txt", format!("needle {i}\n"))])
        })
        .collect();
    let m = make_corpus(
        &dir.path().join("mirrors"),
        "refsfix",
        vec![("h/many", "release-000", branches)],
    );
    let snap = build_index(&m, &dir.path().join("idx"));
    let core = plain_core(&snap, Arc::new(AllVisible::new(t0())), Budgets::default());
    let env = sets_call(
        &core,
        "alice",
        &json!({"terms": {"A": {"query": "needle"}}, "expr": "A", "refs": ["refs/**"]}),
    );
    let env = &env;
    let rows = rows_of(env, "matched");
    assert_eq!(rows.len(), 1, "{env}");
    assert_eq!(
        rows[0]["refs"].as_array().unwrap().len(),
        sets::MAX_ROW_REFS
    );
    assert_eq!(rows[0]["refs_more"], json!(n - sets::MAX_ROW_REFS));
    assert_eq!(rows[0]["refs"][0], json!("refs/heads/release-000"));
    assert!(
        sets::concise(&env["results"]).contains("+9 more"),
        "{}",
        sets::concise(&env["results"])
    );
}

/// The graph budget's charges are the caller's visible view, so its cut
/// point is the same with and without hidden refs (kept out of the frozen
/// leak battery's golden text).
#[test]
fn graph_budget_cut_is_the_same_hidden_or_absent() {
    let args = json!({"terms": {"D": {"dep": "maven:org.s:starter"}}, "expr": "D OR NOT D",
                      "within": "ref", "refs": ["refs/**"]});
    for units in [1u64, 12, 30, 200] {
        let budgets = Budgets {
            graph_units: units,
            ..Budgets::default()
        };
        for walk in [false, true] {
            let a = run(&bob_a(budgets), &args, walk);
            let r = run(&bob_r(budgets), &args, walk);
            assert_eq!(normalize(&a), normalize(&r), "units={units} walk={walk}");
        }
    }
}

/// Only a transitive walk that runs is charged its fixed weight: a
/// coordinate with no corpus publisher never walks, so a budget of about
/// one walk still settles every ref (including the direct edge after
/// refs with no edge).
#[test]
fn refs_without_a_walk_do_not_spend_the_walk_budget() {
    let core = alice_core(Budgets {
        graph_units: lanternfish_server::claims::ROUTE_WALK_UNITS,
        ..Budgets::default()
    });
    let args = json!({"terms": {"D": {"dep": "maven:org.x:y"}}, "expr": "D", "within": "ref"});
    let env = answer(&core, "alice", &args);
    let env = ok(&env);
    assert_eq!(
        keys(env, "matched"),
        vec![k("h/conv", "refs/heads/main")],
        "{env}"
    );
    assert_ne!(env["truncation_reason"]["kind"], json!("budget"), "{env}");
    for r in rows_of(env, "unknown") {
        assert_ne!(r["terms"]["D"]["why"], json!("budget"), "{r}");
    }
}

// ===================================================================
// perm_stale (lane/e2e x lane/agent-tools merge)
// ===================================================================

/// `inner`'s view with a host-level `perm_stale` disclosure, as a synced
/// view under a stale, lossy, unlinked or unprobed host has.
#[derive(Debug)]
struct StaleVis(Arc<dyn Visibility>);

impl Visibility for StaleVis {
    fn view(
        &self,
        p: &Principal,
        snap: &dyn IndexSnapshot,
    ) -> anyhow::Result<lanternfish_server::visibility::VisibleView> {
        Ok(self.0.view(p, snap)?.with_freshness(
            3600,
            Some(lanternfish_server::visibility::PermStale {
                hosts: 1,
                hint: "host h: not yet probed".into(),
                wait_only: false,
            }),
        ))
    }
}

fn bob_stale(budgets: Budgets) -> Core {
    let vis = RefSetVisibility::from_rules([("bob", BOB)], t0()).unwrap();
    full_core(&sc().full, Arc::new(StaleVis(Arc::new(vis))), budgets)
}

fn term_holds(env: &Value, bucket: &str, key: (String, String), term: &str) -> Value {
    rows_of(env, bucket)
        .iter()
        .find(|r| row_key(r) == key)
        .unwrap_or_else(|| panic!("no {key:?} in {bucket}: {env}"))["terms"][term]["holds"]
        .clone()
}

#[test]
fn perm_stale_repo_rows_over_ref_globs_are_never_false() {
    // `breaker` is only on h/app@other, which bob cannot see. With a sound
    // view h/app is a definite false for B at repo level; under a
    // `perm_stale` disclosure the hidden ref may be one bob is entitled to,
    // so the repo row is unknown, never false, and `NOT B` never matches it.
    let args = json!({"terms": {"B": {"query": "breaker"}}, "expr": "NOT B",
                      "refs": ["refs/**"], "scope": {"path": "src/**"}});
    let sound = answer(&bob_a(Budgets::default()), "bob", &args);
    assert!(
        keys(ok(&sound), "matched").contains(&k("h/app", "")),
        "{sound}"
    );

    let stale = answer(&bob_stale(Budgets::default()), "bob", &args);
    let env = ok(&stale);
    assert_eq!(env["complete"], json!(false), "{env}");
    assert!(!keys(env, "matched").contains(&k("h/app", "")), "{env}");
    assert!(keys(env, "unknown").contains(&k("h/app", "")), "{env}");
    assert_eq!(
        term_holds(env, "unknown", k("h/app", ""), "B"),
        json!("unknown")
    );
    let s = env.to_string();
    for t in BOB_TAINT {
        assert!(!s.contains(t), "{t} in {s}");
    }

    // `B` alone: never a definite false row either (no row is false-listed,
    // but the repo must be unknown rather than silently absent).
    let mut b = args.clone();
    b["expr"] = json!("B");
    let env = answer(&bob_stale(Budgets::default()), "bob", &b);
    assert!(keys(ok(&env), "unknown").contains(&k("h/app", "")), "{env}");
}

#[test]
fn perm_stale_keeps_single_visible_ref_negatives() {
    // A cell over one visible ref is a complete negative whatever else is
    // hidden: `within: ref`, and `within: repo` over the default branch
    // only (the one in-scope ref, already resolved as visible).
    let core = bob_stale(Budgets::default());
    let env = answer(
        &core,
        "bob",
        &json!({"terms": {"B": {"query": "breaker"}}, "expr": "NOT B",
                "refs": ["refs/**"], "within": "ref", "scope": {"path": "src/**"}}),
    );
    assert!(
        keys(ok(&env), "matched").contains(&k("h/app", "refs/heads/main")),
        "{env}"
    );
    let env = answer(
        &core,
        "bob",
        &json!({"terms": {"B": {"query": "breaker"}}, "expr": "NOT B",
                "scope": {"path": "src/**"}}),
    );
    assert!(keys(ok(&env), "matched").contains(&k("h/app", "")), "{env}");
}

#[test]
fn perm_stale_dep_terms_are_never_false() {
    // A dep-term false is a graph negative over post-ACL facts: under a
    // `perm_stale` disclosure every such cell is unknown, never false, so
    // `NOT D` matches nothing.
    let args = json!({"terms": {"D": {"dep": "maven:org.nope:nope", "via": "direct"}},
                      "expr": "NOT D", "within": "ref"});
    let sound = answer(&bob_a(Budgets::default()), "bob", &args);
    let sound_matched = keys(ok(&sound), "matched");
    assert!(!sound_matched.is_empty(), "{sound}");
    let stale = answer(&bob_stale(Budgets::default()), "bob", &args);
    let env = ok(&stale);
    assert!(keys(env, "matched").is_empty(), "{env}");
    for key in sound_matched {
        assert_eq!(
            term_holds(env, "unknown", key, "D"),
            json!("unknown"),
            "{env}"
        );
    }
}

/// R122 (absence audit A2): text that could sit in a `binary` file is
/// unknown, never false, as for a file over the size cap. Its own corpus
/// (the shared one feeds frozen golden text).
#[test]
fn text_only_in_a_binary_file_is_unknown_never_false() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let specs: Vec<RepoSpec> = vec![(
        "h/bin",
        "main",
        vec![(
            "main",
            vec![
                ("src/a.txt", "plain text\n".to_string()),
                ("data/b.dat", "BINMARK_ONE\n\0\u{1}tail\n".to_string()),
            ],
        )],
    )];
    let m = make_corpus(&dir.path().join("mirrors"), "setsbin", specs);
    let side = Side {
        snap: build_index(&m, &dir.path().join("idx")),
        graph: build_graph(&m, &dir.path().join("bin.db")),
    };
    let core = full_core(&side, Arc::new(AllVisible::new(t0())), Budgets::default());
    let a = |expr: &str, path: Option<&str>| {
        let mut a =
            json!({"terms": {"A": {"query": "BINMARK_ONE"}}, "expr": expr, "within": "ref"});
        if let Some(p) = path {
            a["scope"] = json!({"path": p});
        }
        a
    };
    let main = k("h/bin", "refs/heads/main");
    let v = answer(&core, "alice", &a("NOT A", None));
    let env = ok(&v);
    assert!(!keys(env, "matched").contains(&main), "{env}");
    assert_eq!(keys(env, "unknown"), vec![main.clone()], "{env}");
    assert_eq!(
        rows_of(env, "unknown")[0]["terms"]["A"]["why"],
        "path_only_in_scope"
    );
    // Out of the scope.path, the binary file cannot hide it: definite.
    let v = answer(&core, "alice", &a("NOT A", Some("src/**")));
    assert!(keys(ok(&v), "matched").contains(&main), "{v}");
    assert!(rows_of(ok(&v), "unknown").is_empty());
}

/// A page that ends on `limit` with budget rows on the call names both
/// cuts; the last page, and a page with no budget cut, name one.
#[test]
fn a_budget_page_names_its_page_cut() {
    let args = json!({
        "terms": {"A": {"query": "RetryPolicy"}},
        "expr": "NOT A", "within": "ref", "refs": ["refs/**"], "limit": 1,
    });
    let (mut both, mut budget, mut page) = (0, 0, 0);
    for cap in [1u64, 1 << 30] {
        let core = alice_core(Budgets {
            verify_bytes_batch: cap,
            ..Budgets::default()
        });
        let mut a = args.clone();
        loop {
            let v = answer(&core, "alice", &a);
            let env = ok(&v);
            let cur = env["results"]["cursor"].as_str().map(str::to_string);
            let t = &env["truncation_reason"];
            match (t["kind"].as_str(), &cur) {
                (Some("budget"), Some(_)) => {
                    assert_eq!(t["also"], json!(["cap"]), "{env}");
                    both += 1;
                }
                (kind, _) => {
                    assert!(t.get("also").is_none(), "{env}");
                    budget += usize::from(kind == Some("budget"));
                    page += usize::from(kind == Some("cap"));
                }
            }
            match cur {
                Some(c) => a["cursor"] = json!(c),
                None => break,
            }
        }
    }
    assert!(both > 0 && budget > 0 && page > 0, "{both} {budget} {page}");
}
