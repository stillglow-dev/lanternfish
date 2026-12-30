//! The evaluation arms (`--arm`) and the opt-in `lf_deps_*` toolset.
//!
//! **Arms.** `tools/list` per arm is a golden file
//! (`tests/golden/tools_list_<arm>.json`, `instructions_<arm>.txt`;
//! `LANTERNFISH_BLESS=1` rewrites them). The default arm, through a real
//! core and handler, still equals the frozen `tools_list.json` and
//! `instructions.txt`. Every arm's instructions and descriptions name no
//! tool the arm lacks, every definition follows the freeze rules, and a
//! tool outside the arm is `unknown_tool` through [`tools::call`] itself
//! (so the HTTP transport refuses it too).
//!
//! **Leaks (D18).** A small npm corpus of real git mirrors, with branches
//! that add private dependencies and publications, a fully hidden
//! publisher, a hidden dependent, a hidden ambiguous candidate and an
//! impact path through a hidden repo. The graph is built over **every**
//! ref. For each restricted principal:
//!
//! 1. **Oracle equality.** Every `lf_deps_*` call (structured content and
//!    text, errors included) on A (full index, full graph,
//!    `RefSetVisibility`) equals the same call on R (an index and a graph
//!    built from the principal's visible `(repo, ref)` pairs only, every
//!    ref visible), after numbering snapshot tokens by first appearance.
//! 2. **Taint scan.** No string that belongs only to hidden refs appears
//!    in an A response unless the request contained it.
//!
//! A hidden default branch with another ref visible (`dave`) cannot have
//! an R (the graph extracts only repos with a pinned default branch), so
//! it gets the taint scan plus positive checks.
//!
//! **R's mirrors are its own (R44).** R is built from copies of the
//! mirrors that hold only R's pinned refs, so a build step that reads
//! mirror state outside the manifest (unpinned or hidden tags and
//! branches) sees different input on A and R, and the oracle catches it.
//! A second corpus ([`FORK_CORPUS`]) has a fork cluster whose upstream
//! `erin` cannot see, so the fork rank is in the oracle's reach too (a
//! separate corpus, so the frozen-arm output goldens stay as they are).

#[path = "support/corpus.rs"]
mod corpus;
use corpus::git;

#[path = "support/cached.rs"]
mod cached;

#[path = "support/golden.rs"]
mod golden;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use golden::{check_golden, tools_text};
use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_deps::{EcosystemParser, ExtractCache, Limits};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::{DEPS_TOOL_NAMES, DepsDb};
use lanternfish_server::error::ErrorCode;
use lanternfish_server::http::McpHandler;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{AGENT_TOOL_NAMES, ARMS, Arm, LEAN_TOOL_NAMES, Toolset};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// The corpus.
// ---------------------------------------------------------------------------

