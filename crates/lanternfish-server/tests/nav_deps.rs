//! Graph scopes of the `lf_nav_*` tools on the standalone server with a
//! dependency graph (docs/design/nav.md §7.4, §9.4; fixture-verified
//! only), in the `deps_union::bob_sees_nothing_derived_from_hidden_repos_or_refs`
//! style: every call by bob on A (the full index and graph,
//! `RefSetVisibility`) equals the same call on R (an index and a graph of
//! his visible refs only), and no hidden-only string appears. Also the
//! arm table with a db: the deps arms take nav, the frozen arms refuse it.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/corpus.rs"]
mod corpus;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use corpus::{RepoSpec, build_graph, make_corpus, restrict};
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
use lanternfish_server::toolset::{ARMS, Arm, Toolset};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use serde_json::{Value, json};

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
    vec![
        (
            "h/widget",
            "main",
            vec![
                (
                    "main",
                    vec![
                        ("pom.xml", pom("com.example", "widget", &[])),
                        (
                            "src/Widget.java",
                            "class Widget {\n  void render() {}\n}\n".into(),
                        ),
                    ],
                ),
                (
                    "secret",
                    vec![
                        ("pom.xml", pom("com.example", "widget", &[])),
                        (
                            "src/SecretWidget.java",
                            "class SecretWidget { void render() { secretRenderZq(); } }\n".into(),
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
                            "src/App.java",
                            "class App {\n  void run() { new Widget().render(); }\n}\n".into(),
                        ),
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
                            "src/PrivateApp.java",
                            "class PrivateApp { void render() {} }\n".into(),
                        ),
                    ],
                ),
            ],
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
                    (
                        "src/HidUser.java",
                        "class HidUser { void go() { new Widget().render(); } }\n".into(),
                    ),
                ],
            )],
        ),
        (
            "h/other",
            "main",
            vec![(
                "main",
                vec![
                    (
                        "pom.xml",
                        pom(
                            "org.o",
                            "other",
                            &[("com.example", "widget"), ("org.ext", "outside")],
                        ),
                    ),
                    (
                        "src/Other.java",
                        "class Other { void render() {} }\n".into(),
                    ),
                ],
            )],
        ),
    ]
}

fn bob_sees(repo: &str, rf: &str) -> bool {
    !(repo == "h/hiddenrepo"
        || (repo == "h/consumer" && rf == "refs/heads/private")
        || (repo == "h/widget" && rf == "refs/heads/secret"))
}

const BOB_RULES: &[&str] = &[
    "h/*",
    "!h/hiddenrepo",
    "!h/consumer@refs/heads/private",
    "!h/widget@refs/heads/secret",
];

const BOB_TAINT: &[&str] = &[
    "h/hiddenrepo",
    "HidUser",
    "secretRenderZq",
    "SecretWidget",
    "PrivateApp",
    "refs/heads/private",
    "refs/heads/secret",
];

struct Side {
    snap: Arc<dyn IndexSnapshot>,
    graph: PathBuf,
}

struct Fx {
    _dir: tempfile::TempDir,
    full: Side,
    bob: Side,
}

fn side(m: &Manifest, dir: &std::path::Path) -> Side {
    let idx = dir.join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    let nb = NavBuild::in_process();
    let scheme = nb.scheme();
    SpikeEngine::legacy_d2()
        .with_nav(nb)
        .index(m, &idx)
        .unwrap();
    let snap = SpikeSnapshot::open(m, &idx, 1)
        .unwrap()
        .with_nav(scheme)
        .unwrap();
    assert!(snap.nav_available());
    Side {
        snap: Arc::new(snap),
        graph: build_graph(m, &dir.join("deps.db")),
    }
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = make_corpus(&dir.path().join("mirrors"), "navdeps", specs());
        Fx {
            full: side(&m, &dir.path().join("full")),
            bob: side(&restrict(&m, bob_sees), &dir.path().join("bob")),
            _dir: dir,
        }
    })
}

fn core(s: &Side, vis: Arc<dyn Visibility>, arm: Arm) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(s.snap.clone())),
        vis,
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(arm, arm.has_deps().then(|| DepsDb::open(&s.graph).unwrap()))
                .unwrap()
                .with_nav(true)
                .unwrap(),
            ..Default::default()
        },
    )
}

fn answer(c: &Core, who: &str, tool: &str, args: &Value) -> Value {
    match tools::call(c, &Principal::user(who), tool, args, CancelToken::new()) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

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
            s
        })
        .collect()
}

