//! The `deps1_union` arm (design `docs/design/deps-experiment.md` §2, §3).
//!
//! - **rg truth.** Section B plus the swept files the graph cites is
//!   exactly what rg finds for the echoed alias patterns on the visible
//!   default branches (each atom run through [`RgOracle`] over the
//!   mirrors, the `file:` class regex and the per-file AND applied here),
//!   less the path-only files the index cannot read (each reported in
//!   `skipped[]`). The first evidence line is rg's first matching line.
//!   Run for alice (everything) and for bob against rg on his visible-only
//!   manifest.
//! - **Replay.** Each echoed pattern, passed to `search_code` as is,
//!   finds exactly the same files.
//! - **Not in the graph** is decided against the whole post-ACL graph
//!   answer: a dependent the `limit` cut is never a text row.
//! - **Leaks at (repo, ref).** For bob (a hidden repo, a hidden ref of a
//!   visible repo, a hidden publisher branch), every union call on A (full
//!   index and graph, `RefSetVisibility`) equals the same call on R (an
//!   index and graph of his visible refs only), and no hidden-only string
//!   appears.
//! - **Shortfalls.** A budget cut and a path-only build file each give
//!   `complete: false` with `skipped[]`, never a shorter list.

#[path = "support/cached.rs"]
mod cached;
#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/fixture_dir.rs"]
mod fixture_dir;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use corpus::{RepoSpec, build_graph, make_corpus, restrict};
use lanternfish_core::{Engine, Manifest, Query, QueryClass, SearchOpts};
use lanternfish_oracle::RgOracle;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::deps_followup;
use lanternfish_server::deps_union::{self, Pattern};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, RepoInfo, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{ARMS, Arm, Toolset};
use lanternfish_server::trees::{MirrorTrees, NotListed, TreeListing, TreeSource};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// The corpus
// ---------------------------------------------------------------------------

fn pom(g: &str, a: &str, deps: &[(&str, &str)]) -> String {
    let d: String = deps
        .iter()
        .map(|(g, a)| {
            format!(
                "\n    <dependency><groupId>{g}</groupId><artifactId>{a}</artifactId><version>1.2.0</version></dependency>"
            )
        })
        .collect();
    format!(
        "<project>\n  <groupId>{g}</groupId>\n  <artifactId>{a}</artifactId>\n  <version>1.0</version>\n  <dependencies>{d}\n  </dependencies>\n</project>\n"
    )
}

fn specs() -> Vec<RepoSpec> {
    let big = format!(
        "{}\ndep=com.example:widget:1.2.0\n",
        "x".repeat((1 << 20) + 16)
    );
    vec![
        (
            "h/widget",
            "main",
            vec![
                (
                    "main",
                    vec![
                        ("pom.xml", pom("com.example", "widget", &[])),
                        ("gradle.properties", "widget.version=1.2.0\n".into()),
                    ],
                ),
                (
                    "secret",
                    vec![
                        ("pom.xml", pom("com.example", "widget", &[])),
                        (
                            "extra/pom.xml",
                            pom("com.example", "zeta-secret-artifact", &[]),
                        ),
                    ],
                ),
            ],
        ),
        (
            "h/consumer",
            "main",
            vec![
                (
                    "main",
                    vec![
                        (
                            "pom.xml",
                            pom("org.c", "consumer", &[("com.example", "widget")]),
                        ),
                        (
                            "extra/notes.properties",
                            "dep=com.example:widget:1.2.0\n".into(),
                        ),
                        ("huge.properties", big),
                    ],
                ),
                (
                    "private",
                    vec![
                        (
                            "pom.xml",
                            pom("org.c", "consumer", &[("com.example", "widget")]),
                        ),
                        (
                            "private-zz.properties",
                            "q=com.example:widget:7.7.7\n".into(),
                        ),
                    ],
                ),
            ],
        ),
        (
            "h/gradleapp",
            "main",
            vec![(
                "main",
                vec![(
                    "build.gradle",
                    "dependencies {\n    implementation 'com.example:widget:1.2.0'\n}\n".into(),
                )],
            )],
        ),
        (
            "h/textonly",
            "main",
            vec![(
                "main",
                vec![
                    (
                        "config/deps.properties",
                        "# pinned\nwidget.coord=com.example:widget:1.2.0\n".into(),
                    ),
                    (
                        "src/index.js",
                        "// ui\nimport { Button } from 'acme-ui';\n".into(),
                    ),
                    ("README.md", "com.example:widget is not swept here\n".into()),
                ],
            )],
        ),
        (
            "h/hiddenrepo",
            "main",
            vec![(
                "main",
                vec![
                    (
                        "pom.xml",
                        pom("org.hid", "hiddenrepo", &[("com.example", "widget")]),
                    ),
                    ("hid-only.properties", "x=com.example:widget:6.6.6\n".into()),
                    ("src/app.js", "const ui = require('acme-ui');\n".into()),
                    (
                        "mod2/pom.xml",
                        "<project>\n  <groupId>org.hid</groupId>\n  <artifactId>mod2</artifactId>\n  <version>1.0</version>\n  <dependencies>\n    <dependency><groupId>com.example</groupId><artifactId>widget</artifactId><version>${hid.missing}</version></dependency>\n  </dependencies>\n</project>\n".into(),
                    ),
                ],
            )],
        ),
        (
            "h/ui",
            "main",
            vec![(
                "main",
                vec![(
                    "package.json",
                    r#"{"name": "acme-ui", "version": "2.0.0"}"#.into(),
                )],
            )],
        ),
        (
            "h/web",
            "main",
            vec![(
                "main",
                vec![(
                    "package.json",
                    r#"{"name": "web", "version": "0.1.0", "dependencies": {"acme-ui": "^2"}}"#
                        .into(),
                )],
            )],
        ),
        (
            "h/unres",
            "main",
            vec![(
                "main",
                vec![(
                    "pom.xml",
                    "<project>\n  <groupId>org.u</groupId>\n  <artifactId>unres</artifactId>\n  <version>1.0</version>\n  <dependencies>\n    <dependency><groupId>com.example</groupId><artifactId>widget</artifactId><version>${widget.missing}</version></dependency>\n  </dependencies>\n</project>\n".into(),
                )],
            )],
        ),
        ("h/bulk", "main", vec![("main", bulk())]),
        ("h/multi", "main", vec![("main", multi())]),
    ]
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// Many text mentions of `maven:org.bulk:many` (section B's cap) and 200
/// npm modules depending on `bulk-dep` (a section A between the union and
/// the deps1 concise caps).
fn bulk() -> Vec<(&'static str, String)> {
    let mut v = Vec::new();
    for i in 0..300 {
        v.push((
            leak(format!("conf/c{i:03}.properties")),
            format!("dep=org.bulk:many:1.0.{i}\n"),
        ));
    }
    for i in 0..200 {
        v.push((
            leak(format!("mods/m{i:03}/package.json")),
            format!(
                r#"{{"name": "bulk-m{i:03}", "version": "1.0.0", "dependencies": {{"bulk-dep": "^1.0.0"}}}}"#
            ),
        ));
    }
    v
}

/// One repo publishing more coordinates than impact sweeps.
fn multi() -> Vec<(&'static str, String)> {
    (0..10)
        .map(|i| {
            (
                leak(format!("packages/p{i}/package.json")),
                format!(r#"{{"name": "multi-pkg-{i}", "version": "1.0.{i}"}}"#),
            )
        })
        .collect()
}

const BOB: &[&str] = &[
    "h/*",
    "!h/hiddenrepo",
    "!h/consumer@refs/heads/private",
    "!h/widget@refs/heads/secret",
];
fn bob_sees(repo: &str, rf: &str) -> bool {
    !(repo == "h/hiddenrepo"
        || (repo == "h/consumer" && rf == "refs/heads/private")
        || (repo == "h/widget" && rf == "refs/heads/secret"))
}
const BOB_TAINT: &[&str] = &[
    "h/hiddenrepo",
    "hid-only",
    "6.6.6",
    "private-zz",
    "7.7.7",
    "zeta-secret-artifact",
    "refs/heads/private",
    "refs/heads/secret",
    "src/app.js",
];

struct Side {
    manifest: Manifest,
    snap: Arc<dyn IndexSnapshot>,
    graph: PathBuf,
    rg_dir: PathBuf,
    rg: OnceLock<RgOracle>,
}

impl Side {
    fn rg(&self) -> &RgOracle {
        self.rg.get_or_init(|| {
            std::fs::create_dir_all(&self.rg_dir).unwrap();
            let mut rg = RgOracle::legacy_d2();
            rg.index(&self.manifest, &self.rg_dir).unwrap();
            rg
        })
    }
}

struct Fx {
    dir: PathBuf,
    full: Side,
    bob: OnceLock<Side>,
}

impl Fx {
    fn bob(&self) -> &Side {
        self.bob.get_or_init(|| {
            side(
                &restrict(&self.full.manifest, bob_sees),
                &self.dir.join("bob"),
            )
        })
    }
}

fn side(m: &Manifest, dir: &Path) -> Side {
    std::fs::create_dir_all(dir).unwrap();
    Side {
        manifest: m.clone(),
        snap: cached::open(m),
        graph: cached::graph(m, |p| {
            build_graph(m, p);
        }),
        rg_dir: dir.join("rg"),
        rg: OnceLock::new(),
    }
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dir::fixture_dir();
        let m = cached::manifest("mirrors", |d| make_corpus(d, "union", specs()));
        Fx {
            full: side(&m, &dir.join("full")),
            dir,
            bob: OnceLock::new(),
        }
    })
}