type Files = &'static [(&'static str, &'static str)];
/// `(branch, files)`.
type Branch = (&'static str, Files);

/// `(repo, default branch, [(branch, files)])`.
const CORPUS: &[(&str, &str, &[Branch])] = &[
    (
        "h/lib",
        "main",
        &[
            (
                "main",
                &[(
                    "package.json",
                    r#"{"name": "lib", "version": "1.5.0", "dependencies": {"left-pad": "^1"}}"#,
                )],
            ),
            (
                "secret",
                &[
                    (
                        "package.json",
                        r#"{"name": "lib", "version": "9.9.9", "dependencies": {"secret-dep": "^1"}}"#,
                    ),
                    (
                        "pkgs/secretonly/package.json",
                        r#"{"name": "secret-only", "version": "3.1.4"}"#,
                    ),
                ],
            ),
        ],
    ),
    (
        "h/mid",
        "main",
        &[(
            "main",
            &[(
                "package.json",
                r#"{"name": "mid", "version": "2.2.2", "dependencies": {"lib": "^1.2.0"}}"#,
            )],
        )],
    ),
    (
        "h/app",
        "main",
        &[
            (
                "main",
                &[(
                    "package.json",
                    r#"{"name": "app", "version": "0.1.0", "private": true,
                        "dependencies": {"mid": "^2", "lib": "^1.2.0", "dup": "*", "hidden-pub": "^5"}}"#,
                )],
            ),
            (
                "private",
                &[(
                    "package.json",
                    r#"{"name": "app", "version": "0.2.0", "private": true,
                        "dependencies": {"lib": "^9", "private-only-dep": "^7"}}"#,
                )],
            ),
        ],
    ),
    (
        "h/hid",
        "main",
        &[(
            "main",
            &[(
                "package.json",
                r#"{"name": "hidden-pub", "version": "5.5.5", "dependencies": {"lib": "^1", "mid": "^2"}}"#,
            )],
        )],
    ),
    (
        "h/dup1",
        "main",
        &[(
            "main",
            &[("package.json", r#"{"name": "dup", "version": "3.3.3"}"#)],
        )],
    ),
    (
        "h/dup2",
        "main",
        &[(
            "main",
            &[(
                "package.json",
                r#"{"name": "dup", "version": "4.4.4", "dependencies": {"lib": "^1"}}"#,
            )],
        )],
    ),
    (
        "h/top",
        "main",
        &[(
            "main",
            &[(
                "package.json",
                r#"{"name": "top", "version": "8.0.1", "dependencies": {"hidden-pub": "^5"}}"#,
            )],
        )],
    ),
    (
        "h/nodefault",
        "main",
        &[
            (
                "main",
                &[(
                    "package.json",
                    r#"{"name": "nodefault", "version": "6.6.6", "dependencies": {"nd-main-only": "^1", "lib": "^1"}}"#,
                )],
            ),
            (
                "dev",
                &[(
                    "package.json",
                    r#"{"name": "nodefault", "version": "6.7.0", "dependencies": {"mid": "^2"}}"#,
                )],
            ),
        ],
    ),
];

/// bob: a hidden branch of a publisher and of a dependent, a fully hidden
/// publisher (h/hid, which also sits on an impact path to h/top), and a
/// hidden ambiguous candidate (h/dup2).
const BOB: &[&str] = &[
    "h/*",
    "!h/lib@refs/heads/secret",
    "!h/app@refs/heads/private",
    "!h/hid",
    "!h/dup2",
    "!h/nodefault",
];
fn bob_sees(repo: &str, rf: &str) -> bool {
    !((repo == "h/lib" && rf == "refs/heads/secret")
        || (repo == "h/app" && rf == "refs/heads/private")
        || repo == "h/hid"
        || repo == "h/dup2"
        || repo == "h/nodefault")
}
const BOB_TAINT: &[&str] = &[
    "9.9.9",
    "secret-dep",
    "secret-only",
    "3.1.4",
    "private-only-dep",
    "0.2.0",
    "h/hid",
    "5.5.5",
    "h/dup2",
    "4.4.4",
    "refs/heads/secret",
    "refs/heads/private",
    "@secret",
    "@private",
    "nodefault",
    "nd-main-only",
];

/// carol: only h/app@main and h/mid@main (the publisher h/lib is hidden
/// entirely).
const CAROL: &[&str] = &["h/app@refs/heads/main", "h/mid@refs/heads/main"];
fn carol_sees(repo: &str, rf: &str) -> bool {
    rf == "refs/heads/main" && (repo == "h/app" || repo == "h/mid")
}
const CAROL_TAINT: &[&str] = &[
    "h/lib",
    "1.5.0",
    "left-pad",
    "9.9.9",
    "secret-dep",
    "secret-only",
    "h/hid",
    "5.5.5",
    "h/dup1",
    "3.3.3",
    "h/dup2",
    "4.4.4",
    "h/top",
    "8.0.1",
    "nodefault",
    "private-only-dep",
    "@private",
    "@secret",
];

/// dave: everything except h/nodefault's default branch (its dev branch
/// stays visible).
const DAVE: &[&str] = &["h/*", "!h/nodefault@refs/heads/main"];
const DAVE_TAINT: &[&str] = &["nd-main-only", "6.6.6", "nodefault@main"];

/// Write the corpus as bare mirrors under `root` and return its manifest.
fn make_corpus(root: &Path) -> Manifest {
    make_corpus_of(root, CORPUS, &[])
}

/// `(repo, repo created no later, tag, pinned)`: `repo` also holds `tag` at
/// the other repo's main commit (a shared fork point), or at its own main
/// when the two are the same; the manifest pins it only when `pinned`.
type ForkPoint = (&'static str, &'static str, &'static str, bool);

/// Write `corpus` as bare mirrors under `root`, with `forks`' shared tags,
/// and return its manifest.
fn make_corpus_of(
    root: &Path,
    corpus: &[(&str, &str, &[Branch])],
    forks: &[ForkPoint],
) -> Manifest {
    let mut repos = Vec::new();
    for (id, default, branches) in corpus {
        let name = id.replace('/', "_");
        let work = root.join("work").join(&name);
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q"]);
        for (branch, files) in *branches {
            git(&work, &["checkout", "-q", "--orphan", branch]);
            let _ = cached::fixed_git::git()
                .current_dir(&work)
                .args(["rm", "-rq", "--cached", "."])
                .output();
            for entry in std::fs::read_dir(&work).unwrap() {
                let p = entry.unwrap().path();
                if p.file_name().is_some_and(|n| n != ".git") {
                    if p.is_dir() {
                        std::fs::remove_dir_all(&p).unwrap();
                    } else {
                        std::fs::remove_file(&p).unwrap();
                    }
                }
            }
            for (path, body) in *files {
                let f = work.join(path);
                std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                std::fs::write(&f, body).unwrap();
            }
            git(&work, &["add", "-A"]);
            git(&work, &["commit", "-qm", branch]);
        }
        let mirror = root.join(format!("{name}.git"));
        git(
            root,
            &[
                "clone",
                "-q",
                "--mirror",
                work.to_str().unwrap(),
                mirror.to_str().unwrap(),
            ],
        );
        git(
            &mirror,
            &["symbolic-ref", "HEAD", &format!("refs/heads/{default}")],
        );
        let fork_tags: Vec<String> = forks
            .iter()
            .filter(|(r, _, _, _)| r == id)
            .filter_map(|(_, from, tag, pinned)| {
                let full = format!("refs/tags/{tag}");
                if from == id {
                    git(&mirror, &["update-ref", &full, "refs/heads/main"]);
                } else {
                    let from = root.join(format!("{}.git", from.replace('/', "_")));
                    git(
                        &mirror,
                        &[
                            "fetch",
                            "-q",
                            from.to_str().unwrap(),
                            &format!("refs/heads/main:{full}"),
                        ],
                    );
                }
                pinned.then_some(full)
            })
            .collect();
        let mut refs: Vec<RefEntry> = branches
            .iter()
            .map(|(b, _)| {
                let full = format!("refs/heads/{b}");
                RefEntry {
                    commit: git(&mirror, &["rev-parse", &full]),
                    root_tree: git(&mirror, &["rev-parse", &format!("{full}^{{tree}}")]),
                    name: full,
                }
            })
            .collect();
        for full in fork_tags {
            refs.push(RefEntry {
                commit: git(&mirror, &["rev-parse", &format!("{full}^{{commit}}")]),
                root_tree: git(&mirror, &["rev-parse", &format!("{full}^{{tree}}")]),
                name: full,
            });
        }
        refs.sort_by(|a, b| a.name.cmp(&b.name));
        repos.push(RepoEntry {
            repo_id: id.to_string(),
            host: "h".into(),
            clone_url: format!("https://h.invalid/{name}.git"),
            mirror_path: mirror,
            hash_algo: HashAlgo::default(),
            default_branch: format!("refs/heads/{default}"),
            refs,
        });
    }
    let m = Manifest {
        format_version: 1,
        tier: "depsfix".into(),
        repos,
    };
    m.validate().unwrap();
    m
}

fn t0() -> std::time::SystemTime {
    ManualClock::fixed().now()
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

/// `m` over copies of its mirrors under `dir` that hold only `m`'s pinned
/// refs (the objects stay): what a deployment that never had the other
/// refs would hold (R44).
fn own_mirrors(m: &Manifest, dir: &Path) -> Manifest {
    std::fs::create_dir_all(dir).unwrap();
    let mut r = m.clone();
    for repo in &mut r.repos {
        let dest = dir.join(repo.mirror_path.file_name().unwrap());
        git(
            dir,
            &[
                "clone",
                "-q",
                "--mirror",
                repo.mirror_path.to_str().unwrap(),
                dest.to_str().unwrap(),
            ],
        );
        let keep: std::collections::HashSet<&str> =
            repo.refs.iter().map(|f| f.name.as_str()).collect();
        for name in git(&dest, &["for-each-ref", "--format=%(refname)"]).lines() {
            if !keep.contains(name) {
                git(&dest, &["update-ref", "-d", name]);
            }
        }
        repo.mirror_path = dest;
    }
    r.validate().unwrap();
    r
}

fn build_index(m: &Manifest, dir: &Path) -> Arc<dyn IndexSnapshot> {
    std::fs::create_dir_all(dir).unwrap();
    SpikeEngine::legacy_d2().index(m, dir).unwrap();
    Arc::new(SpikeSnapshot::open(m, dir, 1).unwrap())
}

/// A graph over every pinned ref of `m`.
fn build_graph(m: &Manifest, path: &Path) -> PathBuf {
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut cache = ExtractCache::default();
    let mut corpus = lanternfish_deps::extract_corpus_with(
        m,
        &[],
        &parsers,
        &Limits::DEFAULT,
        Some(&mut cache),
        |_| {},
    )
    .unwrap();
    let resolved = lanternfish_deps::resolve::resolve(&mut corpus);
    lanternfish_deps::store::write(path, &corpus, &resolved, &[]).unwrap();
    path.to_path_buf()
}

struct Side {
    snap: Arc<dyn IndexSnapshot>,
    graph: PathBuf,
}

/// The index and the graph over `m`, built once for this binary.
fn cached_side(m: &Manifest) -> Side {
    Side {
        snap: cached::open(m),
        graph: cached::graph(m, |p| {
            build_graph(m, p);
        }),
    }
}

struct Fixture {
    full: Side,
    bob: Side,
    carol: Side,
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let m = cached::manifest("mirrors", make_corpus);
        Fixture {
            full: cached_side(&m),
            bob: cached_side(&cached::manifest_from("mirrors-bob", &m, |d| {
                own_mirrors(&restrict(&m, bob_sees), d)
            })),
            carol: cached_side(&cached::manifest_from("mirrors-carol", &m, |d| {
                own_mirrors(&restrict(&m, carol_sees), d)
            })),
        }
    })
}

fn core(side: &Side, vis: Arc<dyn Visibility>, arm: Arm) -> Core {
    let deps = arm.has_deps().then(|| DepsDb::open(&side.graph).unwrap());
    Core::with_config(
        Arc::new(StaticSource::new(side.snap.clone())),
        vis,
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(arm, deps).unwrap(),
            ..Default::default()
        },
    )
}

fn restricted_core(side: &Side, rules: &[(&str, &[&str])]) -> Core {
    restricted_arm(side, rules, Arm::DepsWhere)
}

fn restricted_arm(side: &Side, rules: &[(&str, &[&str])], arm: Arm) -> Core {
    let vis = RefSetVisibility::from_rules(rules.iter().copied(), t0()).unwrap();
    core(side, Arc::new(vis), arm)
}

fn open_core(side: &Side) -> Core {
    core(side, Arc::new(AllVisible::new(t0())), Arm::DepsWhere)
}