fn calls() -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    for sym in ["render", "Widget", "secretRenderZq", "HidUser", "run"] {
        for (scope, repo) in [
            ("dependents", "h/widget"),
            ("deps_of_repo", "h/consumer"),
            ("deps_of_repo", "h/other"),
            ("dependents", "h/consumer"),
            ("dependents", "h/hiddenrepo"),
            ("deps_of_repo", "h/hiddenrepo"),
            ("dependents", "h/nothere"),
            ("dependents", "H/Widget"),
        ] {
            for tool in ["lf_nav_definitions", "lf_nav_references"] {
                out.push((tool, json!({"symbol": sym, "scope": scope, "repo": repo})));
            }
            out.push((
                "lf_nav_references",
                json!({"symbol": sym, "scope": scope, "repo": repo, "path": "src/**", "limit": 1}),
            ));
        }
    }
    // Fixed refusals.
    for x in [
        json!({"symbol": "render", "scope": "dependents", "repo": "h/widget", "ref": "secret"}),
        json!({"symbol": "render", "scope": "dependents", "repo": "h/hiddenrepo", "refs": ["main"]}),
        json!({"symbol": "render", "scope": "deps_of_repo", "repos": ["h/hiddenrepo"], "repo": "h/consumer"}),
        json!({"symbol": "render", "scope": "deps_of_repo"}),
    ] {
        out.push(("lf_nav_definitions", x));
    }
    out
}

#[test]
fn bob_sees_nothing_hidden_through_graph_scopes() {
    let f = fx();
    for arm in [Arm::Deps, Arm::DepsWhere, Arm::Full] {
        let vis = RefSetVisibility::from_rules(
            [("bob", BOB_RULES), ("alice", &["h/*"][..])],
            ManualClock::fixed().now(),
        )
        .unwrap();
        let a = core(&f.full, Arc::new(vis), arm);
        let r = core(
            &f.bob,
            Arc::new(AllVisible::new(ManualClock::fixed().now())),
            arm,
        );
        let calls = calls();
        for (t, x) in &calls {
            let _ = answer(&a, "alice", t, x);
        }
        let on_a: Vec<Value> = calls.iter().map(|(t, x)| answer(&a, "bob", t, x)).collect();
        let on_r: Vec<Value> = calls.iter().map(|(t, x)| answer(&r, "bob", t, x)).collect();
        let mut rows = 0;
        for (i, ((tool, args), (x, y))) in calls
            .iter()
            .zip(normalize(&on_a).iter().zip(&normalize(&on_r)))
            .enumerate()
        {
            assert_eq!(x, y, "{arm}: call {i} {tool} {args} differs from R");
        }
        for ((tool, args), ans) in calls.iter().zip(&on_a) {
            let req = args.to_string();
            let body = ans.to_string();
            for t in BOB_TAINT {
                if !req.contains(t) {
                    assert!(
                        !body.contains(t),
                        "{arm}: {tool} {args} leaks {t:?}:\n{body}"
                    );
                }
            }
            rows += ans["ok"]["results"]["results"]
                .as_array()
                .map_or(0, Vec::len);
        }
        assert!(rows > 0, "{arm}: the graph scopes must find rows");
        // Positive: widget's dependents reach consumer for bob, and
        // hiddenrepo for alice.
        let q = json!({"symbol": "render", "scope": "dependents", "repo": "h/widget",
                       "response_format": "detailed"});
        let repos = |v: &Value| -> Vec<String> {
            let mut r: Vec<String> = v["ok"]["results"]["results"]
                .as_array()
                .unwrap_or_else(|| panic!("{v}"))
                .iter()
                .map(|x| x["repo"].as_str().unwrap().to_string())
                .collect();
            r.dedup();
            r.sort();
            r.dedup();
            r
        };
        let b = answer(&a, "bob", "lf_nav_references", &q);
        assert_eq!(repos(&b), ["h/consumer", "h/other", "h/widget"], "{b}");
        let al = answer(&a, "alice", "lf_nav_references", &q);
        assert!(repos(&al).contains(&"h/hiddenrepo".to_string()), "{al}");
        // deps_of_repo counts the external edge in scope_notes.
        let o = answer(
            &a,
            "bob",
            "lf_nav_references",
            &json!({"symbol": "render", "scope": "deps_of_repo", "repo": "h/other"}),
        );
        assert_eq!(o["ok"]["results"]["scope_notes"]["deps_external"], 1, "{o}");
    }
}

#[test]
fn deps_arms_take_nav_and_frozen_arms_refuse_it_with_a_db() {
    let f = fx();
    for arm in ARMS {
        if !arm.has_deps() {
            continue;
        }
        let t = Toolset::new(arm, Some(DepsDb::open(&f.full.graph).unwrap())).unwrap();
        let r = t.clone().with_nav(true);
        assert_eq!(r.is_err(), arm.is_frozen(), "{arm}");
        if let Err(e) = r {
            assert!(e.to_string().contains("frozen"), "{arm}: {e}");
        }
        // Off never changes the arm.
        assert_eq!(
            t.clone().with_nav(false).unwrap().names(),
            t.names(),
            "{arm}"
        );
    }
}

