//! The dependency graph's coverage rule outside the `lf_deps_*` tools:
//! `verify_claims` deps kinds, `search_sets` dep terms and the `lf_nav_*`
//! graph scopes (`deps_of_repo`, `dependents`).
//!
//! The graph covers the refs it was built from, as they were then. A
//! visible ref with no snapshot, or whose snapshot was taken at another
//! commit than the one the index serves, was never looked at as served:
//! an answer drawn from the graph may be short, and must say so (one
//! aggregate `no_dep_graph` entry in `skipped[]`, `complete: false`), as
//! the `lf_deps_*` tools do. A claim about such a ref is never settled
//! from the graph: it is `unverifiable` / `no_dep_graph`.
//!
//! **Generative, with an independent oracle.** One corpus of real git
//! mirrors, one index and one graph over every ref are built once. Each
//! case draws, for every ref, whether the caller sees it and whether its
//! graph snapshot is fresh, stale (another commit) or missing (the row
//! names a ref the index does not have), applied to a copy of the graph
//! with plain SQL. The oracle is the drawn table alone: the expected
//! count is the number of visible refs whose drawn state is not fresh,
//! and a claim's expected code is `no_dep_graph` exactly when its claimed
//! ref's drawn state is not fresh. It calls no product helper.
//!
//! **Hidden equals absent.** Each case also builds a twin that redraws
//! the graph state of the hidden refs only; every answer (claims, sets,
//! nav, the frozen `deps1_verify` arm) must be byte-identical between the
//! two. And of a repository that the graph has only hidden refs of, every
//! tool is told what it is told of a graph without that repository.
//!
//! `LANTERNFISH_FUZZ_CASES` / 500 cases (default 200);
//! `LANTERNFISH_FUZZ_SEED` replays a failure.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/corpus.rs"]
mod corpus;

#[path = "support/fuzz.rs"]
mod fuzz;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use corpus::{RepoSpec, build_graph, make_corpus};
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::RefSetVisibility;
use rand::Rng;
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// The corpus: npm packages with cross-repo edges that differ per branch.
// ---------------------------------------------------------------------------

fn pkg(name: &str, version: &str, deps: &[(&str, &str)]) -> String {
    let d: Vec<String> = deps
        .iter()
        .map(|(n, r)| format!("\"{n}\": \"{r}\""))
        .collect();
    format!(
        "{{\"name\": \"{name}\", \"version\": \"{version}\", \"dependencies\": {{{}}}}}\n",
        d.join(", ")
    )
}

fn specs() -> Vec<RepoSpec> {
    let js = |body: &str| body.to_string();
    vec![
        (
            "h/lib",
            "main",
            vec![
                (
                    "main",
                    vec![
                        ("package.json", pkg("lib", "1.5.0", &[])),
                        ("index.js", js("function libThing() {}\n")),
                    ],
                ),
                (
                    "dev",
                    vec![
                        ("package.json", pkg("lib", "2.0.0", &[])),
                        ("index.js", js("function libThing() { return 2; }\n")),
                    ],
                ),
            ],
        ),
        (
            "h/a",
            "main",
            vec![
                (
                    "main",
                    vec![
                        ("package.json", pkg("a", "1.0.0", &[("lib", "^1.0.0")])),
                        ("index.js", js("libThing();\n")),
                    ],
                ),
                (
                    "dev",
                    vec![
                        ("package.json", pkg("a", "1.1.0", &[("lib", "^2.0.0")])),
                        ("index.js", js("libThing(); libThing();\n")),
                    ],
                ),
                (
                    "feat",
                    vec![
                        ("package.json", pkg("a", "1.2.0", &[])),
                        ("index.js", js("// no libThing here\n")),
                    ],
                ),
            ],
        ),
        (
            "h/b",
            "main",
            vec![
                (
                    "main",
                    vec![
                        ("package.json", pkg("b", "0.1.0", &[])),
                        ("index.js", js("const b = 1;\n")),
                    ],
                ),
                (
                    "dev",
                    vec![
                        ("package.json", pkg("b", "0.2.0", &[("lib", "^1.2.0")])),
                        ("index.js", js("libThing(b);\n")),
                    ],
                ),
            ],
        ),
        (
            "h/c",
            "main",
            vec![
                (
                    "main",
                    vec![
                        ("package.json", pkg("c", "3.0.0", &[("a", "^1.0.0")])),
                        ("index.js", js("libThing(c);\n")),
                    ],
                ),
                (
                    "x",
                    vec![
                        (
                            "package.json",
                            pkg("c", "3.1.0", &[("a", "^1.0.0"), ("lib", "^1.0.0")]),
                        ),
                        ("index.js", js("libThing(x);\n")),
                    ],
                ),
            ],
        ),
    ]
}