/// One call's whole observable answer: the structured content (or error
/// object) and the text.
fn answer(core: &Core, p: &Principal, tool: &str, args: &Value) -> Value {
    match tools::call(core, p, tool, args, CancelToken::new()) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

/// Snapshot tokens replaced by their first-appearance index.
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

/// The battery: every deps tool, visible, hidden and nonexistent targets,
/// filters, and argument errors.
fn battery() -> Vec<(&'static str, Value)> {
    let mut v = Vec::new();
    for c in [
        "npm:lib",
        "npm:mid",
        "npm:dup",
        "npm:hidden-pub",
        "npm:secret-dep",
        "npm:secret-only",
        "npm:private-only-dep",
        "npm:left-pad",
        "npm:nd-main-only",
        "npm:nope",
    ] {
        v.push(("lf_deps_dependents", json!({"coordinate": c})));
        v.push((
            "lf_deps_dependents",
            json!({"coordinate": c, "include_transitive": true, "include_nonprimary": true, "limit": 1}),
        ));
        v.push(("lf_deps_resolve", json!({"coordinate": c})));
        v.push(("lf_deps_resolved_versions", json!({"coordinate": c})));
        v.push((
            "lf_deps_resolved_versions",
            json!({"coordinate": c, "range": ">=2", "refs": ["refs/heads/**"], "response_format": "detailed"}),
        ));
    }
    v.push((
        "lf_deps_dependents",
        json!({"coordinate": "npm:lib", "version_range": ">=9"}),
    ));
    v.push((
        "lf_deps_dependents",
        json!({"coordinate": "npm:lib", "version_range": "^1"}),
    ));
    for r in [
        "h/lib",
        "h/mid",
        "h/app",
        "h/hid",
        "h/dup1",
        "h/dup2",
        "h/top",
        "h/nodefault",
        "h/nope",
        "H/Lib",
        "https://h/lib",
    ] {
        v.push(("lf_deps_dependencies", json!({"repo": r})));
        v.push((
            "lf_deps_dependencies",
            json!({"repo": r, "include_internal": true, "include_transitive": true, "include_nonprimary": true}),
        ));
        v.push(("lf_deps_publishes", json!({"repo": r})));
        v.push(("lf_deps_impact", json!({"repo": r})));
        v.push(("lf_deps_build_facts", json!({"repo": r})));
        v.push((
            "lf_deps_build_facts",
            json!({"repo": r, "ref": "secret", "include_lock_only": true, "response_format": "detailed"}),
        ));
        v.push(("lf_deps_build_facts", json!({"repo": r, "ref": "private"})));
        v.push((
            "lf_deps_impact",
            json!({"repo": r, "max_depth": 1, "include_test": true, "include_build_plugin": true, "include_other": true, "limit": 1}),
        ));
    }
    for (t, a) in [
        ("lf_deps_dependents", json!({"coordinate": "lib"})),
        ("lf_deps_dependents", json!({"coordinate": "zz:lib"})),
        ("lf_deps_dependents", json!({"coordinate": "npm:"})),
        (
            "lf_deps_dependents",
            json!({"coordinate": "npm:lib", "version_range": "~~~"}),
        ),
        (
            "lf_deps_dependents",
            json!({"coordinate": "npm:lib", "limit": 0}),
        ),
        (
            "lf_deps_dependents",
            json!({"coordinate": "npm:lib", "limit": 201}),
        ),
        (
            "lf_deps_dependents",
            json!({"coordinate": "npm:lib", "principal": "alice"}),
        ),
        ("lf_deps_impact", json!({"repo": "h/lib", "max_depth": 17})),
        ("lf_deps_resolve", json!({})),
        ("lf_deps_publishes", json!({"repo": ""})),
    ] {
        v.push((t, a));
    }
    v
}

fn taint_scan(who: &str, answers: &[Value], calls: &[(&str, Value)], taint: &[&str]) {
    for ((tool, args), a) in calls.iter().zip(answers) {
        let req = args.to_string();
        let body = a.to_string();
        for t in taint {
            if req.contains(t) {
                continue;
            }
            assert!(
                !body.contains(t),
                "{who}: {tool} {args} leaks {t:?}:\n{body}"
            );
        }
    }
}

fn run(core: &Core, p: &Principal, calls: &[(&str, Value)]) -> Vec<Value> {
    calls.iter().map(|(t, a)| answer(core, p, t, a)).collect()
}

/// The same battery through a lease: every call again with the snapshot
/// token the first call returned.
fn run_pinned(core: &Core, p: &Principal, calls: &[(&str, Value)]) -> Vec<Value> {
    let first = answer(core, p, calls[0].0, &calls[0].1);
    let tok = first["ok"]["snapshot"].as_str().unwrap().to_string();
    calls
        .iter()
        .map(|(t, a)| {
            let mut a = a.clone();
            if let Some(o) = a.as_object_mut() {
                o.insert("snapshot".into(), json!(tok));
            }
            answer(core, p, t, &a)
        })
        .collect()
}

fn oracle_case(who: &str, rules: &'static [&'static str], r_side: &Side, taint: &[&str]) {
    oracle_case_arm(who, rules, r_side, taint, Arm::DepsWhere);
}

fn oracle_case_arm(
    who: &str,
    rules: &'static [&'static str],
    r_side: &Side,
    taint: &[&str],
    arm: Arm,
) {
    let f = fixture();
    let a = restricted_arm(&f.full, &[(who, rules), ("alice", &["h/*"])], arm);
    let r = core(r_side, Arc::new(AllVisible::new(t0())), arm);
    let p = Principal::user(who);
    let alice = Principal::user("alice");
    let calls = battery();
    // Someone who sees everything goes first on A (warm leases).
    let _ = run(&a, &alice, &calls);
    let on_a = run(&a, &p, &calls);
    let on_r = run(&r, &p, &calls);
    let (na, nr) = (normalize(&on_a), normalize(&on_r));
    for (i, ((tool, args), (x, y))) in calls.iter().zip(na.iter().zip(&nr)).enumerate() {
        assert_eq!(
            x, y,
            "{who}: call {i} {tool} {args} differs from the oracle"
        );
    }
    taint_scan(who, &on_a, &calls, taint);
    let pinned_a = run_pinned(&a, &p, &calls);
    let pinned_r = run_pinned(&r, &p, &calls);
    assert_eq!(normalize(&pinned_a), normalize(&pinned_r), "{who}: pinned");
    taint_scan(who, &pinned_a, &calls, taint);
}

#[test]
fn bob_sees_nothing_derived_from_hidden_refs() {
    oracle_case("bob", BOB, &fixture().bob, BOB_TAINT);
}

#[test]
fn carol_sees_nothing_derived_from_hidden_refs() {
    oracle_case("carol", CAROL, &fixture().carol, CAROL_TAINT);
}

/// The union arm's text sweep (design deps-experiment §3) under the same
/// battery: bob (hidden branches, a hidden publisher and dependent) and
/// carol (the publisher hidden entirely).
#[test]
fn union_arm_derives_nothing_from_hidden_refs() {
    let f = fixture();
    oracle_case_arm("bob", BOB, &f.bob, BOB_TAINT, Arm::Deps1Union);
    oracle_case_arm("carol", CAROL, &f.carol, CAROL_TAINT, Arm::Deps1Union);
    let a = restricted_arm(&f.full, &[("dave", DAVE)], Arm::Deps1Union);
    let calls = battery();
    let on_a = run(&a, &Principal::user("dave"), &calls);
    taint_scan("dave", &on_a, &calls, DAVE_TAINT);
}

#[test]
fn a_hidden_default_branch_stays_hidden_behind_a_visible_one() {
    let f = fixture();
    let a = restricted_core(&f.full, &[("dave", DAVE)]);
    let p = Principal::user("dave");
    let calls = battery();
    let on_a = run(&a, &p, &calls);
    taint_scan("dave", &on_a, &calls, DAVE_TAINT);
    // The visible dev branch still counts.
    let mid = answer(
        &a,
        &p,
        "lf_deps_dependents",
        &json!({"coordinate": "npm:mid"}),
    );
    assert!(
        mid.to_string().contains("h/nodefault@dev:package.json"),
        "{mid}"
    );
}

// ---------------------------------------------------------------------------
// The fork-rank oracle (R44).
// ---------------------------------------------------------------------------

