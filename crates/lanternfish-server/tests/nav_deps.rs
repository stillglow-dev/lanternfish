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
        // Two whose POM names a package by a property that nothing defines:
        // each may depend on `widget`.
        (
            "h/gap",
            "main",
            vec![(
                "main",
                vec![
                    (
                        "pom.xml",
                        pom("org.g", "gap", &[("com.example", "${undef}")]),
                    ),
                    ("src/Gap.java", "class Gap { void render() {} }\n".into()),
                ],
            )],
        ),
        (
            "h/hiddengap",
            "main",
            vec![(
                "main",
                vec![
                    (
                        "pom.xml",
                        pom("org.hid", "hiddengap", &[("com.example", "${undefZq}")]),
                    ),
                    ("build.gradle", "apply from: more\n".into()),
                ],
            )],
        ),
    ]
}

fn bob_sees(repo: &str, rf: &str) -> bool {
    !(repo == "h/hiddenrepo"
        || repo == "h/hiddengap"
        || (repo == "h/consumer" && rf == "refs/heads/private")
        || (repo == "h/widget" && rf == "refs/heads/secret"))
}

const BOB_RULES: &[&str] = &[
    "h/*",
    "!h/hiddenrepo",
    "!h/hiddengap",
    "!h/consumer@refs/heads/private",
    "!h/widget@refs/heads/secret",
];

const BOB_TAINT: &[&str] = &[
    "h/hiddenrepo",
    "h/hiddengap",
    "undefZq",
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
            toolset: Toolset::new(arm, Some(DepsDb::open(&s.graph).unwrap()))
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
            ("deps_of_repo", "h/gap"),
            ("dependents", "h/gap"),
            ("deps_of_repo", "h/hiddengap"),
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

/// The reasons of `skipped[]`, and the hint of the first.
fn said(a: &Value) -> (Vec<String>, String) {
    let all = a["ok"]["skipped"]
        .as_array()
        .unwrap_or_else(|| panic!("{a}"));
    assert_eq!(a["ok"]["complete"], json!(all.is_empty()), "{a}");
    let hint = |s: &Value| s["suggested"]["hint"].as_str().unwrap().to_string();
    (
        all.iter()
            .map(|s| s["reason"].as_str().unwrap().to_string())
            .collect(),
        all.first().map(hint).unwrap_or_default(),
    )
}

/// A repository that the graph may have missed is not left out of a scope
/// without a word: a declaration that was not read is named, as by the deps
/// tools, and counted over what the caller sees.
#[test]
fn a_scope_that_may_lack_a_repository_says_so() {
    let f = fx();
    let vis = |rules: &[&str]| {
        let at = ManualClock::fixed().now();
        Arc::new(RefSetVisibility::from_rules([("bob", rules)], at).unwrap())
    };
    let ask = |rules: &[&str], scope: &str, repo: &str| {
        let c = core(&f.full, vis(rules), Arm::Full);
        let args = json!({"symbol": "render", "scope": scope, "repo": repo});
        answer(&c, "bob", "lf_nav_references", &args)
    };
    let a = ask(BOB_RULES, "dependents", "h/widget");
    let (r, hint) = said(&a);
    assert_eq!(r, ["computed_dependency"], "{a}");
    assert!(hint.starts_with("1 file(s) (maven 1)"), "{hint}");
    assert!(hint.ends_with(": h/gap@main:pom.xml"), "{hint}");
    let (r, hint) = said(&ask(BOB_RULES, "deps_of_repo", "h/gap"));
    assert_eq!(r, ["computed_dependency"]);
    assert!(hint.ends_with(": h/gap@main:pom.xml"), "{hint}");
    // Who may read the other one is told of it too.
    let (_, hint) = said(&ask(&["h/*"], "dependents", "h/widget"));
    assert!(hint.contains("h/hiddengap@main:"), "{hint}");
    // Neither matters for what these depend on, or without it in view.
    let (r, _) = said(&ask(BOB_RULES, "deps_of_repo", "h/consumer"));
    assert!(r.is_empty(), "{r:?}");
    let few = &["h/widget@refs/heads/main", "h/consumer@refs/heads/main"][..];
    let (r, _) = said(&ask(few, "dependents", "h/widget"));
    assert!(r.is_empty(), "{r:?}");
}

/// Repositories of which one file each is not read as it should be.
fn gap_specs() -> Vec<RepoSpec> {
    const BROKEN_POM: &str = "<project>\n";
    const BROKEN_NPM: &str = "{\n";
    const NPM: &str = r#"{"name": "app", "dependencies": {"left": "^1.0.0"}}"#;
    const NPM_LOCK: &str = r#"{"name": "app", "lockfileVersion": 3, "packages": {"": {"name": "app", "dependencies": {"left": "^1.0.0"}}, "node_modules/left": {"version": "1.0.0", "dependencies": {"deep": "1"}}, "node_modules/deep": {"version": "1.0.0"}}}"#;
    const YARN: &str = "left@^1.0.0:\n  version \"1.0.0\"\n";
    const PY: &str = "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n";
    const UV: &str = "version = 1\n\n[[package]]\nname = \"left\"\nversion = \"1.0.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
    let whole = |a: &str| ("pom.xml", pom("org.k", a, &[]));
    let one = |id: &'static str, mut files: Vec<(&'static str, String)>| -> RepoSpec {
        files.push(("src/A.java", "class A { void render() {} }\n".into()));
        (id, "main", vec![("main", files)])
    };
    let orphan = "<project><parent><groupId>org.up</groupId><artifactId>up</artifactId><version>1</version><relativePath/></parent><artifactId>orphan</artifactId></project>";
    vec![
        one("g/lib", vec![whole("lib")]),
        one("g/broken", vec![("pom.xml", BROKEN_POM.into())]),
        one(
            "g/broken-test",
            vec![whole("bt"), ("tests/a/pom.xml", BROKEN_POM.into())],
        ),
        one("g/broken-npm", vec![("package.json", BROKEN_NPM.into())]),
        one("g/orphan", vec![("pom.xml", orphan.into())]),
        one(
            "g/uses",
            vec![("pom.xml", pom("org.k", "uses", &[("org.ext", "outside")]))],
        ),
        one(
            "g/lib-broken",
            vec![whole("lb"), ("web/package.json", BROKEN_NPM.into())],
        ),
        // Only its lockfile, which is not read in full, lists `deep`.
        one(
            "g/npm-lock",
            vec![
                ("package.json", NPM.into()),
                ("package-lock.json", NPM_LOCK.into()),
            ],
        ),
        one("g/npm-no-lock", vec![("package.json", NPM.into())]),
        // Nothing claims this one.
        one(
            "g/lone-lock",
            vec![whole("ll"), ("js/yarn.lock", YARN.into())],
        ),
        one(
            "g/pdm",
            vec![("pyproject.toml", PY.into()), ("pdm.lock", String::new())],
        ),
        one(
            "g/uv-new",
            vec![
                ("pyproject.toml", PY.into()),
                ("uv.lock", UV.replace("= 1", "= 9")),
            ],
        ),
        one(
            "g/uv",
            vec![("pyproject.toml", PY.into()), ("uv.lock", UV.into())],
        ),
        one(
            "g/uv-build",
            vec![
                (
                    "pyproject.toml",
                    format!("[build-system]\nrequires = [\"hatchling\"]\n\n{PY}"),
                ),
                ("uv.lock", UV.into()),
            ],
        ),
        (
            "g/hidden-lock",
            "main",
            vec![
                (
                    "main",
                    vec![
                        whole("hl"),
                        ("src/A.java", "class A { void render() {} }\n".into()),
                    ],
                ),
                (
                    "secret",
                    vec![
                        ("package.json", NPM.into()),
                        ("package-lock.json", NPM_LOCK.into()),
                    ],
                ),
            ],
        ),
        one(
            "g/lib-broken-test",
            vec![whole("lbt"), ("tests/a/package.json", BROKEN_NPM.into())],
        ),
        one(
            "g/lib-unnamed",
            vec![
                whole("lu"),
                (
                    "setup.py",
                    "from setuptools import setup\nsetup(name=NAME)\n".into(),
                ),
            ],
        ),
    ]
}