struct Fx {
    _dir: tempfile::TempDir,
    snap: Arc<dyn IndexSnapshot>,
    graph: PathBuf,
    /// Every `(repo, full ref)` of the manifest, in a fixed order.
    refs: Vec<(String, String)>,
    m: Manifest,
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m: Manifest = make_corpus(&dir.path().join("mirrors"), "depscov", specs());
        let idx = dir.path().join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        let nb = NavBuild::in_process();
        let scheme = nb.scheme();
        SpikeEngine::legacy_d2()
            .with_nav(nb)
            .index(&m, &idx)
            .unwrap();
        let snap = SpikeSnapshot::open(&m, &idx, 1)
            .unwrap()
            .with_nav(scheme)
            .unwrap();
        let graph = build_graph(&m, &dir.path().join("all.db"));
        let mut refs: Vec<(String, String)> = m
            .repos
            .iter()
            .flat_map(|r| r.refs.iter().map(|f| (r.repo_id.clone(), f.name.clone())))
            .collect();
        refs.sort();
        Fx {
            _dir: dir,
            snap: Arc::new(snap),
            graph,
            refs,
            m,
        }
    })
}

// ---------------------------------------------------------------------------
// A world: who sees what, and what the graph holds of each ref.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum G {
    Fresh,
    Stale,
    Missing,
}

#[derive(Clone, Debug, PartialEq)]
struct World {
    /// Per ref of [`Fx::refs`]: (visible, graph state).
    cells: Vec<(bool, G)>,
}

fn draw_g(rng: &mut fuzz::Rand) -> G {
    match rng.random_range(0..3) {
        0 => G::Fresh,
        1 => G::Stale,
        _ => G::Missing,
    }
}

fn draw(rng: &mut fuzz::Rand, n: usize) -> World {
    // Bias toward fresh so complete answers are common too.
    let cells = (0..n)
        .map(|_| {
            let vis = rng.random_bool(0.65);
            let g = if rng.random_bool(0.4) {
                G::Fresh
            } else {
                draw_g(rng)
            };
            (vis, g)
        })
        .collect();
    World { cells }
}

/// The same world with every hidden ref's graph state redrawn.
fn twin(rng: &mut fuzz::Rand, w: &World) -> World {
    World {
        cells: w
            .cells
            .iter()
            .map(|&(vis, g)| (vis, if vis { g } else { draw_g(rng) }))
            .collect(),
    }
}

/// The oracle: visible refs whose drawn state is not fresh. Written from
/// the drawn table alone.
fn oracle_count(w: &World) -> u64 {
    w.cells
        .iter()
        .filter(|(vis, g)| *vis && *g != G::Fresh)
        .count() as u64
}

/// A copy of the all-refs graph with the world's states applied: stale
/// is another commit id, missing renames the row to a ref the index does
/// not have (no other row moves, so nothing dangles).
fn graph_of(w: &World, path: &Path) {
    let f = fx();
    std::fs::copy(&f.graph, path).unwrap();
    let conn = rusqlite::Connection::open(path).unwrap();
    for (i, ((repo, rf), (_, g))) in f.refs.iter().zip(&w.cells).enumerate() {
        let n = match g {
            G::Fresh => continue,
            G::Stale => conn.execute(
                "UPDATE snapshot SET commit_id = ?3 WHERE repo_id = ?1 AND ref_name = ?2",
                rusqlite::params![repo, rf, "0".repeat(40)],
            ),
            G::Missing => conn.execute(
                "UPDATE snapshot SET ref_name = ?3 WHERE repo_id = ?1 AND ref_name = ?2",
                rusqlite::params![repo, rf, format!("refs/heads/zz-gone-{i}")],
            ),
        }
        .unwrap();
        assert_eq!(n, 1, "{repo}@{rf}");
    }
}

const WHO: &str = "u";