/// `h/fork`, `h/side` and `h/up` publish `npm:dup`; `h/user` depends on
/// it. `h/side` and `h/up` pin a tag at `h/fork`'s main commit, so the
/// three cluster. `h/fork` also pins `v9.0.0` (hidden from erin) and holds
/// an unpinned tag. alice ranks `h/fork` (v9.0.0) > `h/up` (v0.1.0) >
/// `h/side`; erin, who sees neither `h/up` nor `v9.0.0`, ranks `h/side`
/// (the only visible tag) > `h/fork`, exactly as a deployment without
/// those refs (and without the unpinned tag) does.
const FORK_CORPUS: &[(&str, &str, &[Branch])] = &[
    (
        "h/fork",
        "main",
        &[(
            "main",
            &[("package.json", r#"{"name": "dup", "version": "2.0.0"}"#)],
        )],
    ),
    (
        "h/side",
        "main",
        &[(
            "main",
            &[("package.json", r#"{"name": "dup", "version": "3.0.0"}"#)],
        )],
    ),
    (
        "h/up",
        "main",
        &[(
            "main",
            &[("package.json", r#"{"name": "dup", "version": "1.0.0"}"#)],
        )],
    ),
    (
        "h/user",
        "main",
        &[(
            "main",
            &[(
                "package.json",
                r#"{"name": "user", "version": "0.0.1", "dependencies": {"dup": "^2"}}"#,
            )],
        )],
    ),
];
const FORK_POINTS: &[ForkPoint] = &[
    ("h/fork", "h/fork", "unpinned-tag", false),
    ("h/fork", "h/fork", "v9.0.0", true),
    ("h/side", "h/fork", "fp-side", true),
    ("h/up", "h/fork", "v0.1.0", true),
];

/// erin: everything but the upstream and `h/fork`'s `v9.0.0`.
const ERIN: &[&str] = &["h/*", "!h/up", "!h/fork@refs/tags/v9.0.0"];
fn erin_sees(repo: &str, rf: &str) -> bool {
    repo != "h/up" && !(repo == "h/fork" && rf == "refs/tags/v9.0.0")
}
const ERIN_TAINT: &[&str] = &["h/up", "v0.1.0", "1.0.0", "v9.0.0", "unpinned-tag"];

struct ForkFixture {
    full: Side,
    erin: Side,
}

fn fork_fixture() -> &'static ForkFixture {
    static F: OnceLock<ForkFixture> = OnceLock::new();
    F.get_or_init(|| {
        let m = cached::manifest("mirrors-fork", |d| {
            make_corpus_of(d, FORK_CORPUS, FORK_POINTS)
        });
        ForkFixture {
            full: cached_side(&m),
            erin: cached_side(&cached::manifest_from("mirrors-erin", &m, |d| {
                own_mirrors(&restrict(&m, erin_sees), d)
            })),
        }
    })
}

fn fork_battery() -> Vec<(&'static str, Value)> {
    let mut v = vec![
        ("lf_deps_resolve", json!({"coordinate": "npm:dup"})),
        ("lf_deps_dependents", json!({"coordinate": "npm:dup"})),
        (
            "lf_deps_dependents",
            json!({"coordinate": "npm:dup", "response_format": "detailed"}),
        ),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": "npm:dup"}),
        ),
    ];
    for r in ["h/user", "h/fork", "h/side", "h/up"] {
        v.push(("lf_deps_dependencies", json!({"repo": r})));
        v.push((
            "lf_deps_dependencies",
            json!({"repo": r, "response_format": "detailed"}),
        ));
        v.push(("lf_deps_publishes", json!({"repo": r})));
        v.push(("lf_deps_impact", json!({"repo": r})));
    }
    v
}

/// A cluster whose upstream, and one of whose tags, the caller cannot see
/// answers exactly as a deployment without those refs (and without the
/// unpinned tag): the rank over what the caller sees, nothing of the rest
/// in any answer.
#[test]
fn a_hidden_upstream_moves_nothing_in_the_fork_rank() {
    let f = fork_fixture();
    let a = restricted_core(&f.full, &[("erin", ERIN), ("alice", &["h/*"])]);
    let r = core(&f.erin, Arc::new(AllVisible::new(t0())), Arm::DepsWhere);
    let (alice, erin) = (Principal::user("alice"), Principal::user("erin"));
    let calls = fork_battery();
    // Positive control: alice sees the whole cluster, ranked by v9.0.0.
    let s = answer(&a, &alice, "lf_deps_resolve", &calls[0].1)["ok"].to_string();
    assert!(
        s.contains(r#""fork_clusters":[["h/fork","h/up","h/side"]]"#),
        "{s}"
    );
    let on_a = run(&a, &erin, &calls);
    let on_r = run(&r, &erin, &calls);
    for (i, ((tool, args), (x, y))) in calls
        .iter()
        .zip(normalize(&on_a).iter().zip(&normalize(&on_r)))
        .enumerate()
    {
        assert_eq!(x, y, "erin: call {i} {tool} {args} differs from the oracle");
    }
    taint_scan("erin", &on_a, &calls, ERIN_TAINT);
    let s = on_a[0]["ok"].to_string();
    assert!(
        s.contains(r#""fork_clusters":[["h/side","h/fork"]]"#),
        "{s}"
    );
}

#[test]
fn the_graph_answers_and_cites_for_an_unrestricted_principal() {
    let f = fixture();
    let a = open_core(&f.full);
    let p = Principal::user("alice");
    let deps = answer(
        &a,
        &p,
        "lf_deps_dependents",
        &json!({"coordinate": "npm:lib"}),
    );
    let s = deps["ok"].to_string();
    for want in [
        "h/mid@main:package.json",
        "h/app@main:package.json",
        "h/app@private:package.json",
        "h/hid@main:package.json",
    ] {
        assert!(s.contains(want), "missing {want}: {s}");
    }
    assert_eq!(deps["ok"]["complete"], json!(true));
    let imp = answer(&a, &p, "lf_deps_impact", &json!({"repo": "h/hid"}));
    assert!(imp["ok"].to_string().contains("h/top"), "{imp}");
    let cut = answer(
        &a,
        &p,
        "lf_deps_dependents",
        &json!({"coordinate": "npm:lib", "limit": 1}),
    );
    assert_eq!(cut["ok"]["complete"], json!(false), "{cut}");
    assert_eq!(cut["ok"]["truncation_reason"]["kind"], json!("k_limit"));
}

#[test]
fn hidden_and_nonexistent_repos_answer_alike() {
    let f = fixture();
    let a = restricted_core(&f.full, &[("bob", BOB)]);
    let p = Principal::user("bob");
    for tool in [
        "lf_deps_dependencies",
        "lf_deps_publishes",
        "lf_deps_impact",
    ] {
        let hidden = answer(&a, &p, tool, &json!({"repo": "h/hid"}));
        let none = answer(&a, &p, tool, &json!({"repo": "h/zzz"}));
        assert_eq!(
            hidden.to_string().replace("h/hid", "X"),
            none.to_string().replace("h/zzz", "X"),
            "{tool}"
        );
        assert_eq!(hidden["err"]["error"]["code"], json!("unknown_repo"));
    }
}

// ---------------------------------------------------------------------------
// Arms.
// ---------------------------------------------------------------------------

fn arm_core(arm: Arm) -> Core {
    core(&fixture().full, Arc::new(AllVisible::new(t0())), arm)
}

#[test]
fn tools_list_per_arm() {
    for arm in ARMS {
        let c = Arc::new(arm_core(arm));
        let h = McpHandler::new(c.clone());
        let listed = serde_json::to_value(h.served_tools()).unwrap();
        let names: Vec<&str> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        // `list_repos` (web UI v2) is the default arm's only: every
        // evaluation arm keeps the list it had.
        let frozen8 = || tools::TOOL_NAMES.into_iter().filter(|n| *n != "list_repos");
        let search = frozen8().filter(|n| *n != "where_else");
        let want: Vec<&str> = match arm {
            Arm::Default => tools::TOOL_NAMES.to_vec(),
            Arm::Search | Arm::SearchRanked1 | Arm::Search1 => search.collect(),
            Arm::Deps1 | Arm::Deps1Union | Arm::Deps1Followup => {
                search.chain(DEPS_TOOL_NAMES).collect()
            }
            Arm::Deps1Verify => search
                .chain(DEPS_TOOL_NAMES)
                .chain([lanternfish_server::claims::NAME])
                .collect(),
            Arm::DepsWhere1 => frozen8().chain(DEPS_TOOL_NAMES).collect(),
            Arm::Deps => search
                .chain(DEPS_TOOL_NAMES)
                .chain(AGENT_TOOL_NAMES)
                .collect(),
            Arm::DepsWhere | Arm::Full | Arm::Full1 => frozen8()
                .chain(DEPS_TOOL_NAMES)
                .chain(AGENT_TOOL_NAMES)
                .collect(),
            // Its own short list, in its own order (`lean_arm.rs`).
            Arm::Lean => LEAN_TOOL_NAMES.to_vec(),
        };
        assert_eq!(names, want, "{arm}");
        let agent = AGENT_TOOL_NAMES.len();
        assert_eq!(
            names.len(),
            [
                9,
                7,
                14 + agent,
                15 + agent,
                15 + agent,
                14,
                15,
                14,
                14,
                15,
                7,
                7,
                15 + agent,
                5
            ][ARMS.iter().position(|a| *a == arm).unwrap()]
        );
        if arm == Arm::Default {
            // The default arm through a real core is the frozen set.
            check_golden("tools_list.json", &tools_text(&listed));
            check_golden("instructions.txt", &h.instructions());
            assert_eq!(h.instructions(), tools::INSTRUCTIONS);
        } else {
            check_golden(&format!("tools_list_{arm}.json"), &tools_text(&listed));
            check_golden(&format!("instructions_{arm}.txt"), &h.instructions());
        }
        // Nothing names a tool the arm lacks.
        let absent: Vec<&str> = tools::TOOL_NAMES
            .into_iter()
            .chain(DEPS_TOOL_NAMES)
            .chain(AGENT_TOOL_NAMES)
            .filter(|n| !names.contains(n))
            .collect();
        let all_text = format!("{}\n{}", h.instructions(), listed);
        for n in &absent {
            assert!(!all_text.contains(n), "{arm}: mentions absent {n}");
        }
        if !arm.has_deps() {
            assert!(!all_text.contains("lf_deps"), "{arm}");
        }
        for d in c.toolset().definitions() {
            freeze_rules(&d);
        }
    }
}

/// What the instructions of the live dependency arms no longer say, since
/// the tools' own text does (they must fit in 4,096 characters:
/// `client_text_limits.rs`). A golden that is blessed anew would let one of
/// these go unseen; this does not.
#[test]
fn what_the_instructions_leave_to_the_tool_descriptions_is_there() {
    // (tool, the argument whose text it is or else the tool's, the words)
    let facts = [
        ("lf_deps_impact", None, "a repo id, not a coordinate"),
        (
            "lf_deps_resolved_versions",
            None,
            "With range, rows are split into inside, outside and maybe",
        ),
        ("lf_deps_dependencies", None, "how each edge resolved"),
        (
            "lf_deps_build_facts",
            None,
            "the cited chain that supplies it",
        ),
        ("lf_deps_dependents", Some("coordinate"), "npm:@acme/ui"),
        (
            "lf_deps_dependents",
            Some("coordinate"),
            "go:example.com/acme/lib",
        ),
        // The kinds of a claim.
        (
            "verify_claims",
            None,
            "typed claims about repos (contains, depends_on, resolved_version_in_range, \
             exposes, publishes, vendors)",
        ),
        // The terms of a set query, and what combines them.
        ("search_sets", None, "name up to 8 terms and combine them"),
        ("search_sets", None, "(content, like search_code)"),
        ("search_sets", None, "(a path exists)"),
        ("search_sets", None, "\"eco:name[@range]\""),
        (
            "search_sets",
            Some("expr"),
            "terms combined with AND, OR, NOT and parentheses",
        ),
    ];
    for arm in ARMS.into_iter().filter(|a| a.has_deps() && !a.is_frozen()) {
        let defs = arm_core(arm).toolset().definitions();
        for (tool, argument, words) in facts {
            let d = defs.iter().find(|d| d["name"] == tool);
            let d = d.unwrap_or_else(|| panic!("{arm}: no {tool}"));
            let text = match argument {
                Some(a) => &d["inputSchema"]["properties"][a]["description"],
                None => &d["description"],
            };
            let text = text.as_str().unwrap();
            assert!(
                text.contains(words),
                "{arm}: {tool} lacks {words:?}: {text}"
            );
        }
    }
}

fn freeze_rules(d: &Value) {
    let name = d["name"].as_str().unwrap();
    let desc = d["description"].as_str().unwrap();
    let examples = desc.matches("\n{").count() + usize::from(desc.contains("Example: {"));
    assert!((1..=5).contains(&examples), "{name}: {examples} examples");
    assert_eq!(
        d["annotations"],
        json!({"title": d["title"], "readOnlyHint": true, "destructiveHint": false,
               "idempotentHint": true, "openWorldHint": false}),
        "{name}"
    );
    closed(name, &d["inputSchema"]);
}

fn closed(name: &str, s: &Value) {
    if s["type"] == "object" && s.get("properties").is_some() {
        assert_eq!(s["additionalProperties"], json!(false), "{name}: {s}");
    }
    if let Some(p) = s.get("properties").and_then(Value::as_object) {
        for v in p.values() {
            closed(name, v);
        }
    }
}

#[test]
fn tools_outside_the_arm_are_unknown_on_every_path() {
    let p = Principal::user("alice");
    for arm in ARMS {
        let c = arm_core(arm);
        let set = c.toolset().names();
        for tool in tools::TOOL_NAMES
            .into_iter()
            .chain(DEPS_TOOL_NAMES)
            .chain(AGENT_TOOL_NAMES)
        {
            let a = answer(&c, &p, tool, &json!({}));
            let unknown = a["err"]["error"]["code"] == json!("unknown_tool");
            assert_eq!(unknown, !set.contains(&tool), "{arm} {tool}: {a}");
            if unknown {
                let hint = a["err"]["error"]["hint"].as_str().unwrap();
                assert_eq!(hint, format!("tools: {}", set.join(", ")));
            }
        }
    }
}

/// The frozen arms equal the pre-agent-tools goldens byte for byte, and
/// `full` lists what `deps_where` lists (design agent-tools §4.2).
#[test]
fn frozen_arms_equal_the_pre_agent_tools_goldens() {
    let golden = |name: &str| {
        std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/golden")
                .join(name),
        )
        .unwrap()
    };
    for (arm, was) in [(Arm::Deps1, "deps"), (Arm::DepsWhere1, "deps_where")] {
        let h = McpHandler::new(Arc::new(arm_core(arm)));
        let listed = serde_json::to_value(h.served_tools()).unwrap();
        assert_eq!(
            tools_text(&listed),
            golden(&format!("tools_list_{arm}.json")),
            "{arm}"
        );
        assert_eq!(h.instructions(), golden(&format!("instructions_{arm}.txt")));
        if AGENT_TOOL_NAMES.is_empty() {
            assert_eq!(
                golden(&format!("tools_list_{arm}.json")),
                golden(&format!("tools_list_{was}.json"))
            );
        }
    }
    // The union arm serves deps1's surface byte for byte (design
    // deps-experiment §1): only tool outputs differ.
    let d1 = McpHandler::new(Arc::new(arm_core(Arm::Deps1)));
    let du = McpHandler::new(Arc::new(arm_core(Arm::Deps1Union)));
    assert_eq!(
        tools_text(&serde_json::to_value(du.served_tools()).unwrap()),
        tools_text(&serde_json::to_value(d1.served_tools()).unwrap())
    );
    assert_eq!(du.instructions(), d1.instructions());
    // So does the followup arm.
    let df = McpHandler::new(Arc::new(arm_core(Arm::Deps1Followup)));
    assert_eq!(
        tools_text(&serde_json::to_value(df.served_tools()).unwrap()),
        tools_text(&serde_json::to_value(d1.served_tools()).unwrap())
    );
    assert_eq!(df.instructions(), d1.instructions());
    // deps1_verify differs from deps1 only by the verify_claims definition
    // (appended) and the two instruction additions (design §4.3), both as
    // they were at e5d717bb: since R62 they come from the arm's frozen
    // copy, never from the live claims::definition() / INSTRUCTIONS.
    let dv = McpHandler::new(Arc::new(arm_core(Arm::Deps1Verify)));
    let mut got = serde_json::to_value(dv.served_tools()).unwrap();
    let last = got.as_array_mut().unwrap().pop().unwrap();
    assert_eq!(last["name"], lanternfish_server::claims::NAME);
    assert_eq!(
        tools_text(&got),
        tools_text(&serde_json::to_value(d1.served_tools()).unwrap())
    );
    assert!(dv.instructions().starts_with(&d1.instructions()));
    assert!(
        dv.instructions()
            .ends_with(lanternfish_server::toolset::VERIFY_MANDATORY)
    );
    assert!(dv.instructions().ends_with(
        "\n- Before you give your final answer, you must call verify_claims on every \
             repository you intend to list, and drop or re-check any claim it does not confirm."
    ));
    let full = McpHandler::new(Arc::new(arm_core(Arm::Full)));
    let dw = McpHandler::new(Arc::new(arm_core(Arm::DepsWhere)));
    assert_eq!(
        tools_text(&serde_json::to_value(full.served_tools()).unwrap()),
        tools_text(&serde_json::to_value(dw.served_tools()).unwrap())
    );
    assert_eq!(full.instructions(), dw.instructions());
}

/// R62: every frozen evaluation arm serves its frozen copy (`src/frozen/`)
/// byte for byte, through a real core and the MCP handler, and the copy is
/// byte for byte the arm's golden file. Plain comparisons, never
/// `check_golden`: `LANTERNFISH_BLESS=1` can rewrite neither side, so a
/// change to a live definition or to the live instructions (which these
/// arms no longer read) can never move a frozen arm, blessed or not.
#[test]
fn frozen_arms_serve_their_copies_byte_for_byte() {
    let golden = |name: &str| {
        std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/golden")
                .join(name),
        )
        .unwrap()
    };
    let frozen = |name: &str| {
        std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/frozen")
                .join(name),
        )
        .unwrap()
    };
    let mut n = 0;
    for arm in ARMS {
        let Some(f) = arm.frozen_copy() else {
            continue;
        };
        n += 1;
        // The embedded copy is the file on disk.
        assert_eq!(f.tools, frozen(&format!("{}.tools.json", f.stem)), "{arm}");
        assert_eq!(
            f.instructions,
            frozen(&format!("{}.instructions.txt", f.stem)),
            "{arm}"
        );
        // Served, through a core and the MCP handler: exactly the copy's
        // text. This cannot observe key order: `to_value` builds sorted
        // maps while serde_json's `preserve_order` is off (this build). If
        // it is ever turned on, each tool's top-level keys come out in
        // rmcp's `Tool` struct order and this comparison fails: a tripwire.
        let h = McpHandler::new(Arc::new(arm_core(arm)));
        let listed = serde_json::to_value(h.served_tools()).unwrap();
        let mut wire = serde_json::to_string_pretty(&json!({ "tools": listed })).unwrap();
        wire.push('\n');
        assert_eq!(
            wire, f.tools,
            "{arm}: tools/list is not the copy, byte for byte"
        );
        assert_eq!(
            h.instructions(),
            f.instructions,
            "{arm}: instructions are not the copy"
        );
        // The copy, canonicalised, is the arm's golden file; so is what is
        // served.
        let copy: Value = serde_json::from_str(f.tools).unwrap();
        let want = golden(&format!("tools_list_{arm}.json"));
        assert_eq!(tools_text(&copy["tools"]), want, "{arm}");
        assert_eq!(tools_text(&listed), want, "{arm}");
        assert_eq!(
            f.instructions,
            golden(&format!("instructions_{arm}.txt")),
            "{arm}"
        );
    }
    // deps1, deps_where1, deps1_union, deps1_followup, deps1_verify,
    // search_ranked1, search1 and full1.
    assert_eq!(n, 8, "the eight frozen evaluation arms");
}

/// R62: the SHA-256 of every frozen copy, so a copy cannot change, even
/// with its golden in the same commit, without this table changing too.
const FROZEN_SHA256: [(&str, &str); 12] = [
    (
        "deps1.tools.json",
        "73cf276031a07746a45a119a3d7b41b839ecb52cda0f4cfd8f2540f1d9f219d1",
    ),
    (
        "deps1.instructions.txt",
        "cab98e4861620271f334047d2d9b262b717774cecd8885b9de25ca051aeabc71",
    ),
    (
        "deps_where1.tools.json",
        "25fe40b84cbd3ec52f948cc8bdb2b5dfeeac6322e949eda884b617817648d683",
    ),
    (
        "deps_where1.instructions.txt",
        "7ad84cf793fc08d73f40b7235e1208f54f7612bfc59a4db85da58a71a18f5f5e",
    ),
    (
        "deps1_verify.tools.json",
        "395c358eea24fd1cf1b3930455771fbdef20e2ab496db8809d14821bd32acc37",
    ),
    (
        "deps1_verify.instructions.txt",
        "5353d2d14186f759600dcffe2920629cf51a760573840b82e4a2b120e4812cf7",
    ),
    (
        "search_ranked1.tools.json",
        "45af3c67066d3c32d97dacd60e42aca03b73fbbb11768f178d1734d87ba8d95c",
    ),
    (
        "search_ranked1.instructions.txt",
        "e03d5d29cc07d4e7af585cbe80651e45a3a42f9fbe0b2a2b1414cce27a8795a9",
    ),
    (
        "search1.tools.json",
        "544887b291ef2c3ea5992aeb1191f7bcd22bee99559be384e8bc40ff9f1151c0",
    ),
    (
        "search1.instructions.txt",
        "e03d5d29cc07d4e7af585cbe80651e45a3a42f9fbe0b2a2b1414cce27a8795a9",
    ),
    (
        "full1.tools.json",
        "e407cb472864a2cb555f312e975b1845891ff567f7248196672f42ca96b02509",
    ),
    (
        "full1.instructions.txt",
        "d84c41d070c0575dc9db63ef3f8c413a8552235610b8adc771b206f752add787",
    ),
];

#[test]
fn frozen_copies_match_their_pinned_hashes() {
    use sha2::{Digest, Sha256};
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let mut stems = std::collections::BTreeSet::new();
    for arm in ARMS {
        let Some(f) = arm.frozen_copy() else {
            continue;
        };
        stems.insert(f.stem);
        for (file, text) in [
            (format!("{}.tools.json", f.stem), f.tools),
            (format!("{}.instructions.txt", f.stem), f.instructions),
        ] {
            let want = FROZEN_SHA256
                .iter()
                .find(|(n, _)| *n == file)
                .unwrap_or_else(|| panic!("{file}: no pinned hash"))
                .1;
            assert_eq!(hex(&Sha256::digest(text.as_bytes())), want, "{arm}: {file}");
        }
    }
    // Every pinned file is a served copy, and every copy is pinned.
    assert_eq!(FROZEN_SHA256.len(), 2 * stems.len());
}

/// The `tools/list` JSON per arm stays within its byte budget (design
/// agent-tools §4.1: at most 40 KiB for `full`).
#[test]
fn tools_list_bytes_per_arm() {
    for arm in ARMS {
        let h = McpHandler::new(Arc::new(arm_core(arm)));
        let n = serde_json::to_vec(&h.served_tools()).unwrap().len();
        eprintln!("tools/list bytes {arm}: {n}");
        assert!(n <= 40 << 10, "{arm}: {n} bytes");
    }
}

#[test]
fn a_deps_arm_needs_a_graph() {
    assert!(Toolset::new(Arm::Deps, None).is_err());
    let db = DepsDb::open(&fixture().full.graph).unwrap();
    assert!(Toolset::new(Arm::Search, Some(db)).is_err());
}

// ---------------------------------------------------------------------------
// Output goldens (design deps-experiment §7 slice 1).
// ---------------------------------------------------------------------------

/// Fixed `lf_deps_dependents`, `lf_deps_impact` and
/// `lf_deps_resolved_versions` calls whose whole answers (structured and
/// text) are pinned per arm, so a refactor of the deps call path cannot
/// move a frozen arm's output silently.
fn golden_calls() -> Vec<(&'static str, Value)> {
    vec![
        ("lf_deps_dependents", json!({"coordinate": "npm:lib"})),
        (
            "lf_deps_dependents",
            json!({"coordinate": "npm:lib", "limit": 1, "include_transitive": true}),
        ),
        (
            "lf_deps_dependents",
            json!({"coordinate": "npm:mid", "response_format": "detailed"}),
        ),
        ("lf_deps_dependents", json!({"coordinate": "npm:nope"})),
        ("lf_deps_impact", json!({"repo": "h/lib"})),
        ("lf_deps_impact", json!({"repo": "h/hid", "max_depth": 1})),
        (
            "lf_deps_impact",
            json!({"repo": "h/lib", "limit": 1, "response_format": "detailed"}),
        ),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": "npm:lib"}),
        ),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": "npm:lib", "range": ">=2", "refs": ["refs/heads/**"]}),
        ),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": "npm:mid", "group_by": "repo", "response_format": "detailed"}),
        ),
    ]
}

#[test]
fn deps_outputs_of_frozen_arms_are_golden() {
    let p = Principal::user("alice");
    let calls = golden_calls();
    for arm in [Arm::Deps1, Arm::Full] {
        let c = arm_core(arm);
        let got = normalize(&run(&c, &p, &calls));
        let mut text = String::new();
        for ((tool, args), a) in calls.iter().zip(&got) {
            let v: Value = serde_json::from_str(a).unwrap();
            text.push_str(&format!("### {tool} {args}\n"));
            text.push_str(&serde_json::to_string_pretty(&golden::canonical(&v)).unwrap());
            text.push('\n');
        }
        check_golden(&format!("deps_outputs_{arm}.txt"), &text);
    }
}

/// A graph over each repo's default branch only (`lanternfish-deps build`
/// without `--all-refs`).
fn build_default_graph(m: &Manifest, path: &Path) -> PathBuf {
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut corpus =
        lanternfish_deps::extract_corpus_with(m, &[], &parsers, &Limits::DEFAULT, None, |_| {})
            .unwrap();
    let resolved = lanternfish_deps::resolve::resolve(&mut corpus);
    lanternfish_deps::store::write(path, &corpus, &resolved, &[]).unwrap();
    path.to_path_buf()
}

/// The five tools that answer from the graph's snapshots (A7).
fn graph_calls() -> Vec<(&'static str, Value)> {
    vec![
        ("lf_deps_dependents", json!({"coordinate": "npm:lib"})),
        ("lf_deps_dependencies", json!({"repo": "h/app"})),
        ("lf_deps_publishes", json!({"repo": "h/lib"})),
        ("lf_deps_resolve", json!({"coordinate": "npm:lib"})),
        ("lf_deps_impact", json!({"repo": "h/lib"})),
    ]
}

fn no_dep_graph_entries(a: &Value) -> Vec<Value> {
    a["ok"]["skipped"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e["reason"] == "no_dep_graph")
        .collect()
}

/// A7 (R123, D104): on a default-only graph, a visible non-default branch
/// is not in the graph, so the five graph tools' answers are a
/// `no_dep_graph` shortfall with its count (here `h/app@private`, which
/// holds a dependent of `npm:lib`; the caller's other non-default branches
/// are hidden). On the all-refs graph every visible ref is in it: no entry.
/// Live arms and `full1` (whose outputs follow the current code), never a
/// frozen deps arm.
#[test]
fn deps_answers_count_visible_refs_not_in_the_graph() {
    const RULES: &[&str] = &[
        "h/*",
        "!h/lib@refs/heads/secret",
        "!h/nodefault@refs/heads/dev",
    ];
    let dir = tempfile::tempdir().unwrap();
    let m = make_corpus(&dir.path().join("mirrors"));
    let side = Side {
        snap: build_index(&m, &dir.path().join("idx")),
        graph: build_default_graph(&m, &dir.path().join("default.db")),
    };
    let p = Principal::user("frank");
    for arm in [Arm::Full, Arm::DepsWhere, Arm::Full1] {
        let c = restricted_arm(&side, &[("frank", RULES)], arm);
        for (tool, args) in graph_calls() {
            let a = answer(&c, &p, tool, &args);
            // Every tool counts the whole view: dependencies and publishes
            // draw on other repos' snapshots too (how an edge resolved,
            // dependent_repos), so h/app@private counts for h/lib as well.
            assert_one_no_dep_graph(&a, 1, &format!("{arm} {tool}"));
        }
    }
    // The frozen deps arm stays as it was.
    let c = restricted_arm(&side, &[("frank", RULES)], Arm::Deps1);
    for (tool, args) in graph_calls() {
        assert!(no_dep_graph_entries(&answer(&c, &p, tool, &args)).is_empty());
    }
    // The all-refs fixture covers every ref: no entry, complete.
    let alice = Principal::user("alice");
    for arm in [Arm::Full, Arm::Full1] {
        let c = arm_core(arm);
        for (tool, args) in graph_calls() {
            let a = answer(&c, &alice, tool, &args);
            assert!(no_dep_graph_entries(&a).is_empty(), "{arm} {tool}: {a}");
            assert_eq!(a["ok"]["complete"], json!(true), "{arm} {tool}: {a}");
        }
    }
}

/// `a` is a shortfall with one aggregate `no_dep_graph` entry of `count`.
fn assert_one_no_dep_graph(a: &Value, count: u64, what: &str) {
    let got = no_dep_graph_entries(a);
    assert_eq!(got.len(), 1, "{what}: {a}");
    let e = &got[0];
    assert_eq!(e["count"], json!(count), "{what}: {e}");
    assert_eq!(e["suggested"]["param"], json!("search_code"), "{what}: {e}");
    let hint = if count == 1 {
        "1 visible ref is not in the dependency graph or has changed since it was built; \
         search it with search_code"
            .to_string()
    } else {
        format!(
            "{count} visible refs are not in the dependency graph or have changed since it \
             was built; search them with search_code"
        )
    };
    assert_eq!(e["suggested"]["hint"], json!(hint), "{what}: {e}");
    assert_eq!(
        e.get("scope").cloned().unwrap_or(Value::Null),
        Value::Null,
        "{what}: {e}"
    );
    assert_eq!(a["ok"]["complete"], json!(false), "{what}: {a}");
    assert!(
        a["text"].as_str().unwrap().contains("no_dep_graph"),
        "{what}: {}",
        a["text"]
    );
}

/// A7 review 2 (MEDIUM 1): `lf_deps_publishes` reports how many other
/// repos depend on each coordinate, from every visible repo's snapshots.
/// Here `h/c` depends on `npm:lib` only on its visible non-default branch,
/// which a default-only graph lacks, so `dependent_repos` is short: the
/// answer about `h/lib` (whose own refs are all in the graph) must say so.
#[test]
fn publishes_discloses_a_dependent_on_another_repos_ref_outside_the_graph() {
    const SMALL: &[(&str, &str, &[Branch])] = &[
        (
            "h/lib",
            "main",
            &[(
                "main",
                &[("package.json", r#"{"name": "lib", "version": "1.5.0"}"#)],
            )],
        ),
        (
            "h/c",
            "main",
            &[
                (
                    "main",
                    &[(
                        "package.json",
                        r#"{"name": "c", "version": "0.1.0", "private": true}"#,
                    )],
                ),
                (
                    "feature",
                    &[(
                        "package.json",
                        r#"{"name": "c", "version": "0.2.0", "private": true,
                            "dependencies": {"lib": "^1"}}"#,
                    )],
                ),
            ],
        ),
    ];
    let dir = tempfile::tempdir().unwrap();
    let m = make_corpus_of(&dir.path().join("mirrors"), SMALL, &[]);
    let side = Side {
        snap: build_index(&m, &dir.path().join("idx")),
        graph: build_default_graph(&m, &dir.path().join("default.db")),
    };
    let p = Principal::user("frank");
    for arm in [Arm::Full, Arm::DepsWhere, Arm::Full1] {
        let c = restricted_arm(&side, &[("frank", &["h/*"])], arm);
        let a = answer(&c, &p, "lf_deps_publishes", &json!({"repo": "h/lib"}));
        assert_one_no_dep_graph(&a, 1, &format!("{arm} publishes"));
    }
}

/// A7 review 2 (LOW 2): a visible ref whose graph snapshot was taken at
/// another commit than the one the index serves has changed since the
/// build, so it counts like a ref with no snapshot. A hidden ref's stale
/// snapshot changes nothing: the comparison reads visible refs only.
#[test]
fn a_visible_ref_changed_since_the_build_is_a_no_dep_graph_shortfall() {
    const RULES: &[&str] = &["h/*", "!h/lib@refs/heads/secret"];
    let dir = tempfile::tempdir().unwrap();
    let m = make_corpus(&dir.path().join("mirrors"));
    let snap = build_index(&m, &dir.path().join("idx"));
    let fresh = build_graph(&m, &dir.path().join("fresh.db"));
    let stale_at = |name: &str, repo: &str, rf: &str| -> PathBuf {
        let path = dir.path().join(name);
        std::fs::copy(&fresh, &path).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        let n = conn
            .execute(
                "UPDATE snapshot SET commit_id = ?3 WHERE repo_id = ?1 AND ref_name = ?2",
                rusqlite::params![repo, rf, "0".repeat(40)],
            )
            .unwrap();
        assert_eq!(n, 1, "{repo}@{rf}");
        path
    };
    let side = |graph: PathBuf| Side {
        snap: snap.clone(),
        graph,
    };
    let fresh_side = side(fresh.clone());
    let visible_stale = side(stale_at("mid.db", "h/mid", "refs/heads/main"));
    let hidden_stale = side(stale_at("secret.db", "h/lib", "refs/heads/secret"));
    let p = Principal::user("frank");
    for arm in [Arm::Full, Arm::DepsWhere] {
        let c = restricted_arm(&visible_stale, &[("frank", RULES)], arm);
        for (tool, args) in graph_calls() {
            let a = answer(&c, &p, tool, &args);
            assert_one_no_dep_graph(&a, 1, &format!("{arm} {tool}"));
        }
        // Hidden equals absent: a hidden ref's stale snapshot gives the
        // whole battery byte-identically to the fresh graph.
        let a = restricted_arm(&hidden_stale, &[("frank", RULES)], arm);
        let b = restricted_arm(&fresh_side, &[("frank", RULES)], arm);
        let calls = battery();
        let (na, nb) = (
            normalize(&run(&a, &p, &calls)),
            normalize(&run(&b, &p, &calls)),
        );
        for (i, ((tool, args), (x, y))) in calls.iter().zip(na.iter().zip(&nb)).enumerate() {
            assert_eq!(x, y, "{arm}: call {i} {tool} {args}");
        }
        for (tool, args) in graph_calls() {
            let ans = answer(&a, &p, tool, &args);
            assert!(no_dep_graph_entries(&ans).is_empty(), "{arm} {tool}: {ans}");
        }
    }
}

/// A7, hidden equals absent: on default-only graphs, a world where
/// `h/app@private` exists but is hidden from the caller answers every call
/// of the battery byte-identically to a world without that branch (the
/// visible `h/lib@secret` and `h/nodefault@dev` count in both).
#[test]
fn a_hidden_ref_does_not_change_the_no_dep_graph_count() {
    const RULES: &[&str] = &["h/*", "!h/app@refs/heads/private"];
    fn kept(repo: &str, rf: &str) -> bool {
        !(repo == "h/app" && rf == "refs/heads/private")
    }
    let dir = tempfile::tempdir().unwrap();
    let m = make_corpus(&dir.path().join("mirrors"));
    let hidden = Side {
        snap: build_index(&m, &dir.path().join("idx-a")),
        graph: build_default_graph(&m, &dir.path().join("a.db")),
    };
    let r = own_mirrors(&restrict(&m, kept), &dir.path().join("mirrors-r"));
    let absent = Side {
        snap: build_index(&r, &dir.path().join("idx-r")),
        graph: build_default_graph(&r, &dir.path().join("r.db")),
    };
    let p = Principal::user("frank");
    for arm in [Arm::Full, Arm::DepsWhere] {
        let a = restricted_arm(&hidden, &[("frank", RULES)], arm);
        let b = restricted_arm(&absent, &[("frank", RULES)], arm);
        let calls = battery();
        let (na, nb) = (
            normalize(&run(&a, &p, &calls)),
            normalize(&run(&b, &p, &calls)),
        );
        for (i, ((tool, args), (x, y))) in calls.iter().zip(na.iter().zip(&nb)).enumerate() {
            assert_eq!(x, y, "{arm}: call {i} {tool} {args}");
        }
        // The count is live here: the two visible non-default branches.
        let d = answer(
            &a,
            &p,
            "lf_deps_dependents",
            &json!({"coordinate": "npm:lib"}),
        );
        assert_eq!(no_dep_graph_entries(&d)[0]["count"], json!(2), "{d}");
    }
}

/// `search_code`'s `context` (web-ui.md §16.2) is offered on the default
/// arm only: every evaluation arm refuses it (other than absent or 0) on
/// agents' transports, for `search_code` and `explain_query`, so the frozen
/// arms answer exactly as before; the web UI's own calls carry it on every
/// arm.
#[test]
fn context_is_refused_on_every_evaluation_arm() {
    let f = fixture();
    let p = Principal::user("alice");
    for arm in ARMS {
        let c = core(&f.full, Arc::new(AllVisible::new(t0())), arm);
        // `lean` is no evaluation arm: it answers as the default arm does,
        // and does not serve `explain_query`.
        let served = |tool: &&str| c.toolset().contains(tool);
        for tool in ["search_code", "explain_query"].into_iter().filter(served) {
            let offered = arm.answers_as_default();
            for (ctx, offered) in [(json!(3), offered), (json!(0), true)] {
                let a = json!({"query": "e", "context": ctx});
                let r = tools::call(&c, &p, tool, &a, CancelToken::new());
                match &r {
                    Ok(_) => assert!(offered, "{arm} {tool} {ctx}: accepted"),
                    Err(e) => {
                        assert!(!offered, "{arm} {tool} {ctx}: {e:?}");
                        assert_eq!(e.code, ErrorCode::InvalidArgument);
                    }
                }
            }
        }
        // Absent: unchanged.
        let a = json!({"query": "e"});
        assert!(tools::call(&c, &p, "search_code", &a, CancelToken::new()).is_ok());
        // The UI's transport, every arm: accepted (this corpus's files are
        // one line long, so there is no context to show; the lines
        // themselves are tested in search_code.rs).
        let a = json!({"query": "e", "context": 2});
        let o = tools::call_as(&c, &p, "search_code", &a, CancelToken::new(), true)
            .unwrap_or_else(|e| panic!("{arm}: {e:?}"));
        assert!(
            !o.structured["results"].as_array().unwrap().is_empty(),
            "{arm}"
        );
    }
}

/// The `sym:` refusal's hint before backlog R15, byte for byte.
const SYM_HINT_OLD: &str =
    "symbol search is not available; search the definition text, e.g. `func Name\\(`";

/// R15: with nav off, every arm (the five frozen ones included) and the
/// UI's calls keep the `sym:` refusal's hint byte for byte.
#[test]
fn sym_refusal_is_unchanged_on_every_arm_without_nav() {
    let f = fixture();
    let p = Principal::user("alice");
    for arm in ARMS {
        let c = core(&f.full, Arc::new(AllVisible::new(t0())), arm);
        for tool in ["search_code", "explain_query"] {
            for q in ["sym:Foo", "e -sym:Foo", "(sym:Foo or e)"] {
                let a = json!({"query": q, "syntax": "zoekt"});
                for ui in [false, true] {
                    // `lean` does not serve `explain_query` to agents.
                    if !ui && !c.toolset().contains(tool) {
                        assert_eq!((arm, tool), (Arm::Lean, "explain_query"));
                        continue;
                    }
                    let e = tools::call_as(&c, &p, tool, &a, CancelToken::new(), ui)
                        .err()
                        .unwrap_or_else(|| panic!("{arm} {tool} {q}: accepted"));
                    assert_eq!(e.code, ErrorCode::UnsupportedQuery, "{arm} {tool} {q}");
                    assert_eq!(
                        e.detail.as_deref(),
                        Some("`sym:` is not in the query subset"),
                        "{arm} {tool} {q}"
                    );
                    assert_eq!(
                        e.hint.as_deref(),
                        Some(SYM_HINT_OLD),
                        "{arm} {tool} {q} {ui}"
                    );
                }
            }
        }
    }
}

/// Values of indexed files with a line break, or a character that reorders
/// or hides text, stay on their row's line in every tool's text; the
/// structured content holds them as they are.
#[test]
fn file_values_stay_on_their_line_in_every_tools_text() {
    const ODD: &[(&str, &str, &[Branch])] = &[
        (
            "h/lib",
            "main",
            &[(
                "main",
                &[(
                    "package.json",
                    r#"{"name": "lib", "version": "1.5.0\nh/zz row\u202e"}"#,
                )],
            )],
        ),
        (
            "h/app",
            "main",
            &[(
                "main",
                &[(
                    "sub\u{2028}h/package.json",
                    r#"{"name": "app", "version": "0.1.0",
                        "dependencies": {"lib": "^1.2.0\nh/zz row\u001b[2K"}}"#,
                )],
            )],
        ),
    ];
    let dir = tempfile::tempdir().unwrap();
    let m = make_corpus_of(&dir.path().join("mirrors"), ODD, &[]);
    let side = Side {
        snap: build_index(&m, &dir.path().join("idx")),
        graph: build_graph(&m, &dir.path().join("odd.db")),
    };
    let c = core(&side, Arc::new(AllVisible::new(t0())), Arm::Full);
    let p = Principal::user("alice");
    let claims = json!({"claims": [
        {"id": "a", "repo": "h/app", "kind": "depends_on",
         "subject": {"coordinate": "npm:lib", "via": "direct"}},
        {"id": "b", "repo": "h/lib", "kind": "publishes", "subject": {"coordinate": "npm:lib"}},
    ]});
    let calls = [
        ("lf_deps_dependents", json!({"coordinate": "npm:lib"})),
        ("lf_deps_dependencies", json!({"repo": "h/app"})),
        ("lf_deps_publishes", json!({"repo": "h/lib"})),
        ("lf_deps_resolve", json!({"coordinate": "npm:lib"})),
        ("lf_deps_impact", json!({"repo": "h/lib"})),
        ("lf_deps_build_facts", json!({"repo": "h/app"})),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": "npm:lib"}),
        ),
        ("verify_claims", claims),
    ];
    let mut wrong = Vec::new();
    for (tool, args) in calls {
        let a = answer(&c, &p, tool, &args);
        let text = a["text"].as_str().unwrap();
        let raw = |s: &str| {
            ['\u{202e}', '\u{2028}', '\u{1b}']
                .iter()
                .any(|c| s.contains(*c))
                || s.lines().any(|l| l.trim_start().starts_with("h/zz"))
        };
        if a["ok"].is_null() || raw(text) || !text.contains("U+") {
            wrong.push(format!("{tool}: {text}"));
        }
        // The structured content is not touched: no escape in it.
        assert!(!a["ok"]["results"].to_string().contains("U+"), "{tool}");
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}