/// Each reason a scope may be short has its entry: of the repository's own
/// files, of those of the others that may depend on it, and of a parent.
#[test]
fn each_reason_for_a_short_scope_is_given() {
    let dir = tempfile::tempdir().unwrap();
    let m = make_corpus(&dir.path().join("mirrors"), "navgaps", gap_specs());
    let all = side(&m, &dir.path().join("all"));
    let mut wrong = Vec::new();
    for (scope, repo, other, want) in [
        ("dependents", "g/lib", None, None),
        (
            "dependents",
            "g/lib",
            Some("g/broken"),
            Some(("manifest_not_read", "g/broken@main:pom.xml")),
        ),
        (
            "dependents",
            "g/lib",
            Some("g/broken-test"),
            Some(("manifest_not_read", "g/broken-test@main:tests/a/pom.xml")),
        ),
        // It publishes no npm package.
        ("dependents", "g/lib", Some("g/broken-npm"), None),
        (
            "dependents",
            "g/lib",
            Some("g/orphan"),
            Some(("parent_not_read", "g/orphan@main:pom.xml (org.up:up:1)")),
        ),
        // What it publishes may be more than is known.
        (
            "dependents",
            "g/lib-broken",
            None,
            Some(("manifest_not_read", "g/lib-broken@main:web/package.json")),
        ),
        (
            "dependents",
            "g/lib-broken-test",
            None,
            Some((
                "manifest_not_read",
                "g/lib-broken-test@main:tests/a/package.json",
            )),
        ),
        (
            "dependents",
            "g/lib-unnamed",
            None,
            Some(("computed_name", "g/lib-unnamed@main:setup.py")),
        ),
        ("deps_of_repo", "g/lib", Some("g/broken"), None),
        (
            "deps_of_repo",
            "g/lib-broken",
            None,
            Some(("manifest_not_read", "g/lib-broken@main:web/package.json")),
        ),
        (
            "deps_of_repo",
            "g/lib-broken-test",
            None,
            Some((
                "manifest_not_read",
                "g/lib-broken-test@main:tests/a/package.json",
            )),
        ),
        (
            "deps_of_repo",
            "g/orphan",
            None,
            Some(("parent_not_read", "g/orphan@main:pom.xml (org.up:up:1)")),
        ),
        ("deps_of_repo", "g/uses", None, None),
        ("deps_of_repo", "g/uses", Some("g/broken-npm"), None),
        (
            "deps_of_repo",
            "g/uses",
            Some("g/broken"),
            Some(("publisher_not_read", "g/broken@main:pom.xml")),
        ),
    ] {
        let rules: Vec<&str> = std::iter::once(repo).chain(other).collect();
        let at = ManualClock::fixed().now();
        let vis = RefSetVisibility::from_rules([("bob", rules.as_slice())], at).unwrap();
        let c = core(&all, Arc::new(vis), Arm::Full);
        let args = json!({"symbol": "render", "scope": scope, "repo": repo});
        let (reasons, hint) = said(&answer(&c, "bob", "lf_nav_references", &args));
        let ok = match want {
            Some((reason, file)) => reasons == [reason] && hint.ends_with(&format!(": {file}")),
            None => reasons.is_empty(),
        };
        if !ok {
            wrong.push(format!("{scope} {rules:?}: {reasons:?} {hint}"));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// A lockfile that is not read in full lists packages whose repository the
/// scope `deps_of_repo` lacks. What no lockfile lists is not in question, and
/// neither is a lockfile of a ref that the caller cannot see.
#[test]
fn a_scope_says_which_lockfiles_it_does_not_rest_on() {
    let dir = tempfile::tempdir().unwrap();
    let m = make_corpus(&dir.path().join("mirrors"), "navlocks", gap_specs());
    let all = side(&m, &dir.path().join("all"));
    for (scope, repo, want) in [
        ("deps_of_repo", "g/npm-lock", Some("npm 1")),
        ("deps_of_repo", "g/lone-lock", Some("npm 1")),
        ("deps_of_repo", "g/pdm", Some("pypi 1")),
        ("deps_of_repo", "g/uv-new", Some("pypi 1")),
        ("deps_of_repo", "g/uv", None),
        ("deps_of_repo", "g/uv-build", None),
        ("deps_of_repo", "g/npm-no-lock", None),
        ("deps_of_repo", "g/hidden-lock@refs/heads/main", None),
        ("deps_of_repo", "g/hidden-lock", Some("npm 1")),
        // It takes the declared dependencies of the others only.
        ("dependents", "g/npm-lock", None),
    ] {
        let at = ManualClock::fixed().now();
        let vis = RefSetVisibility::from_rules([("bob", &[repo][..])], at).unwrap();
        let c = core(&all, Arc::new(vis), Arm::Full);
        let id = repo.split('@').next().unwrap();
        let args = json!({"symbol": "render", "scope": scope, "repo": id});
        let a = answer(&c, "bob", "lf_nav_references", &args);
        let (reasons, hint) = said(&a);
        match want {
            Some(n) => {
                assert_eq!(reasons, ["indirect_not_read"], "{repo}: {a}");
                assert!(hint.contains(&format!("({n})")), "{repo}: {hint}");
            }
            None => assert!(reasons.is_empty(), "{repo}: {a}"),
        }
    }
}

/// A graph of an older version lacks notes, so a scope from it may lack a
/// repository.
#[test]
fn a_scope_from_an_older_graph_says_so() {
    let f = fx();
    let dir = tempfile::tempdir().unwrap();
    let old = Side {
        snap: f.full.snap.clone(),
        graph: dir.path().join("old.db"),
    };
    std::fs::copy(&f.full.graph, &old.graph).unwrap();
    let conn = rusqlite::Connection::open(&old.graph).unwrap();
    let sql = "UPDATE meta SET value = '5' WHERE key = 'bf_resolver_version'";
    assert_eq!(conn.execute(sql, []).unwrap(), 1);
    drop(conn);
    let few = &["h/widget@refs/heads/main", "h/consumer@refs/heads/main"][..];
    let at = ManualClock::fixed().now();
    let vis = RefSetVisibility::from_rules([("bob", few)], at).unwrap();
    let c = core(&old, Arc::new(vis), Arm::Full);
    for (scope, repo) in [("dependents", "h/widget"), ("deps_of_repo", "h/consumer")] {
        let args = json!({"symbol": "render", "scope": scope, "repo": repo});
        let a = answer(&c, "bob", "lf_nav_references", &args);
        assert_eq!(said(&a).0, ["dep_graph_outdated"], "{a}");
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