fn core_of(w: &World, graph: &Path, arm: Arm) -> Core {
    let f = fx();
    let mut rules: Vec<String> = f
        .refs
        .iter()
        .zip(&w.cells)
        .filter(|(_, (vis, _))| *vis)
        .map(|((repo, rf), _)| format!("{repo}@{rf}"))
        .collect();
    if rules.is_empty() {
        // A rule that matches nothing: the caller sees no ref.
        rules.push("h/none".into());
    }
    let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
    let vis =
        RefSetVisibility::from_rules([(WHO, &rules[..])], ManualClock::fixed().now()).unwrap();
    let ts = Toolset::new(arm, Some(DepsDb::open(graph).unwrap())).unwrap();
    let ts = if arm.is_frozen_deps() {
        ts
    } else {
        ts.with_nav(true).unwrap()
    };
    Core::with_config(
        Arc::new(StaticSource::new(f.snap.clone())),
        Arc::new(vis),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: ts,
            ..Default::default()
        },
    )
}

fn answer(c: &Core, tool: &str, args: &Value) -> Value {
    match tools::call(c, &Principal::user(WHO), tool, args, CancelToken::new()) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

/// Snapshot and cursor tokens replaced by their first-appearance index
/// (a cursor is random on every call, so two runs never agree on its bytes).
fn normalize(answers: &[Value]) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    answers
        .iter()
        .map(|a| {
            let mut s = a.to_string();
            if let Some(t) = a["ok"]["snapshot"].as_str() {
                let n = seen.len();
                let i = *seen.entry(t.to_string()).or_insert(n);
                s = s.replace(t, &format!("T{i}"));
            }
            let mut out = String::new();
            let mut rest = s.as_str();
            while let Some(i) = rest.find("lfc1.") {
                out.push_str(&rest[..i]);
                let tail = &rest[i..];
                let end = tail
                    .find(|c: char| {
                        !(c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
                    })
                    .unwrap_or(tail.len());
                let n = seen.len();
                let k = *seen.entry(tail[..end].to_string()).or_insert(n);
                out.push_str(&format!("C{k}"));
                rest = &tail[end..];
            }
            out.push_str(rest);
            out
        })
        .collect()
}

fn no_dep_graph(a: &Value) -> Vec<Value> {
    a["ok"]["skipped"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e["reason"] == "no_dep_graph")
        .collect()
}

/// `a` carries exactly the oracle's disclosure: one scope-less
/// `no_dep_graph` entry of `want` refs and `complete: false`, or none.
fn check_disclosure(a: &Value, want: u64, what: &str) {
    let got = no_dep_graph(a);
    if want == 0 {
        assert!(got.is_empty(), "{what}: want no entry: {a}");
        return;
    }
    assert_eq!(got.len(), 1, "{what}: want one entry of {want}: {a}");
    let e = &got[0];
    assert_eq!(e["count"], json!(want), "{what}: {e}");
    assert_eq!(e.get("scope"), None, "{what}: {e}");
    assert_eq!(e["suggested"]["param"], json!("search_code"), "{what}: {e}");
    assert_eq!(a["ok"]["complete"], json!(false), "{what}: {a}");
}

// ---------------------------------------------------------------------------
// The calls.
// ---------------------------------------------------------------------------

/// One claim per deps kind, each about a ref drawn from the whole
/// manifest (visible or not): `(claim, index of its ref)`.
fn claims(rng: &mut fuzz::Rand) -> Vec<(Value, usize)> {
    let f = fx();
    let pick = |rng: &mut fuzz::Rand, repos: &[&str]| -> usize {
        let idx: Vec<usize> = (0..f.refs.len())
            .filter(|&i| repos.contains(&f.refs[i].0.as_str()))
            .collect();
        idx[rng.random_range(0..idx.len())]
    };
    let at = |i: usize| {
        let (repo, rf) = &f.refs[i];
        format!("{repo}@{rf}")
    };
    let consumers = ["h/a", "h/b", "h/c"];
    let mut out = Vec::new();
    let i = pick(rng, &consumers);
    out.push((
        json!({"kind": "depends_on", "repo": at(i),
               "subject": {"coordinate": "npm:lib", "via": "direct"}}),
        i,
    ));
    let i = pick(rng, &consumers);
    out.push((
        json!({"kind": "depends_on", "repo": at(i), "subject": {"coordinate": "npm:lib"}}),
        i,
    ));
    let i = pick(rng, &["h/lib"]);
    out.push((
        json!({"kind": "publishes", "repo": at(i), "subject": {"coordinate": "npm:lib"}}),
        i,
    ));
    let i = pick(rng, &consumers);
    out.push((
        json!({"kind": "resolved_version_in_range", "repo": at(i),
               "subject": {"coordinate": "npm:lib", "range": ">=1.0.0"}}),
        i,
    ));
    let i = pick(rng, &["h/a"]);
    out.push((
        json!({"kind": "exposes", "repo": at(i),
               "subject": {"publication": "npm:a", "dependency": "npm:lib"}}),
        i,
    ));
    let i = pick(rng, &consumers);
    out.push((
        json!({"kind": "vendors", "repo": at(i), "subject": {"coordinate": "npm:lib"}}),
        i,
    ));
    out
}

fn nav_calls() -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    for (scope, repo) in [
        ("dependents", "h/lib"),
        ("deps_of_repo", "h/a"),
        ("deps_of_repo", "h/c"),
        ("dependents", "h/a"),
    ] {
        out.push((
            "lf_nav_references",
            json!({"symbol": "libThing", "scope": scope, "repo": repo}),
        ));
        out.push((
            "lf_nav_definitions",
            json!({"symbol": "libThing", "scope": scope, "repo": repo, "limit": 1}),
        ));
    }
    out
}