fn t0() -> std::time::SystemTime {
    ManualClock::fixed().now()
}

fn core_with(side: &Side, vis: Arc<dyn Visibility>, arm: Arm, budgets: Budgets) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(side.snap.clone())),
        vis,
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(arm, Some(DepsDb::open(&side.graph).unwrap())).unwrap(),
            budgets,
            ..Default::default()
        },
    )
}

fn open(side: &Side, arm: Arm) -> Core {
    core_with(
        side,
        Arc::new(AllVisible::new(t0())),
        arm,
        Budgets::default(),
    )
}

fn bob_a(arm: Arm) -> Core {
    let vis = RefSetVisibility::from_rules([("bob", BOB), ("alice", &["h/*"])], t0()).unwrap();
    core_with(&fx().full, Arc::new(vis), arm, Budgets::default())
}

fn answer(core: &Core, who: &str, tool: &str, args: &Value) -> Value {
    match tools::call(core, &Principal::user(who), tool, args, CancelToken::new()) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

/// The union calls of the battery.
fn calls() -> Vec<(&'static str, Value)> {
    vec![
        (
            "lf_deps_dependents",
            json!({"coordinate": "maven:com.example:widget"}),
        ),
        (
            "lf_deps_dependents",
            json!({"coordinate": "maven:com.example:widget", "limit": 1, "response_format": "detailed"}),
        ),
        ("lf_deps_dependents", json!({"coordinate": "npm:acme-ui"})),
        (
            "lf_deps_dependents",
            json!({"coordinate": "maven:com.example:zeta-secret-artifact"}),
        ),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": "maven:com.example:widget"}),
        ),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": "maven:com.example:widget", "refs": ["refs/heads/**"]}),
        ),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": "maven:com.example:widget", "refs": ["private"]}),
        ),
        ("lf_deps_impact", json!({"repo": "h/widget"})),
        ("lf_deps_impact", json!({"repo": "h/ui", "max_depth": 1})),
        ("lf_deps_impact", json!({"repo": "h/hiddenrepo"})),
        ("lf_deps_dependents", json!({"coordinate": "npm:"})),
    ]
}

// ---------------------------------------------------------------------------
// rg truth
// ---------------------------------------------------------------------------

type FileKey = (String, String, String);

/// rg's files for one pattern on the default branches of `side`, with the
/// first matching line over every atom.
fn rg_files(side: &Side, p: &Pattern) -> BTreeMap<FileKey, u64> {
    let path_re = regex::RegexBuilder::new(&p.path_regex())
        .case_insensitive(!p.case_sensitive)
        .build()
        .unwrap();
    let defaults: BTreeSet<(String, String)> = side
        .manifest
        .repos
        .iter()
        .map(|r| (r.repo_id.clone(), r.default_branch.clone()))
        .collect();
    let mut per_atom: Vec<BTreeMap<FileKey, u64>> = Vec::new();
    for atom in &p.atoms {
        let q = Query {
            id: "u".into(),
            class: QueryClass::C1,
            pattern: atom.clone(),
            is_regex: true,
            case_sensitive: p.case_sensitive,
            filters: Default::default(),
            k: None,
        };
        let mut m: BTreeMap<FileKey, u64> = BTreeMap::new();
        for h in side
            .rg()
            .search(&q, &SearchOpts::exhaustive())
            .unwrap()
            .hits
        {
            if !defaults.contains(&(h.repo.clone(), h.ref_name.clone()))
                || !path_re.is_match(&h.path)
            {
                continue;
            }
            let e = m.entry((h.repo, h.ref_name, h.path)).or_insert(u64::MAX);
            *e = (*e).min(h.line_number);
        }
        per_atom.push(m);
    }
    let Some(first) = per_atom.first() else {
        return BTreeMap::new();
    };
    first
        .iter()
        .filter(|(k, _)| per_atom.iter().all(|m| m.contains_key(*k)))
        .map(|(k, _)| (k.clone(), per_atom.iter().map(|m| m[k]).min().unwrap()))
        .collect()
}

fn short(rf: &str) -> &str {
    rf.strip_prefix("refs/heads/").unwrap_or(rf)
}

fn cite_key(repo: &str, rf: &str, path: &str) -> String {
    format!("{repo}@{}:{path}", short(rf))
}

/// Every cite inside the rows of a graph answer (an independent walk).
fn cites(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                if k == "cite" {
                    let s = x.as_str().unwrap();
                    let s = s.split("#L").next().unwrap();
                    out.insert(s.to_string());
                } else {
                    cites(x, out);
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| cites(x, out)),
        _ => {}
    }
}

/// The full graph answer's cites, from `deps1` with the largest limit.
fn deps1_cites(core: &Core, who: &str, tool: &str, args: &Value) -> BTreeSet<String> {
    let mut a = args.clone();
    a["limit"] = json!(200);
    a["response_format"] = json!("detailed");
    let r = answer(core, who, tool, &a);
    let mut out = BTreeSet::new();
    for k in ["results", "unresolved", "publisher"] {
        cites(&r["ok"]["results"][k], &mut out);
    }
    if tool == "lf_deps_impact" {
        let p = answer(
            core,
            who,
            "lf_deps_publishes",
            &json!({"repo": args["repo"], "limit": 200}),
        );
        cites(&p["ok"]["results"]["results"], &mut out);
    }
    out
}

/// The path-only files a sweep must report instead of reading: here only
/// `h/consumer@main:huge.properties`.
fn unreadable(path: &str) -> bool {
    path == "huge.properties"
}

fn coordinates_of(tool: &str, args: &Value, sec_b: &Value) -> Vec<String> {
    match tool {
        "lf_deps_impact" => {
            let mut c: Vec<String> = sec_b["swept"]["aliases"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["coordinate"].as_str().unwrap().to_string())
                .collect();
            c.dedup();
            c
        }
        _ => vec![args["coordinate"].as_str().unwrap().to_string()],
    }
}

fn check_rg_truth(who: &str, union: &Core, deps1: &Core, side: &Side) {
    let mut checked = 0;
    for (tool, args) in calls() {
        if args.get("refs").is_some() {
            continue; // rg truth here is over default branches
        }
        let got = answer(union, who, tool, &args);
        let Some(b) = got["ok"]["results"].get("text_candidates") else {
            continue;
        };
        let mut pats: Vec<Pattern> = Vec::new();
        for c in coordinates_of(tool, &args, b) {
            let c = lanternfish_deps::query::parse_coordinate(&c).unwrap();
            pats.extend(deps_union::patterns(tool, &c));
        }
        let echoed: Vec<String> = b["swept"]["patterns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            echoed,
            pats.iter().map(Pattern::query).collect::<Vec<_>>(),
            "{who} {tool} {args}: the echo is the rule table's patterns"
        );
        // rg truth over every pattern: first line per file.
        let mut truth: BTreeMap<FileKey, u64> = BTreeMap::new();
        for p in &pats {
            for (k, l) in rg_files(side, p) {
                let e = truth.entry(k).or_insert(u64::MAX);
                *e = (*e).min(l);
            }
        }
        let graph = deps1_cites(deps1, who, tool, &args);
        let mut want_rows: BTreeMap<FileKey, u64> = BTreeMap::new();
        let mut want_in_graph = 0u64;
        let mut want_skips = BTreeSet::new();
        for ((repo, rf, path), line) in &truth {
            if unreadable(path) {
                want_skips.insert((repo.clone(), rf.clone()));
                continue;
            }
            if graph.contains(&cite_key(repo, rf, path)) {
                want_in_graph += 1;
            } else {
                want_rows.insert((repo.clone(), rf.clone(), path.clone()), *line);
            }
        }
        let rows = b["rows"].as_array().unwrap();
        assert_eq!(b["truncated"], json!(false), "{who} {tool} {args}");
        let got_rows: BTreeMap<FileKey, u64> = rows
            .iter()
            .map(|r| {
                let fe = r["first_evidence"].as_str().unwrap();
                let line: u64 = fe.rsplit_once("#L").unwrap().1.parse().unwrap();
                (
                    (
                        r["repo"].as_str().unwrap().to_string(),
                        r["ref"].as_str().unwrap().to_string(),
                        r["path"].as_str().unwrap().to_string(),
                    ),
                    line,
                )
            })
            .collect();
        assert_eq!(got_rows, want_rows, "{who} {tool} {args}: rows vs rg");
        assert_eq!(b["swept_in_graph"], json!(want_in_graph), "{who} {tool}");
        assert_eq!(b["total_files"], json!(want_rows.len()), "{who} {tool}");
        // Order: new repos first, then canonical (repo, ref, path).
        let keys: Vec<(bool, String, String, String)> = rows
            .iter()
            .map(|r| {
                (
                    r["repo_in_graph"].as_bool().unwrap(),
                    r["repo"].as_str().unwrap().into(),
                    r["ref"].as_str().unwrap().into(),
                    r["path"].as_str().unwrap().into(),
                )
            })
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted, "{who} {tool}: order");
        for r in rows {
            assert_eq!(r["provenance"], json!("text"));
            let in_graph = graph.iter().any(|c| {
                c.starts_with(&format!(
                    "{}@{}:",
                    r["repo"].as_str().unwrap(),
                    short(r["ref"].as_str().unwrap())
                ))
            });
            assert_eq!(r["repo_in_graph"], json!(in_graph), "{who} {tool} {r}");
        }
        // Path-only files are skips, never silent.
        let skips: BTreeSet<(String, String)> = got["ok"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["reason"] == "file_too_large")
            .map(|s| {
                (
                    s["scope"]["repo"].as_str().unwrap().to_string(),
                    s["scope"]["ref"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        for k in &want_skips {
            assert!(skips.contains(k), "{who} {tool}: missing skip {k:?}");
        }
        if !skips.is_empty() {
            assert_eq!(got["ok"]["complete"], json!(false));
            assert_eq!(b["complete"], json!(false));
        }
        // Replay: each echoed pattern through search_code finds the same
        // files.
        let mut replay: BTreeSet<FileKey> = BTreeSet::new();
        for q in &echoed {
            let r = answer(
                union,
                who,
                "search_code",
                &json!({"query": q, "syntax": "zoekt", "mode": "files", "k": null}),
            );
            for row in r["ok"]["results"].as_array().unwrap() {
                replay.insert((
                    row["repo"].as_str().unwrap().into(),
                    row["ref"].as_str().unwrap().into(),
                    row["path"].as_str().unwrap().into(),
                ));
            }
        }
        let readable: BTreeSet<FileKey> = truth
            .keys()
            .filter(|(_, _, p)| !unreadable(p))
            .cloned()
            .collect();
        assert_eq!(replay, readable, "{who} {tool} {args}: replay vs rg");
        checked += 1;
    }
    assert!(checked >= 6, "{checked}");
}

#[test]
fn the_text_section_is_rg_truth_for_alice() {
    let f = fx();
    check_rg_truth(
        "alice",
        &open(&f.full, Arm::Deps1Union),
        &open(&f.full, Arm::Deps1),
        &f.full,
    );
}

#[test]
fn the_text_section_is_rg_truth_for_bob() {
    let f = fx();
    check_rg_truth("bob", &bob_a(Arm::Deps1Union), &bob_a(Arm::Deps1), f.bob());
}

// ---------------------------------------------------------------------------
// Leaks at (repo, ref)
// ---------------------------------------------------------------------------

fn normalize(answers: &[Value]) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut tokens: Vec<String> = Vec::new();
    for a in answers {
        if let Some(t) = a["ok"]["snapshot"].as_str()
            && !seen.contains_key(t)
        {
            seen.insert(t.to_string(), seen.len());
            tokens.push(t.to_string());
        }
    }
    answers
        .iter()
        .map(|a| {
            let mut s = a.to_string();
            for (i, t) in tokens.iter().enumerate() {
                s = s.replace(t.as_str(), &format!("<snapshot {i}>"));
            }
            s
        })
        .collect()
}

#[test]
fn bob_sees_nothing_derived_from_hidden_repos_or_refs() {
    let f = fx();
    let a = bob_a(Arm::Deps1Union);
    let r = open(f.bob(), Arm::Deps1Union);
    let calls = calls();
    // Alice warms A first.
    for (t, x) in &calls {
        let _ = answer(&a, "alice", t, x);
    }
    let on_a: Vec<Value> = calls.iter().map(|(t, x)| answer(&a, "bob", t, x)).collect();
    let on_r: Vec<Value> = calls.iter().map(|(t, x)| answer(&r, "bob", t, x)).collect();
    for (i, ((tool, args), (x, y))) in calls
        .iter()
        .zip(normalize(&on_a).iter().zip(&normalize(&on_r)))
        .enumerate()
    {
        assert_eq!(x, y, "bob: call {i} {tool} {args} differs from the oracle");
    }
    for ((tool, args), ans) in calls.iter().zip(&on_a) {
        let req = args.to_string();
        let body = ans.to_string();
        for t in BOB_TAINT {
            if !req.contains(t) {
                assert!(!body.contains(t), "bob: {tool} {args} leaks {t:?}:\n{body}");
            }
        }
    }
    // The hidden repo and ref really are in alice's sweep.
    let al = answer(
        &a,
        "alice",
        "lf_deps_resolved_versions",
        &json!({"coordinate": "maven:com.example:widget", "refs": ["refs/heads/**"]}),
    )
    .to_string();
    for want in ["h/hiddenrepo", "private-zz.properties"] {
        assert!(al.contains(want), "alice misses {want}: {al}");
    }
}

// ---------------------------------------------------------------------------
// Shape, limit, budget
// ---------------------------------------------------------------------------

#[test]
fn a_text_only_dependent_is_a_new_row_with_its_evidence() {
    let c = open(&fx().full, Arm::Deps1Union);
    let got = answer(
        &c,
        "alice",
        "lf_deps_dependents",
        &json!({"coordinate": "maven:com.example:widget"}),
    );
    let b = &got["ok"]["results"]["text_candidates"];
    let row = b["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["repo"] == "h/textonly")
        .unwrap_or_else(|| panic!("{b}"));
    assert_eq!(row["repo_in_graph"], json!(false));
    assert_eq!(row["path"], json!("config/deps.properties"));
    assert_eq!(
        row["first_evidence"],
        json!("h/textonly@main:config/deps.properties#L2")
    );
    assert_eq!(row["line"], json!("widget.coord=com.example:widget:1.2.0"));
    assert_eq!(row["file_class"], json!("properties"));
    // A known repo's uncited file is an ALSO row.
    let also = b["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["path"] == "extra/notes.properties")
        .unwrap();
    assert_eq!(also["repo_in_graph"], json!(true));
    // Section A rows are marked graph.
    for r in got["ok"]["results"]["results"].as_array().unwrap() {
        assert_eq!(r["provenance"], json!("graph"));
    }
    let text = got["text"].as_str().unwrap();
    assert!(
        text.contains("-- text matches not in the graph (provenance: text; "),
        "{text}"
    );
    assert!(text.contains("sweep incomplete: see skipped"), "{text}");
    assert!(
        text.contains("NEW h/textonly@main:config/deps.properties#L2 [properties]"),
        "{text}"
    );
    assert!(text.contains("ALSO h/consumer@main:extra/notes.properties#L1"));
    assert!(
        text.contains("\nswept: com.example:widget (group_artifact)"),
        "{text}"
    );
    // The huge build file is a skip, so the answer is incomplete.
    assert_eq!(got["ok"]["complete"], json!(false));
}

#[test]
fn section_a_equals_deps1_without_the_union_additions() {
    let f = fx();
    let (u, d) = (open(&f.full, Arm::Deps1Union), open(&f.full, Arm::Deps1));
    for (tool, args) in calls() {
        let x = answer(&u, "alice", tool, &args);
        let y = answer(&d, "alice", tool, &args);
        if y.get("err").is_some() {
            assert_eq!(x, y, "{tool} {args}: errors are deps1's");
            continue;
        }
        let mut xr = x["ok"]["results"].clone();
        xr.as_object_mut().unwrap().remove("text_candidates");
        for k in ["results", "unresolved"] {
            if let Some(rows) = xr.get_mut(k).and_then(Value::as_array_mut) {
                for r in rows {
                    r.as_object_mut().unwrap().remove("provenance");
                }
            }
        }
        assert_eq!(xr, y["ok"]["results"], "{tool} {args}");
    }
}

#[test]
fn a_dependent_cut_by_limit_is_never_a_text_row() {
    let c = open(&fx().full, Arm::Deps1Union);
    let got = answer(
        &c,
        "alice",
        "lf_deps_dependents",
        &json!({"coordinate": "maven:com.example:widget", "limit": 1}),
    );
    assert_eq!(got["ok"]["results"]["results"].as_array().unwrap().len(), 1);
    let rows = got["ok"]["results"]["text_candidates"]["rows"]
        .as_array()
        .unwrap();
    for cited in [("h/gradleapp", "build.gradle"), ("h/consumer", "pom.xml")] {
        assert!(
            !rows
                .iter()
                .any(|r| r["repo"] == cited.0 && r["path"] == cited.1),
            "{cited:?} is in the full graph answer: {rows:?}"
        );
    }
    assert_eq!(got["ok"]["truncation_reason"]["kind"], json!("k_limit"));
}

#[test]
fn a_budget_cut_is_incomplete_with_a_search_code_call_per_ref() {
    let f = fx();
    let c = core_with(
        &f.full,
        Arc::new(AllVisible::new(t0())),
        Arm::Deps1Union,
        Budgets {
            verify_bytes_batch: 1,
            ..Budgets::default()
        },
    );
    let got = answer(
        &c,
        "alice",
        "lf_deps_dependents",
        &json!({"coordinate": "maven:com.example:widget"}),
    );
    let env = &got["ok"];
    assert_eq!(env["complete"], json!(false), "{env}");
    assert_eq!(env["truncation_reason"]["kind"], json!("budget"), "{env}");
    assert_eq!(env["results"]["text_candidates"]["complete"], json!(false));
    let budget: Vec<&Value> = env["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "budget")
        .collect();
    assert!(!budget.is_empty(), "{env}");
    for s in budget {
        assert!(s["scope"]["repo"].is_string() && s["scope"]["ref"].is_string());
        let hint = s["suggested"]["hint"].as_str().unwrap();
        let start = hint.find('{').unwrap();
        let end = hint.rfind('}').unwrap();
        let call: Value = serde_json::from_str(&hint[start..=end]).unwrap();
        assert_eq!(call["k"], Value::Null);
        assert_eq!(call["syntax"], json!("zoekt"));
        // The suggested call is valid search_code input.
        let r = answer(&c, "alice", "search_code", &call);
        assert!(r.get("ok").is_some(), "{r}");
    }
}

/// Trees of `h/widget` are too large to list.
#[derive(Debug, Default)]
struct WidgetTooLarge(MirrorTrees);

impl TreeSource for WidgetTooLarge {
    fn list(
        &self,
        repo: &RepoInfo,
        tree: &str,
        rules: &lanternfish_core::SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> anyhow::Result<Arc<TreeListing>> {
        if repo.id == "h/widget" {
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
        cancel: &CancelToken,
    ) -> anyhow::Result<Vec<Option<bool>>> {
        self.0.contains(repo, commit, tips, cancel)
    }
}

/// The sweep finds build files it cannot read by listing: a tree that is
/// too much to list leaves its ref open, and says so.
#[test]
fn a_tree_too_large_to_list_leaves_the_sweep_incomplete() {
    let f = fx();
    let a = json!({"coordinate": "maven:com.example:widget"});
    let core = Core::with_config(
        Arc::new(StaticSource::new(f.full.snap.clone())),
        Arc::new(AllVisible::new(t0())),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Deps1Union, Some(DepsDb::open(&f.full.graph).unwrap()))
                .unwrap(),
            trees: Some(Arc::new(WidgetTooLarge::default())),
            ..Default::default()
        },
    );
    let budget = |v: &Value| -> BTreeSet<String> {
        v["ok"]["skipped"]
            .as_array()
            .unwrap_or_else(|| panic!("{v}"))
            .iter()
            .filter(|s| s["reason"] == "budget")
            .map(|s| s["scope"]["repo"].as_str().unwrap().to_owned())
            .collect()
    };
    let plain = answer(
        &open(&f.full, Arm::Deps1Union),
        "alice",
        "lf_deps_dependents",
        &a,
    );
    assert!(budget(&plain).is_empty(), "{plain}");
    let got = answer(&core, "alice", "lf_deps_dependents", &a);
    assert_eq!(
        budget(&got),
        BTreeSet::from(["h/widget".to_owned()]),
        "{got}"
    );
    let env = &got["ok"];
    assert_eq!(env["complete"], json!(false), "{env}");
    let text = |v: &Value| v["ok"]["results"]["text_candidates"].clone();
    assert_eq!(text(&got)["complete"], json!(false), "{env}");
    assert_eq!(text(&got)["results"], text(&plain)["results"], "{env}");
}

/// The sweep keeps the files of all its patterns up to the bytes one
/// answer may hold, and names the refs of those it left out.
#[test]
fn a_sweep_past_the_room_for_its_files_is_incomplete() {
    let f = fx();
    let a = json!({"coordinate": "maven:com.example:widget"});
    let all = || Arc::new(AllVisible::new(t0()));
    let run = |held_bytes: usize| {
        let b = Budgets {
            held_bytes,
            ..Budgets::default()
        };
        let c = core_with(&f.full, all(), Arm::Deps1Union, b);
        answer(&c, "alice", "lf_deps_dependents", &a)["ok"].clone()
    };
    let (whole, got) = (run(256 << 20), run(1));
    let budget = |v: &Value| {
        v["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["reason"] == "budget")
            .count()
    };
    assert_eq!(budget(&whole), 0, "{whole}");
    assert!(budget(&got) > 0, "{got}");
    assert_eq!(got["complete"], json!(false), "{got}");
    assert_eq!(got["results"]["text_candidates"]["complete"], json!(false));

    // The bound is on the files of all patterns together, not only on each
    // search, whose results take a third less here.
    let least = (1..200).map(|i| i * 50).find(|b| budget(&run(*b)) == 0);
    assert!(least.is_some_and(|b| b > 4_000), "{least:?}");
}

#[test]
fn impact_sweeps_only_visible_published_names_at_depth_one() {
    let a = bob_a(Arm::Deps1Union);
    let got = answer(&a, "bob", "lf_deps_impact", &json!({"repo": "h/widget"}));
    let sw = &got["ok"]["results"]["text_candidates"]["swept"];
    assert_eq!(sw["depth"], json!(1));
    let coords: BTreeSet<&str> = sw["aliases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["coordinate"].as_str().unwrap())
        .collect();
    assert_eq!(coords, BTreeSet::from(["maven:com.example:widget"]));
}

#[test]
#[ignore = "needs eval/agent-tasks2 (not in the public tree)"]
fn the_rule_table_names_no_task_coordinate() {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/agent-tasks2");
    if !p.exists() {
        eprintln!("skipped: eval/agent-tasks2 is not in this checkout");
        return;
    }
    // Hermetic overfitting guard (§6): the coordinates the in-repo task
    // prompts name (the `prompt` field only; never answers or sealed keys)
    // never appear in the rule table.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/agent-tasks2/tasks");
    let mut names: BTreeSet<String> = BTreeSet::new();
    let re = regex::Regex::new(r"\b(maven|npm|go|pypi|cargo|nuget):([A-Za-z0-9@/_.:-]+)").unwrap();
    let mut prompts = 0;
    for e in walk(&root) {
        if e.extension().is_some_and(|x| x == "json") {
            let Ok(v) = serde_json::from_str::<Value>(&std::fs::read_to_string(&e).unwrap()) else {
                continue;
            };
            let Some(prompt) = v["prompt"].as_str() else {
                continue;
            };
            prompts += 1;
            for c in re.captures_iter(prompt) {
                for part in c[2].split([':', '/', '.']) {
                    if part.len() >= 4 {
                        names.insert(part.to_ascii_lowercase());
                    }
                }
            }
        }
    }
    assert!(prompts > 0, "no task prompts under {}", root.display());
    let mut table = String::new();
    for (n, classes) in deps_union::RULES {
        table.push_str(n);
        for (c, re) in *classes {
            table.push_str(&format!(" {c} {re}"));
        }
    }
    table.push_str(&deps_union::STOPLIST.join(" "));
    // The followup templates and fixed phrases too.
    for (n, classes) in deps_followup::RULES {
        table.push_str(n);
        for (c, re) in *classes {
            table.push_str(&format!(" {c} {re}"));
        }
    }
    for (k, v) in deps_followup::COVERS {
        table.push_str(&format!(" {k} {v}"));
    }
    table.push_str(&format!(
        " {} {}",
        deps_followup::WHY,
        deps_followup::HEADER
    ));
    let table = table.to_ascii_lowercase();
    let generic = [
        "json",
        "lock",
        "toml",
        "gradle",
        "maven",
        "build",
        "version",
        "properties",
    ];
    for n in names {
        if generic.contains(&n.as_str()) {
            continue;
        }
        assert!(!table.contains(&n), "the rule table names {n:?}");
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[test]
fn section_b_is_cut_from_the_end_with_exact_totals() {
    let c = open(&fx().full, Arm::Deps1Union);
    let got = answer(
        &c,
        "alice",
        "lf_deps_dependents",
        &json!({"coordinate": "maven:org.bulk:many"}),
    );
    let env = &got["ok"];
    let b = &env["results"]["text_candidates"];
    assert_eq!(b["truncated"], json!(true), "{b}");
    assert_eq!(b["total_files"], json!(300));
    assert_eq!(b["total_repos"], json!(1));
    let rows = b["rows"].as_array().unwrap();
    assert!(!rows.is_empty() && rows.len() < 300, "{}", rows.len());
    // The kept rows are the head of the canonical order.
    for (i, r) in rows.iter().enumerate() {
        assert_eq!(r["path"], json!(format!("conf/c{i:03}.properties")));
    }
    assert_eq!(env["complete"], json!(false));
    assert_eq!(env["truncation_reason"]["kind"], json!("cap"));
    let text = got["text"].as_str().unwrap();
    assert!(
        text.contains(&format!(
            "… {} more rows not shown (response cap)",
            300 - rows.len()
        )),
        "{text}"
    );
    let body = text.split("\ncomplete: false").next().unwrap();
    let sec_b = &body[body.find("-- text matches").unwrap()..];
    assert!(
        sec_b.len() <= deps_union::SECTION_B_CAPS.concise,
        "{}",
        sec_b.len()
    );
}

#[test]
fn impact_sweeps_at_most_eight_published_coordinates() {
    let c = open(&fx().full, Arm::Deps1Union);
    let got = answer(&c, "alice", "lf_deps_impact", &json!({"repo": "h/multi"}));
    let env = &got["ok"];
    let coords: BTreeSet<&str> = env["results"]["text_candidates"]["swept"]["aliases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["coordinate"].as_str().unwrap())
        .collect();
    assert_eq!(
        coords.len(),
        deps_union::MAX_IMPACT_COORDINATES,
        "{coords:?}"
    );
    // The first eight in canonical order.
    let want: BTreeSet<String> = (0..8).map(|i| format!("npm:multi-pkg-{i}")).collect();
    assert_eq!(
        coords,
        want.iter().map(String::as_str).collect::<BTreeSet<_>>()
    );
    let cap: Vec<&Value> = env["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "cap")
        .collect();
    assert_eq!(cap.len(), 1, "{env}");
    assert_eq!(cap[0]["count"], json!(2));
    assert_eq!(cap[0]["scope"]["repo"], json!("h/multi"));
    assert_eq!(env["complete"], json!(false));
    // The target's own publishing manifests are graph facts, never rows.
    assert!(
        env["results"]["text_candidates"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["repo"] != "h/multi"),
        "{env}"
    );
}

#[test]
fn the_publisher_manifest_is_never_a_text_row() {
    let c = open(&fx().full, Arm::Deps1Union);
    for (tool, args) in [
        (
            "lf_deps_dependents",
            json!({"coordinate": "maven:com.example:widget"}),
        ),
        ("lf_deps_impact", json!({"repo": "h/ui"})),
    ] {
        let got = answer(&c, "alice", tool, &args);
        let rows = got["ok"]["results"]["text_candidates"]["rows"]
            .as_array()
            .unwrap();
        for (repo, path) in [("h/widget", "pom.xml"), ("h/ui", "package.json")] {
            assert!(
                !rows.iter().any(|r| r["repo"] == repo && r["path"] == path),
                "{tool}: {repo}:{path} is the publisher's own manifest: {rows:?}"
            );
        }
    }
}

#[test]
fn the_union_cap_cut_is_flagged_only_when_deps1_would_keep_it() {
    let f = fx();
    let (u, d) = (open(&f.full, Arm::Deps1Union), open(&f.full, Arm::Deps1));
    let args = json!({"coordinate": "npm:bulk-dep", "limit": 150});
    let x = answer(&u, "alice", "lf_deps_dependents", &args);
    let y = answer(&d, "alice", "lf_deps_dependents", &args);
    let xn = x["ok"]["results"]["results"].as_array().unwrap().len();
    let yn = y["ok"]["results"]["results"].as_array().unwrap().len();
    let deps1_capped = y["ok"]["truncation_reason"]["kind"] == json!("cap");
    let flag = x["ok"]["results"]["text_candidates"]["section_a_cut_by_union_cap"].clone();
    assert_eq!(
        flag,
        json!(xn < yn && !deps1_capped),
        "union {xn} deps1 {yn}"
    );
    // This fixture sits between the two caps, so the flag is exercised.
    assert_eq!(
        flag,
        json!(true),
        "union {xn} deps1 {yn} deps1_capped {deps1_capped}"
    );
    assert_eq!(x["ok"]["truncation_reason"]["kind"], json!("cap"));
    // Every other call leaves it false.
    for (tool, args) in calls() {
        let g = answer(&u, "alice", tool, &args);
        if let Some(b) = g["ok"]["results"].get("text_candidates") {
            assert_eq!(
                b["section_a_cut_by_union_cap"],
                json!(false),
                "{tool} {args}"
            );
        }
    }
}

/// The instrument compares against deps1's own rows: the `provenance`
/// marks the union adds never push the deps1 probe over its caps. Near
/// deps1's structured cap, every call where the union kept fewer rows than
/// deps1 (and deps1 was not cap-cut) is flagged.
#[test]
fn the_union_cap_flag_probes_deps1_without_the_provenance_marks() {
    let f = fx();
    let (u, d) = (open(&f.full, Arm::Deps1Union), open(&f.full, Arm::Deps1));
    let mut exercised = 0;
    for limit in [150, 170, 176, 178, 180, 182, 190, 200] {
        let args = json!({"coordinate": "npm:bulk-dep", "limit": limit});
        let x = answer(&u, "alice", "lf_deps_dependents", &args);
        let y = answer(&d, "alice", "lf_deps_dependents", &args);
        let xn = x["ok"]["results"]["results"].as_array().unwrap().len();
        let yn = y["ok"]["results"]["results"].as_array().unwrap().len();
        let deps1_capped = y["ok"]["truncation_reason"]["kind"] == json!("cap");
        let flag = &x["ok"]["results"]["text_candidates"]["section_a_cut_by_union_cap"];
        assert_eq!(
            flag,
            &json!(xn < yn && !deps1_capped),
            "limit {limit}: union {xn} deps1 {yn} deps1_capped {deps1_capped}"
        );
        if xn < yn && !deps1_capped {
            exercised += 1;
        }
    }
    assert!(
        exercised >= 4,
        "the fixture no longer sits between the caps"
    );
}

/// Section B reaches the agent in the text, in both formats: the whole
/// text fits the text cap uncut (graph rows are cut first, flagged), so
/// the detailed text is the whole pretty JSON and the concise text holds
/// the section-B header.
#[test]
fn section_b_reaches_the_text_in_both_formats() {
    let f = fx();
    let u = open(&f.full, Arm::Deps1Union);
    for limit in [50, 100, 150, 200] {
        for fmt in ["concise", "detailed"] {
            for (tool, coord) in [
                ("lf_deps_dependents", "npm:bulk-dep"),
                ("lf_deps_resolved_versions", "npm:bulk-dep"),
                ("lf_deps_dependents", "maven:org.bulk:many"),
            ] {
                let args = json!({"coordinate": coord, "limit": limit, "response_format": fmt});
                let got = answer(&u, "alice", tool, &args);
                let text = got["text"].as_str().unwrap();
                assert!(text.len() <= tools::MAX_TEXT_BYTES, "{tool} {limit} {fmt}");
                assert!(
                    !text.contains("(text truncated; structuredContent has the full answer)"),
                    "{tool} {coord} {limit} {fmt}: the text was cut"
                );
                let tc = &got["ok"]["results"]["text_candidates"];
                if fmt == "detailed" {
                    let doc: Value = serde_json::from_str(text).unwrap();
                    assert_eq!(&doc["results"]["text_candidates"], tc, "{tool} {limit}");
                } else {
                    assert!(
                        text.contains("-- text matches not in the graph (provenance: text;"),
                        "{tool} {coord} {limit} {fmt}"
                    );
                }
                // A graph cut made for the text is a cap cut, never silent.
                let graph_cut = got["ok"]["results"]["truncated"] == json!(true);
                if graph_cut {
                    assert_eq!(got["ok"]["complete"], json!(false));
                    assert_ne!(got["ok"]["truncation_reason"], Value::Null);
                }
            }
        }
    }
    // The detailed text of a large section A was cut before; the fit now
    // cuts graph rows deps1 keeps, and the instrument says so.
    let d = open(&f.full, Arm::Deps1);
    let args = json!({"coordinate": "npm:bulk-dep", "limit": 150, "response_format": "detailed"});
    let x = answer(&u, "alice", "lf_deps_dependents", &args);
    let y = answer(&d, "alice", "lf_deps_dependents", &args);
    let xn = x["ok"]["results"]["results"].as_array().unwrap().len();
    let yn = y["ok"]["results"]["results"].as_array().unwrap().len();
    assert!(xn < yn, "union {xn} deps1 {yn}");
    assert_eq!(x["ok"]["truncation_reason"]["kind"], json!("cap"));
    assert_eq!(
        x["ok"]["results"]["text_candidates"]["section_a_cut_by_union_cap"],
        json!(y["ok"]["truncation_reason"]["kind"] != json!("cap"))
    );
}

/// `lf_deps_impact`: a dependent the graph lists only under
/// `excluded_by_scope` (a test-scope edge) is a known repo in section B,
/// never a new one.
#[test]
fn an_excluded_by_scope_dependent_is_not_a_new_repo() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let test_dep = "<project>\n  <groupId>org.t</groupId>\n  <artifactId>tapp</artifactId>\n  <version>1.0</version>\n  <dependencies>\n    <dependency><groupId>com.example</groupId><artifactId>lib</artifactId><version>1.0</version><scope>test</scope></dependency>\n  </dependencies>\n</project>\n";
    let specs: Vec<RepoSpec> = vec![
        (
            "h/lib",
            "main",
            vec![("main", vec![("pom.xml", pom("com.example", "lib", &[]))])],
        ),
        (
            "h/tapp",
            "main",
            vec![("main", vec![("pom.xml", test_dep.to_string())])],
        ),
        (
            "h/capp",
            "main",
            vec![(
                "main",
                vec![("pom.xml", pom("org.c", "capp", &[("com.example", "lib")]))],
            )],
        ),
    ];
    let m = make_corpus(&dir.path().join("mirrors"), "excl", specs);
    let sd = side(&m, &dir.path().join("s"));
    let u = open(&sd, Arm::Deps1Union);
    let got = answer(&u, "alice", "lf_deps_impact", &json!({"repo": "h/lib"}));
    let r = &got["ok"]["results"];
    let excluded: Vec<&str> = r["excluded_by_scope"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["repo"].as_str().unwrap())
        .collect();
    assert_eq!(excluded, ["h/tapp"], "{r}");
    let tc = &r["text_candidates"];
    let rows = tc["rows"].as_array().unwrap();
    let tapp: Vec<&Value> = rows
        .iter()
        .filter(|x| x["repo"] == json!("h/tapp"))
        .collect();
    assert_eq!(tapp.len(), 1, "{tc}");
    assert_eq!(tapp[0]["repo_in_graph"], json!(true));
    assert_eq!(tc["new_repos"], json!(0), "{tc}");
    let text = got["text"].as_str().unwrap();
    assert!(!text.contains("NEW h/tapp@"), "{text}");
    assert!(text.contains("ALSO h/tapp@"), "{text}");
}

// ---------------------------------------------------------------------------
// The followup arm (design §4.1, §4.2) and deps1_verify (§4.3)
// ---------------------------------------------------------------------------

/// Run one suggested call as the agent would: its tool and arguments as
/// given.
fn run_suggested(core: &Core, who: &str, call: &Value) -> Value {
    let tool = call["tool"].as_str().unwrap();
    answer(core, who, tool, &call["arguments"])
}

fn repos_counted(v: &Value) -> BTreeSet<String> {
    v["ok"]["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| r["repo"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn followup_section_a_and_envelope_equal_deps1() {
    let f = fx();
    let (u, d) = (open(&f.full, Arm::Deps1Followup), open(&f.full, Arm::Deps1));
    for (tool, args) in calls() {
        let x = answer(&u, "alice", tool, &args);
        let y = answer(&d, "alice", tool, &args);
        if y.get("err").is_some() {
            assert_eq!(x, y, "{tool} {args}: errors are deps1's");
            continue;
        }
        let fu = x["ok"]["results"]["follow_up"].clone();
        assert_eq!(fu["required"], json!(true), "{tool} {args}");
        let mut xo = x["ok"].clone();
        xo["results"].as_object_mut().unwrap().remove("follow_up");
        let (xs, ys) = (
            normalize(&[json!({"ok": xo})]),
            normalize(&[json!({"ok": y["ok"].clone()})]),
        );
        assert_eq!(xs, ys, "{tool} {args}");
        if args["response_format"] == "detailed" {
            // The detailed text is the JSON, follow_up included.
            assert!(x["text"].as_str().unwrap().contains("\"follow_up\""));
            continue;
        }
        // The text is deps1's with the follow-up block inserted.
        let block = format!("\n{}", deps_followup::text(&fu));
        let xt = x["text"].as_str().unwrap();
        assert!(xt.contains(&block), "{tool} {args}: {xt}");
        let x_snap = x["ok"]["snapshot"].as_str().unwrap();
        let y_snap = y["ok"]["snapshot"].as_str().unwrap();
        assert_eq!(
            xt.replacen(&block, "", 1).replace(x_snap, "<s>"),
            y["text"].as_str().unwrap().replace(y_snap, "<s>"),
            "{tool} {args}"
        );
    }
}

#[test]
fn every_suggested_call_runs_and_covers_the_text_only_dependent() {
    let c = open(&fx().full, Arm::Deps1Followup);
    for (tool, args) in [
        (
            "lf_deps_dependents",
            json!({"coordinate": "maven:com.example:widget"}),
        ),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": "maven:com.example:widget"}),
        ),
        ("lf_deps_impact", json!({"repo": "h/widget"})),
    ] {
        let got = answer(&c, "alice", tool, &args);
        let calls = got["ok"]["results"]["follow_up"]["calls"]
            .as_array()
            .unwrap_or_else(|| panic!("{got}"))
            .clone();
        assert!(!calls.is_empty() && calls.len() <= deps_followup::MAX_CALLS);
        let mut seen = BTreeSet::new();
        for call in &calls {
            assert_eq!(call["tool"], "search_code", "{call}");
            let r = run_suggested(&c, "alice", call);
            assert!(r.get("err").is_none(), "{tool}: {call} -> {r}");
            seen.extend(repos_counted(&r));
        }
        // The text-only dependent the graph misses, and the graph's own
        // dependents, are all counted by the suggested searches.
        for want in ["h/textonly", "h/consumer", "h/gradleapp", "h/unres"] {
            assert!(seen.contains(want), "{tool}: {want} not in {seen:?}");
        }
        // The npm import the graph also misses, through the npm template.
        let ui = answer(
            &c,
            "alice",
            "lf_deps_dependents",
            &json!({"coordinate": "npm:acme-ui"}),
        );
        let mut ui_seen = BTreeSet::new();
        for call in ui["ok"]["results"]["follow_up"]["calls"]
            .as_array()
            .unwrap()
        {
            ui_seen.extend(repos_counted(&run_suggested(&c, "alice", call)));
        }
        assert!(ui_seen.contains("h/textonly"), "{ui_seen:?}");
    }
}

#[test]
fn the_unparsed_call_is_scoped_to_the_visible_repos_with_gaps() {
    let args = json!({"coordinate": "maven:com.example:widget"});
    let last_scope = |core: &Core, who: &str| -> Option<Value> {
        let got = answer(core, who, "lf_deps_resolved_versions", &args);
        got["ok"]["results"]["follow_up"]["calls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["covers"].as_str().unwrap().starts_with("any mention"))
            .map(|c| c["arguments"]["scope"].clone())
    };
    let a = bob_a(Arm::Deps1Followup);
    assert_eq!(
        last_scope(&a, "alice"),
        Some(json!({"repos": ["h/hiddenrepo", "h/unres"]}))
    );
    assert_eq!(last_scope(&a, "bob"), Some(json!({"repos": ["h/unres"]})));
    // A coordinate with no gaps gets no scoped call.
    let ui = answer(
        &a,
        "bob",
        "lf_deps_resolved_versions",
        &json!({"coordinate": "npm:acme-ui"}),
    );
    assert!(
        ui["ok"]["results"]["follow_up"]["calls"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["arguments"].get("scope").is_none()),
        "{ui}"
    );
}

#[test]
fn impact_follow_up_lists_published_names_and_a_publishes_call_past_the_cap() {
    let c = open(&fx().full, Arm::Deps1Followup);
    let got = answer(&c, "alice", "lf_deps_impact", &json!({"repo": "h/multi"}));
    let fu = &got["ok"]["results"]["follow_up"];
    let calls = fu["calls"].as_array().unwrap();
    assert_eq!(calls.len(), deps_followup::MAX_CALLS);
    assert_eq!(fu["calls_total"], json!(10));
    assert_eq!(fu["omitted"], json!(6));
    assert_eq!(calls[4]["tool"], "lf_deps_publishes");
    assert_eq!(calls[4]["arguments"], json!({"repo": "h/multi"}));
    let r = run_suggested(&c, "alice", &calls[4]);
    assert!(r.get("err").is_none(), "{r}");
    let text = got["text"].as_str().unwrap();
    assert!(text.contains(deps_followup::HEADER), "{text}");
    assert!(text.contains("(6 of 10 searches not listed"), "{text}");
}

/// The verify_claims calls of the deps1_verify battery.
fn verify_calls() -> Vec<(&'static str, Value)> {
    vec![
        (
            "verify_claims",
            json!({"claims": [
                {"repo": "h/consumer", "kind": "depends_on",
                 "subject": {"coordinate": "maven:com.example:widget"}},
                {"repo": "h/consumer", "kind": "contains", "subject": {"query": "7.7.7"}},
                {"repo": "h/hiddenrepo", "kind": "contains", "subject": {"query": "widget"}},
                {"repo": "h/consumer@private", "kind": "contains", "subject": {"query": "widget"}},
                {"repo": "h/unres", "kind": "resolved_version_in_range",
                 "subject": {"coordinate": "maven:com.example:widget", "range": ">=1"}}
            ]}),
        ),
        (
            "verify_claims",
            json!({"claims": [{"repo": "h/widget", "kind": "publishes",
                               "subject": {"coordinate": "maven:com.example:zeta-secret-artifact"}}]}),
        ),
    ]
}

#[test]
fn verify_claims_is_served_and_runs_on_deps1_verify_only() {
    let f = fx();
    let v = open(&f.full, Arm::Deps1Verify);
    for (tool, args) in verify_calls() {
        let got = answer(&v, "alice", tool, &args);
        assert!(got.get("err").is_none(), "{got}");
    }
    let d1 = open(&f.full, Arm::Deps1);
    let (tool, args) = &verify_calls()[0];
    assert_eq!(
        answer(&d1, "alice", tool, args)["err"]["error"]["code"],
        json!("unknown_tool")
    );
}

/// The A-vs-R leak property for the followup and verify arms: every call
/// bob makes on the full corpus (A) equals the same call on a corpus of
/// his visible refs only (R), and no hidden-only string appears.
#[test]
fn bob_sees_nothing_hidden_on_the_followup_and_verify_arms() {
    let f = fx();
    for arm in [Arm::Deps1Followup, Arm::Deps1Verify] {
        let a = bob_a(arm);
        let r = open(f.bob(), arm);
        let mut battery = calls();
        if arm == Arm::Deps1Verify {
            battery.extend(verify_calls());
        }
        for (t, x) in &battery {
            let _ = answer(&a, "alice", t, x);
        }
        let on_a: Vec<Value> = battery
            .iter()
            .map(|(t, x)| answer(&a, "bob", t, x))
            .collect();
        let on_r: Vec<Value> = battery
            .iter()
            .map(|(t, x)| answer(&r, "bob", t, x))
            .collect();
        for (i, ((tool, args), (x, y))) in battery
            .iter()
            .zip(normalize(&on_a).iter().zip(&normalize(&on_r)))
            .enumerate()
        {
            assert_eq!(
                x, y,
                "{arm} bob: call {i} {tool} {args} differs from the oracle"
            );
        }
        for ((tool, args), ans) in battery.iter().zip(&on_a) {
            let req = args.to_string();
            let body = ans.to_string();
            for t in BOB_TAINT.iter().chain(&["hid.missing", "mod2/pom.xml"]) {
                if !req.contains(t) {
                    assert!(
                        !body.contains(t),
                        "{arm} bob: {tool} {args} leaks {t:?}:\n{body}"
                    );
                }
            }
        }
    }
}

/// The batch config (design §5) records the rule digests it was frozen
/// with; a rule-table or template change fails here, so it cannot reach a
/// pre-registered batch silently.
#[test]
#[ignore = "needs eval/agent-tasks2 (not in the public tree)"]
fn the_batch_config_records_the_current_rule_digests() {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/agent-tasks2");
    if !p.exists() {
        eprintln!("skipped: eval/agent-tasks2 is not in this checkout");
        return;
    }
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../eval/agent-tasks2/batches/deps-experiment.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    let got = json!({"union": deps_union::rules_digest(),
                     "followup": deps_followup::rules_digest()});
    assert_eq!(
        v["rules_digests"], got,
        "a rule change means a new pre-registration (design §5): record the new digests \
         under a new batch name"
    );
}

/// The follow-up block is never cut: on a section A near deps1's caps (200
/// dependents), the concise text carries the whole block, the detailed
/// text is the whole pretty JSON, and the structured answer the whole
/// list.
#[test]
fn the_text_cap_never_cuts_the_follow_up_block() {
    let c = open(&fx().full, Arm::Deps1Followup);
    for tool in ["lf_deps_dependents", "lf_deps_resolved_versions"] {
        for fmt in ["concise", "detailed"] {
            let args = json!({"coordinate": "npm:bulk-dep", "limit": 200, "response_format": fmt});
            let got = answer(&c, "alice", tool, &args);
            let fu = &got["ok"]["results"]["follow_up"];
            assert!(
                !fu["calls"].as_array().unwrap().is_empty(),
                "{tool} {fmt}: {got}"
            );
            let text = got["text"].as_str().unwrap();
            if fmt == "concise" {
                assert!(
                    text.contains(&deps_followup::text(fu)),
                    "{tool} {fmt}: the block is cut:\n{}",
                    &text[text.len().saturating_sub(2000)..]
                );
            } else {
                // The detailed text is the whole pretty JSON: section A is
                // cut (flagged, `cap`) until it fits the text cap uncut.
                let doc: Value = serde_json::from_str(text)
                    .unwrap_or_else(|_| panic!("{tool} {fmt}: the detailed text was cut"));
                assert_eq!(&doc["results"]["follow_up"], fu, "{tool} {fmt}");
            }
            assert!(
                !text.contains("(text truncated; structuredContent has the full answer)"),
                "{tool} {fmt}: the text was cut"
            );
            assert!(text.len() <= tools::MAX_TEXT_BYTES, "{tool} {fmt}");
        }
    }
}

/// The graph's `limit` and the response cap can cut one answer together:
/// each is named, wherever the size fell.
#[test]
fn deps_answers_name_every_cut() {
    let f = fx();
    let c = open(&f.full, Arm::Deps);
    let (mut both, mut limit_only) = (0, 0);
    for fmt in ["concise", "detailed"] {
        for limit in [1, 10, 50, 100, 150, 190, 199, 200] {
            let args =
                json!({"coordinate": "npm:bulk-dep", "limit": limit, "response_format": fmt});
            let v = answer(&c, "alice", "lf_deps_dependents", &args);
            let (e, r) = (&v["ok"], &v["ok"]["results"]);
            let shown = r["results"].as_array().unwrap().len() as u64;
            let total = r["total"].as_u64().unwrap();
            let mut want = BTreeSet::new();
            if total > limit {
                want.insert("k_limit");
            }
            if shown < total.min(limit) {
                want.insert("cap");
            }
            let t = &e["truncation_reason"];
            let also = t["also"].as_array().into_iter().flatten();
            let named: BTreeSet<&str> = std::iter::once(&t["kind"])
                .chain(also)
                .filter_map(Value::as_str)
                .collect();
            assert_eq!(named, want, "{args}: {t}");
            both += usize::from(want.len() == 2);
            limit_only += usize::from(want.len() == 1 && want.contains("k_limit"));
        }
    }
    assert!(both > 0 && limit_only > 0, "{both} {limit_only}");
}

/// A core of any arm over the full fixture.
fn arm_core(arm: Arm, budgets: Budgets) -> Core {
    let deps = arm
        .has_deps()
        .then(|| DepsDb::open(&fx().full.graph).unwrap());
    Core::with_config(
        Arc::new(StaticSource::new(fx().full.snap.clone())),
        Arc::new(AllVisible::new(t0())),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(arm, deps).unwrap(),
            budgets,
            ..Default::default()
        },
    )
}

/// `(tool, arguments, budgets)`: calls that two cuts shorten, on an arm
/// that serves the tool.
fn double_cuts() -> Vec<(&'static str, Value, Budgets)> {
    let bytes = |verify_bytes_batch, response_bytes| Budgets {
        verify_bytes_batch,
        verify_bytes_interactive: verify_bytes_batch,
        response_bytes,
        ..Budgets::default()
    };
    let (all, wide) = (1 << 30, 256 << 10);
    let bulk =
        |fmt: &str| json!({"coordinate": "npm:bulk-dep", "limit": 199, "response_format": fmt});
    vec![
        (
            "search_code",
            json!({"query": "org.bulk:many", "k": 5}),
            bytes(all, 700),
        ),
        (
            "search_code",
            json!({"query": "org.bulk:many", "k": 1}),
            bytes(200, wide),
        ),
        ("glob", json!({"pattern": "**", "k": 5}), bytes(all, 400)),
        (
            "where_else",
            json!({"target": {"snippet": "dep=org.bulk:many"}, "k": 5}),
            bytes(all, 400),
        ),
        (
            "where_else",
            json!({"target": {"snippet": "dep=org.bulk:many"}, "k": 1}),
            bytes(200, wide),
        ),
        (
            "compare_revisions",
            json!({"repo": "h/consumer", "base": "main", "head": "private", "patch": true, "k": 1}),
            bytes(1, wide),
        ),
        (
            "search_sets",
            json!({"terms": {"A": {"query": "widget"}}, "expr": "NOT A", "within": "ref",
                "refs": ["refs/**"], "limit": 1}),
            bytes(1, wide),
        ),
        (
            "verify_claims",
            json!({"claims": [{"id": "i".repeat(100 << 10), "repo": "h/consumer",
                "kind": "contains", "subject": {"query": "widget"}}]}),
            bytes(1, wide),
        ),
        ("lf_deps_dependents", bulk("concise"), bytes(all, wide)),
        ("lf_deps_dependents", bulk("detailed"), bytes(all, wide)),
        (
            "lf_deps_dependents",
            json!({"coordinate": "maven:com.example:widget", "limit": 1}),
            bytes(1, wide),
        ),
        (
            "lf_deps_dependents",
            json!({"coordinate": "maven:org.bulk:many"}),
            bytes(1 << 12, wide),
        ),
    ]
}

/// The tools with at most one cut, whatever the call.
const ONE_CUT: [&str; 5] = [
    "list_tree",
    "read_file",
    "list_refs",
    "list_repos",
    "explain_query",
];

/// The `truncation_reason` of case `i` of [`double_cuts`] on the frozen
/// `arm`, as the code from before every cut was named gives it.
fn frozen_reason(arm: Arm, i: usize) -> Value {
    let (kind, hint) = match (i, arm) {
        (0, _) => (
            "cap",
            "response size cap: lower k or lines_per_file, or use mode=files",
        ),
        (1, Arm::SearchRanked1) => (
            "budget",
            "see skipped[] for what was not verified; ranked order scores every match; narrow \
             with scope.path, file: or refs, or use order: \"canonical\" to stop at the first k",
        ),
        (1, _) => (
            "k_limit",
            "more files matched: raise k, or narrow the scope",
        ),
        (2, _) => ("cap", "response size cap: lower k or narrow the pattern"),
        (3, _) => ("cap", "response size cap: lower k, or narrow scope or refs"),
        (4, _) => (
            "budget",
            "see skipped[] for what was not checked; narrow scope or refs",
        ),
        (5, _) => ("k_limit", "more changes: pass results.cursor as cursor"),
        (6, _) => (
            "budget",
            "the call's verification or listing budget ran out: the budget rows are under \
             unknown; narrow scope.path or the terms, or split scope.repos",
        ),
        (7, _) => (
            "cap",
            "response size cap: re-run the cap claims in another call",
        ),
        (8 | 9, _) => (
            "cap",
            "response size cap: lower limit, narrow with version_range, or drop \
             include_transitive / include_nonprimary",
        ),
        (10, _) => ("k_limit", "raise limit (at most 200)"),
        // The union arm's text section: its sweep's budget and its row cap.
        (11, Arm::Deps1Union) => (
            "budget",
            "the text sweep's verification or listing budget ran out: see skipped[] for the \
             exact search_code call per ref",
        ),
        (11, _) => return Value::Null,
        _ => panic!("case {i} has no pinned reason"),
    };
    json!({"kind": kind, "hint": hint})
}

/// A frozen arm answers as it did when it was frozen: whatever cuts an
/// answer, `truncation_reason` is the `kind` and `hint` of before every cut
/// was named, for every tool. The live arms name both cuts of the same
/// calls.
#[test]
fn a_frozen_arm_names_the_first_cut_alone() {
    let cases = double_cuts();
    let mut live = BTreeSet::new();
    for arm in ARMS {
        let set = arm_core(arm, Budgets::default());
        for tool in set.toolset().names() {
            assert!(
                cases.iter().any(|c| c.0 == tool)
                    || ONE_CUT.contains(&tool)
                    || tool.starts_with("lf_deps_"),
                "{arm}: {tool} has no case here"
            );
        }
        for (i, (tool, args, budgets)) in cases.iter().enumerate() {
            if !set.toolset().contains(tool) {
                continue;
            }
            let v = answer(&arm_core(arm, *budgets), "alice", tool, args);
            let t = &v["ok"]["truncation_reason"];
            if arm.is_frozen() {
                assert_eq!(*t, frozen_reason(arm, i), "{arm} {tool} {i}");
            } else if t.get("also").is_some() {
                live.insert(*tool);
            }
        }
    }
    let every: BTreeSet<&str> = cases.iter().map(|c| c.0).collect();
    assert_eq!(live, every, "a live arm names both cuts of each tool");
}

// ---------------------------------------------------------------------------
// The size cut's hint and `max_depth`
// ---------------------------------------------------------------------------

/// A publisher of `npm:cut-root` with more dependents than a detailed answer
/// holds, and one dependent of a dependent, so `max_depth` 1 cuts too.
fn deep_specs() -> Vec<RepoSpec> {
    let manifest = |name: &str, dep: Option<&str>| {
        let mut p = json!({"name": name, "version": "1.0.0"});
        if let Some(d) = dep {
            p["dependencies"] = json!({d: "^1.0.0"});
        }
        p.to_string()
    };
    // Each row cites its manifest twice: a long path makes a few repos enough.
    // It is written below the temporary directory, and macOS takes no path of
    // 1,024 bytes or more, so the most of that is left to the directory.
    let dir = vec!["d".repeat(200); 2].join("/");
    let mut v: Vec<RepoSpec> = vec![
        (
            "h/root",
            "main",
            vec![("main", vec![("package.json", manifest("cut-root", None))])],
        ),
        (
            "h/far",
            "main",
            vec![(
                "main",
                vec![("package.json", manifest("cut-far", Some("cut-near00")))],
            )],
        ),
    ];
    v.extend((0..48).map(|i| {
        let name = format!("cut-near{i:02}");
        (
            leak(format!("h/near{i:02}")),
            "main",
            vec![(
                "main",
                vec![(
                    leak(format!("{dir}/package.json")),
                    manifest(&name, Some("cut-root")),
                )],
            )],
        )
    }));
    v
}

/// A size cut's hint names `max_depth` too, for the caller whose answer names
/// every cut and for no other: at each of the three places that pass that on.
/// The followup and union code serve frozen arms only, so their live side is
/// asked of them directly.
#[test]
fn a_size_cut_names_max_depth_where_the_answer_names_every_cut() {
    let dir = fixture_dir::fixture_dir();
    let m = make_corpus(&dir.join("mirrors"), "deep", deep_specs());
    let side = side(&m, &dir.join("full"));
    let db = DepsDb::open(&side.graph).unwrap();
    let tool = "lf_deps_impact";
    let args =
        json!({"repo": "h/root", "max_depth": 1, "limit": 200, "response_format": "detailed"});
    let alice = Principal::user("alice");
    let told = |path: &str, envelope: &Value, every_cut: bool| {
        let t = &envelope["truncation_reason"];
        assert_eq!(t["kind"], "cap", "{path}: {t}");
        let hint = t["hint"].as_str().unwrap();
        assert!(
            hint.starts_with("response size cap: lower limit, narrow"),
            "{path}: {hint}"
        );
        assert_eq!(hint.contains("max_depth"), every_cut, "{path}: {hint}");
    };
    let served = |arm| answer(&open(&side, arm), "alice", tool, &args)["ok"].clone();
    let live = open(&side, Arm::Deps);

    told("deps", &served(Arm::Deps), true);
    told("deps, frozen", &served(Arm::Deps1), false);

    let v = deps_followup::call(&live, &db, &alice, tool, &args).unwrap();
    told("followup", &v, true);
    told("followup, frozen", &served(Arm::Deps1Followup), false);

    let v = deps_union::call(&live, &db, &alice, tool, &args, CancelToken::new()).unwrap();
    told("union", &v, true);
    told("union, frozen", &served(Arm::Deps1Union), false);
}

/// Section B's cap holds for the text as shown, where a control character
/// takes six bytes: rows are cut from the end and the totals stay exact.
#[test]
fn section_b_is_cut_by_the_text_as_shown() {
    let dir = tempfile::tempdir().unwrap();
    let odd = "\u{7f}".repeat(100);
    let files = (0..36)
        .map(|i| {
            let p = leak(format!("conf/c{i:02}.properties"));
            (p, format!("dep=org.odd:many:1.0.{i} {odd}\n"))
        })
        .chain([("pom.xml", pom("org.c", "consumer", &[("org.odd", "many")]))])
        .collect();
    let m = make_corpus(
        &dir.path().join("mirrors"),
        "unionodd",
        vec![("h/odd", "main", vec![("main", files)])],
    );
    let c = open(&side(&m, dir.path()), Arm::Deps1Union);
    let args = json!({"coordinate": "maven:org.odd:many"});
    let got = answer(&c, "alice", "lf_deps_dependents", &args);
    let b = &got["ok"]["results"]["text_candidates"];
    assert_eq!(b["total_files"], json!(36), "{got}");
    let text = got["text"].as_str().unwrap();
    assert!(!text.contains("text truncated"), "{text}");
    let body = text.split("\ncomplete: false").next().unwrap();
    let sec_b = &body[body.find("-- text matches").unwrap()..];
    assert!(sec_b.contains("U+007F"), "{sec_b}");
    assert!(
        sec_b.len() <= deps_union::SECTION_B_CAPS.concise,
        "{}",
        sec_b.len()
    );
    assert_eq!(b["truncated"], json!(true));
    let shown = b["rows"].as_array().unwrap().len();
    assert!(shown > 0 && shown < 36, "{shown}");
    // All 36 rows would have fitted without the escapes.
    let raw = sec_b.replace("U+007F", "x").len();
    assert!(36 * raw / shown < deps_union::SECTION_B_CAPS.concise);
    assert_eq!(got["ok"]["truncation_reason"]["kind"], json!("cap"));
}