/// R15: the `sym:` refusal names `lf_nav_definitions` on the default arm
/// only. The deps arms and `full` with nav on keep the old hint byte for
/// byte, as every evaluation arm's surface stays as it was.
#[test]
fn sym_refusal_is_unchanged_on_the_deps_arms_with_nav() {
    const OLD: &str =
        "symbol search is not available; search the definition text, e.g. `func Name\\(`";
    let f = fx();
    for arm in ARMS {
        if !arm.has_deps() || arm.is_frozen() {
            continue;
        }
        let c = core(
            &f.full,
            Arc::new(AllVisible::new(ManualClock::fixed().now())),
            arm,
        );
        assert!(c.toolset().has_nav(), "{arm}");
        for tool in ["search_code", "explain_query"] {
            let a = json!({"query": "sym:Foo", "syntax": "zoekt"});
            let v = answer(&c, "alice", tool, &a);
            assert_eq!(
                v["err"]["error"]["code"], "unsupported_query",
                "{arm} {tool}: {v}"
            );
            assert_eq!(v["err"]["error"]["hint"], json!(OLD), "{arm} {tool}");
        }
    }
}

/// `from` and `imports` are the default arm's: every other arm's nav
/// schemas and instructions are what they were without them, and a call
/// with one fails there as a call with any unknown argument does.
#[test]
fn import_labels_are_on_the_default_arm_only() {
    let f = fx();
    let mut seen = 0;
    for arm in ARMS {
        if arm.is_frozen() {
            continue;
        }
        let db = arm.has_deps().then(|| DepsDb::open(&f.full.graph).unwrap());
        let t = Toolset::new(arm, db).unwrap().with_nav(true).unwrap();
        let offered = arm == Arm::Default;
        for d in t.definitions() {
            let name = d["name"].as_str().unwrap();
            if !lanternfish_server::nav::NAV_TOOL_NAMES.contains(&name) {
                continue;
            }
            seen += 1;
            for arg in ["from", "imports"] {
                assert_eq!(
                    d["inputSchema"]["properties"].get(arg).is_some(),
                    offered,
                    "{arm} {name} {arg}"
                );
            }
            // Nor does any text of the definition speak of them.
            if !offered {
                let text = d.to_string();
                for word in ["import", "\\\"from\\\"", "in_module"] {
                    assert!(!text.contains(word), "{arm} {name}: {word} in {text}");
                }
            }
        }
        let text = t.instructions();
        for word in ["pass from", "in_module", "not_imported", "imports filters"] {
            assert_eq!(text.contains(word), offered, "{arm}: {word}");
        }
        if !offered && !arm.is_lean() {
            assert!(
                text.contains(
                    "counts always cover every row. Scope: repo (with ref), or \
                     repos/refs/path as search_code"
                ),
                "{arm}: {text}"
            );
        }
        let c = core(
            &f.full,
            Arc::new(AllVisible::new(ManualClock::fixed().now())),
            arm,
        );
        for tool in lanternfish_server::nav::NAV_TOOL_NAMES {
            let ask = |extra: &str, v: Value| {
                let mut a = json!({"symbol": "render"});
                a[extra] = v;
                answer(&c, "alice", tool, &a)
            };
            let unknown = ask("nosuch", json!("x"))["err"]["error"]["detail"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(unknown.starts_with("unknown field `nosuch`"), "{unknown}");
            // Arguments that are no object come from no client (HTTP and
            // MCP take objects alone), only from a caller in the process.
            // An arm without the labels refuses them in the words it
            // always had.
            if !offered {
                for (args, words) in [
                    (
                        json!("x"),
                        "invalid type: string \"x\", expected struct NavArgs",
                    ),
                    (
                        json!(7),
                        "invalid type: integer `7`, expected struct NavArgs",
                    ),
                    (
                        json!(true),
                        "invalid type: boolean `true`, expected struct NavArgs",
                    ),
                    (
                        json!([]),
                        "invalid length 0, expected struct NavArgs with 12 elements",
                    ),
                ] {
                    let got = answer(&c, "alice", tool, &args);
                    assert_eq!(got["err"]["error"]["detail"], words, "{arm} {tool}");
                }
                // A list gives the arguments in order, as it always did.
                let by_name = answer(&c, "alice", tool, &json!({"symbol": "render"}));
                let by_place = answer(&c, "alice", tool, &json!(["render"]));
                assert!(by_name.get("ok").is_some(), "{by_name}");
                assert_eq!(by_place["ok"], by_name["ok"], "{arm} {tool}");
                let nine = json!(["render", null, null, null, null, null, null, null, 0]);
                let nine = answer(&c, "alice", tool, &nine);
                let limit = answer(&c, "alice", tool, &json!({"symbol": "render", "limit": 0}));
                assert_eq!(nine["err"], limit["err"], "{arm} {tool}");
            }
            for (arg, v) in [("from", json!("a/b")), ("imports", json!(["imported"]))] {
                let got = ask(arg, v);
                if offered {
                    let e = &got["err"]["error"]["detail"];
                    assert!(
                        got.get("ok").is_some() || e == "imports needs from",
                        "{got}"
                    );
                    continue;
                }
                assert_eq!(
                    got["err"]["error"]["code"], "invalid_argument",
                    "{arm}: {got}"
                );
                assert_eq!(
                    got["err"]["error"]["detail"],
                    json!(unknown.replace("nosuch", arg)),
                    "{arm} {tool}"
                );
                assert!(!unknown.contains("`from`"), "{arm}: {unknown}");
            }
        }
    }
    assert_eq!(seen, 12, "two tools on each of six arms");
}