/// `search_sets` calls with a dep term. A dep cell reads the graph
/// through routes over other refs, so the answer rests on every visible
/// ref the graph covers, not only the row's own.
fn set_calls() -> Vec<Value> {
    vec![
        json!({"terms": {"D": {"dep": "npm:lib"}}, "expr": "NOT D", "within": "ref"}),
        json!({"terms": {"D": {"dep": "npm:lib", "via": "direct"}}, "expr": "D"}),
        json!({"terms": {"A": {"query": "libThing"}, "D": {"dep": "npm:lib"}},
               "expr": "A AND NOT D", "within": "ref"}),
    ]
}

/// Every page of a `search_sets` call, one row per page.
fn set_pages(c: &Core, args: &Value) -> Vec<Value> {
    let mut a = args.clone();
    a["limit"] = json!(1);
    let mut out = Vec::new();
    loop {
        let v = answer(c, "search_sets", &a);
        let next = v["ok"]["results"]["cursor"].as_str().map(str::to_string);
        out.push(v);
        match next {
            Some(cur) if out.len() < 20 => a["cursor"] = json!(cur),
            _ => return out,
        }
    }
}

/// Whether the repo has a ref the world's caller sees.
fn repo_visible(w: &World, repo: &str) -> bool {
    fx().refs
        .iter()
        .zip(&w.cells)
        .any(|((r, _), (vis, _))| r == repo && *vis)
}

/// Every answer of one world, for the twin comparison.
fn battery(w: &World, dir: &Path, name: &str, cl: &[Value]) -> Vec<Value> {
    let g = dir.join(format!("{name}.db"));
    graph_of(w, &g);
    answers(w, &g, cl)
}

/// The same from any graph.
fn answers(w: &World, g: &Path, cl: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for arm in [Arm::Full, Arm::Deps1Verify] {
        let c = core_of(w, g, arm);
        out.push(answer(&c, "verify_claims", &json!({"claims": cl})));
        out.push(answer(
            &c,
            "verify_claims",
            &json!({"claims": cl, "response_format": "detailed"}),
        ));
        if !arm.is_frozen_deps() {
            for (tool, args) in nav_calls() {
                out.push(answer(&c, tool, &args));
            }
            for args in set_calls() {
                out.push(answer(&c, "search_sets", &args));
            }
            for args in set_calls() {
                out.extend(set_pages(&c, &args));
            }
        }
    }
    out
}

/// One drawn case: its RNG (for what the test draws next), the world and
/// the claims.
struct Case {
    rng: fuzz::Rand,
    w: World,
    claims: Vec<(Value, usize)>,
    raw: Vec<Value>,
    dir: tempfile::TempDir,
    graph: PathBuf,
}

/// Run `f` over `LANTERNFISH_FUZZ_CASES / 500` drawn cases (each with its
/// own RNG stream, so a failing `(seed, case)` replays alone).
fn for_cases(name: &str, mut f: impl FnMut(&mut Case, &dyn Fn(&str) -> String)) -> usize {
    use rand::SeedableRng;
    let n = fx().refs.len();
    let cases = (fuzz::cases() / 500).max(1);
    let seed = fuzz::seed();
    for case in 0..cases {
        let mut rng =
            fuzz::Rand::seed_from_u64(seed ^ (case as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let w = draw(&mut rng, n);
        let claims = claims(&mut rng);
        let raw = claims.iter().map(|(c, _)| c.clone()).collect();
        let dir = tempfile::tempdir().unwrap();
        let graph = dir.path().join("w.db");
        graph_of(&w, &graph);
        let mut c = Case {
            rng,
            w,
            claims,
            raw,
            dir,
            graph,
        };
        let what = |s: &str| format!("{name}: seed={seed} case={case}: {s}");
        f(&mut c, &what);
    }
    cases
}

/// `verify_claims` on a live arm: a claim about a visible ref the graph
/// does not cover is `unverifiable` / `no_dep_graph`; one about a covered
/// ref never is; a call that read the graph carries one aggregate entry
/// of the oracle's count. The frozen `deps1_verify` arm never carries it.
#[test]
fn verify_claims_discloses_exactly_the_visible_refs_the_graph_does_not_cover() {
    let mut seen: BTreeMap<&'static str, u64> = BTreeMap::new();
    let cases = for_cases("claims", |k, what| {
        let want = oracle_count(&k.w);
        let c = core_of(&k.w, &k.graph, Arm::Full);
        let a = answer(&c, "verify_claims", &json!({"claims": k.raw}));
        let results = a["ok"]["results"]
            .as_array()
            .unwrap_or_else(|| panic!("{}", what(&format!("no results: {a}"))));
        let mut any_read = false;
        for ((claim, i), r) in k.claims.iter().zip(results) {
            let (vis, st) = k.w.cells[*i];
            let code = r["reason_code"].as_str().unwrap();
            let msg = what(&format!("{claim} -> {r}"));
            if !vis {
                assert_eq!(code, "unknown_target", "{msg}");
                continue;
            }
            any_read = true;
            if st == G::Fresh {
                assert_ne!(code, "no_dep_graph", "{msg}");
            } else {
                assert_eq!(code, "no_dep_graph", "{msg}");
                assert_eq!(r["verdict"], json!("unverifiable"), "{msg}");
                *seen
                    .entry(if st == G::Stale {
                        "claim_stale"
                    } else {
                        "claim_missing"
                    })
                    .or_default() += 1;
            }
        }
        // A call that read the graph discloses the oracle's count; one that
        // never reached it (every target unknown) has nothing to disclose.
        let expect = if any_read { want } else { 0 };
        check_disclosure(&a, expect, &what("verify_claims"));
        *seen
            .entry(if expect > 0 { "short" } else { "whole" })
            .or_default() += 1;
        // The frozen verify arm answers as before: no entry, ever.
        let c1 = core_of(&k.w, &k.graph, Arm::Deps1Verify);
        let a1 = answer(&c1, "verify_claims", &json!({"claims": k.raw}));
        assert!(no_dep_graph(&a1).is_empty(), "{}", what(&a1.to_string()));
    });
    for key in ["short", "whole", "claim_stale", "claim_missing"] {
        assert!(
            seen.get(key).copied().unwrap_or(0) > 0,
            "never drew {key}: {seen:?}"
        );
    }
    eprintln!("verify_claims: {cases} cases, {seen:?}");
}

/// The nav graph scopes: every answer over a visible repo carries the
/// oracle's disclosure (on every page: the scope is resolved per call).
#[test]
fn nav_graph_scopes_disclose_exactly_the_visible_refs_the_graph_does_not_cover() {
    let mut seen: BTreeMap<&'static str, u64> = BTreeMap::new();
    let cases = for_cases("nav", |k, what| {
        let want = oracle_count(&k.w);
        let c = core_of(&k.w, &k.graph, Arm::Full);
        for (tool, args) in nav_calls() {
            let a = answer(&c, tool, &args);
            let repo = args["repo"].as_str().unwrap();
            let msg = what(&format!("{tool} {args}"));
            if repo_visible(&k.w, repo) {
                assert!(a.get("ok").is_some(), "{msg}: {a}");
                check_disclosure(&a, want, &msg);
                *seen
                    .entry(if want > 0 { "short" } else { "whole" })
                    .or_default() += 1;
            } else {
                assert!(a.get("err").is_some(), "{msg}: {a}");
            }
        }
    });
    for key in ["short", "whole"] {
        assert!(
            seen.get(key).copied().unwrap_or(0) > 0,
            "never drew {key}: {seen:?}"
        );
    }
    eprintln!("nav: {cases} cases, {seen:?}");
}

/// `search_sets` dep terms: every answer whose rows hold a ref carries the
/// oracle's disclosure, on every page (the terms are evaluated per call).
/// Without `refs`, the rows are the repos' default branches (every repo of
/// [`specs`] defaults to `main`): with none visible, no dep cell is
/// evaluated, the graph is never read, and there is nothing to disclose.
#[test]
fn search_sets_dep_terms_disclose_exactly_the_visible_refs_the_graph_does_not_cover() {
    let mut seen: BTreeMap<&'static str, u64> = BTreeMap::new();
    let cases = for_cases("sets", |k, what| {
        let rows = fx()
            .refs
            .iter()
            .zip(&k.w.cells)
            .any(|((_, rf), (vis, _))| *vis && rf == "refs/heads/main");
        let want = if rows { oracle_count(&k.w) } else { 0 };
        let c = core_of(&k.w, &k.graph, Arm::Full);
        for args in set_calls() {
            let msg = what(&format!("search_sets {args}"));
            let a = answer(&c, "search_sets", &args);
            assert!(a.get("ok").is_some(), "{msg}: {a}");
            check_disclosure(&a, want, &msg);
            *seen
                .entry(if want > 0 { "short" } else { "whole" })
                .or_default() += 1;
        }
        let first = &set_calls()[0];
        let pages = set_pages(&c, first);
        if pages.len() > 1 {
            *seen.entry("paged").or_default() += 1;
        }
        for (n, a) in pages.iter().enumerate() {
            let msg = what(&format!("search_sets {first} page {n}"));
            assert!(a.get("ok").is_some(), "{msg}: {a}");
            check_disclosure(a, want, &msg);
        }
    });
    for key in ["short", "whole", "paged"] {
        assert!(
            seen.get(key).copied().unwrap_or(0) > 0,
            "never drew {key}: {seen:?}"
        );
    }
    eprintln!("sets: {cases} cases, {seen:?}");
}

/// The case that showed the gap: every ref visible and covered except
/// `h/a@main`, whose snapshot is stale. A `depends_on` claim about
/// `h/c@main` routes through `h/a` and discloses the stale ref; the same
/// graph reads made by a `search_sets` dep term must disclose it too,
/// on every page. Under `NOT D` a cell settled through the stale route
/// would otherwise drop its row with nothing said.
#[test]
fn search_sets_discloses_a_stale_ref_its_dep_routes_read() {
    let f = fx();
    let stale = f
        .refs
        .iter()
        .position(|(r, rf)| r == "h/a" && rf.ends_with("main"))
        .unwrap();
    let w = World {
        cells: (0..f.refs.len())
            .map(|i| (true, if i == stale { G::Stale } else { G::Fresh }))
            .collect(),
    };
    let dir = tempfile::tempdir().unwrap();
    let g = dir.path().join("w.db");
    graph_of(&w, &g);
    let c = core_of(&w, &g, Arm::Full);
    let target = f
        .refs
        .iter()
        .find(|(r, rf)| r == "h/c" && rf.ends_with("main"))
        .map(|(r, rf)| format!("{r}@{rf}"))
        .unwrap();
    let claim = json!({"kind": "depends_on", "repo": target,
                       "subject": {"coordinate": "npm:lib"}});
    let a = answer(&c, "verify_claims", &json!({"claims": [claim]}));
    check_disclosure(&a, 1, "verify_claims");
    let args = json!({"terms": {"D": {"dep": "npm:lib"}}, "expr": "NOT D", "within": "ref"});
    let s = answer(&c, "search_sets", &args);
    check_disclosure(&s, 1, "search_sets NOT D");
    let pages = set_pages(&c, &args);
    assert!(pages.len() > 1, "want several pages: {pages:?}");
    for (n, p) in pages.iter().enumerate() {
        check_disclosure(p, 1, &format!("search_sets NOT D page {n}"));
    }
}

/// Hidden equals absent: redrawing only the hidden refs' graph states
/// (fresh, stale or missing) changes no answer, byte for byte: claims on
/// the live and frozen arms, every `search_sets` dep call (and its pages),
/// and every nav graph scope call.
#[test]
fn a_hidden_refs_graph_state_changes_no_answer() {
    let mut differs = 0u64;
    let cases = for_cases("twin", |k, what| {
        let t = twin(&mut k.rng, &k.w);
        if t.cells != k.w.cells {
            differs += 1;
        }
        let x = normalize(&battery(&k.w, k.dir.path(), "x", &k.raw));
        let y = normalize(&battery(&t, k.dir.path(), "y", &k.raw));
        assert_eq!(x.len(), y.len());
        for (i, (p, q)) in x.iter().zip(&y).enumerate() {
            assert_eq!(p, q, "{}", what(&format!("answer {i}")));
        }
    });
    assert!(differs > 0, "no twin differed");
    eprintln!("twin: {cases} cases, {differs} with a hidden state redrawn");
}

/// Every `lf_deps_*` tool on every repository, ref and package.
fn deps_calls() -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    for repo in ["h/lib", "h/a", "h/b", "h/c", "h/none"] {
        for tool in [
            "lf_deps_dependencies",
            "lf_deps_publishes",
            "lf_deps_impact",
            "lf_deps_build_facts",
        ] {
            out.push((tool, json!({"repo": repo})));
        }
        for rf in ["main", "dev"] {
            out.push(("lf_deps_build_facts", json!({"repo": repo, "ref": rf})));
        }
    }
    for c in ["npm:lib", "npm:a", "npm:b", "git-submodule:h.invalid/h/lib"] {
        for tool in [
            "lf_deps_dependents",
            "lf_deps_resolve",
            "lf_deps_resolved_versions",
        ] {
            out.push((tool, json!({"coordinate": c})));
        }
    }
    out
}

/// The caller sees `dev` of a repository, and the graph has its `main` alone.
/// They are told what a graph without the repository tells, and that a ref they
/// see is not in the graph.
#[test]
fn a_repository_with_only_hidden_refs_in_the_graph_is_not_in_it() {
    use rand::SeedableRng;
    let f = fx();
    let dir = tempfile::tempdir().unwrap();
    for id in ["h/lib", "h/a", "h/b"] {
        let name = id.replace('/', "-");
        let mut old = f.m.clone();
        let entry = old.repos.iter_mut().find(|r| r.repo_id == id).unwrap();
        entry.refs.retain(|r| r.name == "refs/heads/main");
        let mut none = f.m.clone();
        none.repos.retain(|r| r.repo_id != id);
        let old = build_graph(&old, &dir.path().join(format!("{name}-old.db")));
        let none = build_graph(&none, &dir.path().join(format!("{name}-none.db")));
        // Of the others every ref is seen and in both graphs.
        let seen = |(repo, rf): &(String, String)| repo != id || rf == "refs/heads/dev";
        let cells = f.refs.iter().map(|r| (seen(r), G::Fresh)).collect();
        let w = World { cells };
        let mut rng = fuzz::Rand::seed_from_u64(1);
        let ask = |graph: &Path, cl: &[Vec<Value>]| {
            let mut out: Vec<Value> = Vec::new();
            for arm in [Arm::Full, Arm::Deps1Verify] {
                let c = core_of(&w, graph, arm);
                out.extend(deps_calls().iter().map(|(t, a)| answer(&c, t, a)));
            }
            cl.iter().for_each(|cl| out.extend(answers(&w, graph, cl)));
            out
        };
        let draw = |_| claims(&mut rng).into_iter().map(|(c, _)| c).collect();
        let cl: Vec<Vec<Value>> = (0..8).map(draw).collect();
        let (got, want) = (ask(&old, &cl), ask(&none, &cl));
        for (i, (x, y)) in normalize(&got).iter().zip(&normalize(&want)).enumerate() {
            assert_eq!(x, y, "{id}: answer {i}");
        }
        assert_eq!(got.len(), want.len());
        let c = core_of(&w, &old, Arm::Full);
        let own = answer(&c, "lf_deps_dependencies", &json!({"repo": id}));
        assert_eq!(own["err"]["error"]["code"], "unknown_repo", "{own}");
        let all = answer(&c, "lf_deps_dependents", &json!({"coordinate": "npm:lib"}));
        check_disclosure(&all, 1, id);
    }
}
