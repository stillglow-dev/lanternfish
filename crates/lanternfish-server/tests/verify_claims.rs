//! `verify_claims` (design agent-tools §2, §6).
//!
//! A small Maven/Gradle corpus of real git mirrors:
//!
//! - `h/leaf` publishes `org.leaf:leaf` and holds `src/Util.java`;
//! - `h/r` is the transitive-21 shape: an aggregator `agg` whose published
//!   POM is flattened with `<dependencies>remove</dependencies>`, so it
//!   loses its own module `impl`, which depends on the leaf;
//! - `h/starter` depends on `agg`;
//! - `h/app` depends on the starter and on `org.h:hidlib`; it holds
//!   `RetryPolicy`, a vendored copy of `Util.java` and a file over the
//!   size cap whose text is never indexed. Its `other` branch adds
//!   `org.other:thing`;
//! - `h/hid` publishes `org.h:hidlib` (depending on the leaf directly) and
//!   also holds `RetryPolicy`;
//! - `h/conv` is a Gradle build whose module applies a local convention
//!   plugin (its declarations are not complete).
//!
//! **Leaks.** bob sees everything except `h/hid` and `h/app@other`. Every
//! battery answer for bob on the full index and graph (A, with
//! `RefSetVisibility`) must equal the answer on an index and graph built
//! from bob's visible refs only (R), after numbering snapshot tokens; a
//! taint scan checks that no hidden-only string appears. Hidden and absent
//! targets, refs, cites and vendoring sources answer alike.
//!
//! **Golden.** bob's battery as concise text is
//! `tests/golden/verify_claims_concise.txt` (`LANTERNFISH_BLESS=1`).

#[path = "support/corpus.rs"]
mod corpus;
use corpus::git;

#[path = "support/fixture_dir.rs"]
mod dirs;
#[path = "support/golden.rs"]
mod golden;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use golden::check_golden;
use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_deps::{EcosystemParser, ExtractCache, Limits};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::claims::MAX_STRUCTURED_BYTES;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use serde_json::{Value, json};

type Files = Vec<(&'static str, String)>;
type Branch = (&'static str, Files);

const PARENT: &str =
    "<parent><groupId>org.r</groupId><artifactId>r-root</artifactId><version>1</version></parent>";
const FLATTEN: &str = r#"<build><plugins><plugin><groupId>org.codehaus.mojo</groupId><artifactId>flatten-maven-plugin</artifactId>
  <configuration><pomElements><dependencies>remove</dependencies></pomElements></configuration>
  <executions><execution><id>flatten</id><phase>process-resources</phase><goals><goal>flatten</goal></goals></execution></executions>
</plugin></plugins></build>"#;
const APP_JAVA: &str = "package org.a;\n\nclass App {\n    RetryPolicy policy;\n}\n";
const UTIL: &str = "package org.leaf;\n\npublic final class Util {\n    public static int twice(int x) {\n        return 2 * x;\n    }\n}\n";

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

fn corpus() -> Vec<(&'static str, &'static str, Vec<Branch>)> {
    let big = format!("{}\nSECRETPHRASE\n", "x".repeat((1 << 20) + 16));
    let app_main: Files = vec![
        (
            "pom.xml",
            pom("org.a", "app", &[("org.s", "starter"), ("org.h", "hidlib")]),
        ),
        ("src/App.java", APP_JAVA.into()),
        ("third_party/Util.java", UTIL.into()),
        ("data/huge.txt", big),
    ];
    let mut app_other = app_main.clone();
    app_other[0].1 = pom(
        "org.a",
        "app",
        &[("org.s", "starter"), ("org.other", "thing")],
    );
    vec![
        (
            "h/leaf",
            "main",
            vec![(
                "main",
                vec![
                    ("pom.xml", pom("org.leaf", "leaf", &[])),
                    ("src/Util.java", UTIL.into()),
                ],
            )],
        ),
        (
            "h/r",
            "main",
            vec![(
                "main",
                vec![
                    (
                        "pom.xml",
                        "<project><groupId>org.r</groupId><artifactId>r-root</artifactId><version>1</version>\n  <packaging>pom</packaging><modules><module>agg</module><module>impl</module></modules></project>\n".into(),
                    ),
                    (
                        "agg/pom.xml",
                        format!(
                            "<project>{PARENT}<artifactId>agg</artifactId><dependencies>\n<dependency><groupId>org.r</groupId><artifactId>impl</artifactId><version>1</version></dependency>\n</dependencies>{FLATTEN}</project>\n"
                        ),
                    ),
                    (
                        "impl/pom.xml",
                        format!(
                            "<project>{PARENT}<artifactId>impl</artifactId>\n  <dependencies><dependency><groupId>org.leaf</groupId><artifactId>leaf</artifactId><version>1</version></dependency></dependencies>\n</project>\n"
                        ),
                    ),
                ],
            )],
        ),
        (
            "h/starter",
            "main",
            vec![(
                "main",
                vec![("pom.xml", pom("org.s", "starter", &[("org.r", "agg")]))],
            )],
        ),
        (
            "h/app",
            "main",
            vec![("main", app_main), ("other", app_other)],
        ),
        (
            "h/hid",
            "main",
            vec![(
                "main",
                vec![
                    ("pom.xml", pom("org.h", "hidlib", &[("org.leaf", "leaf")])),
                    (
                        "src/Hid.java",
                        "class Hid {\n    RetryPolicy hiddenpolicy;\n}\n".into(),
                    ),
                ],
            )],
        ),
        (
            "h/goapp",
            "main",
            vec![(
                "main",
                vec![(
                    "go.mod",
                    "module example.test/goapp\n\ngo 1.22\n\nrequire example.test/acme/lib v1.2.0\n".into(),
                )],
            )],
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

fn bob_sees(repo: &str, rf: &str) -> bool {
    !(repo == "h/hid" || (repo == "h/app" && rf == "refs/heads/other"))
}
const BOB: &[&str] = &["h/*", "!h/hid", "!h/app@refs/heads/other"];
const BOB_TAINT: &[&str] = &[
    "h/hid",
    "hiddenpolicy",
    "Hid.java",
    "org.other",
    "thing",
    "refs/heads/other",
    "@other",
];

fn make_corpus(root: &Path) -> Manifest {
    make_corpus_of(root, corpus())
}

/// A Gradle build with one strict declaration and one module whose
/// coordinate is computed (its own fixture: the shared one feeds frozen
/// golden text).
fn gv_corpus() -> Vec<(&'static str, &'static str, Vec<Branch>)> {
    vec![
        (
            "h/gv",
            "main",
            vec![(
                "main",
                vec![
                    (
                        "settings.gradle.kts",
                        "rootProject.name = \"gv\"\ninclude(\":a\", \":b\")\n".into(),
                    ),
                    (
                        "a/build.gradle.kts",
                        "plugins {\n    java\n}\n\ndependencies {\n    implementation(\"org.x:lib:1.0!!\")\n}\n".into(),
                    ),
                    (
                        "b/build.gradle.kts",
                        "plugins {\n    java\n}\n\nval coord = System.getenv(\"LIB\")\ndependencies {\n    implementation(coord)\n}\n".into(),
                    ),
                ],
            )],
        ),
    ]
}

fn make_corpus_of(root: &Path, specs: Vec<(&'static str, &'static str, Vec<Branch>)>) -> Manifest {
    let mut repos = Vec::new();
    for (id, default, branches) in specs {
        let name = id.replace('/', "_");
        let work = root.join("work").join(&name);
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q"]);
        for (branch, files) in &branches {
            git(&work, &["checkout", "-q", "--orphan", branch]);
            let _ = Command::new("git")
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
            for (path, body) in files {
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
        tier: "claimsfix".into(),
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

fn build_index(m: &Manifest, dir: &Path) -> Arc<dyn IndexSnapshot> {
    std::fs::create_dir_all(dir).unwrap();
    SpikeEngine::legacy_d2().index(m, dir).unwrap();
    Arc::new(SpikeSnapshot::open(m, dir, 1).unwrap())
}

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
    let pins = lanternfish_deps::facts::pins::compute(m, &corpus);
    lanternfish_deps::store::write_with(path, &corpus, &resolved, &[], Some(&pins)).unwrap();
    path.to_path_buf()
}

struct Side {
    snap: Arc<dyn IndexSnapshot>,
    graph: PathBuf,
}

struct Fixture {
    full: Side,
    bob: Side,
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let dir = dirs::fixture_dir();
        let m = make_corpus(&dir.join("mirrors"));
        let side = |m: &Manifest, name: &str| Side {
            snap: build_index(m, &dir.join(format!("idx-{name}"))),
            graph: build_graph(m, &dir.join(format!("{name}.db"))),
        };
        Fixture {
            full: side(&m, "full"),
            bob: side(&restrict(&m, bob_sees), "bob"),
        }
    })
}

/// The caller owns the directory until its single test has finished.
fn local_side(
    specs: Vec<(&'static str, &'static str, Vec<Branch>)>,
    graph_name: &str,
) -> (tempfile::TempDir, Side) {
    let dir = tempfile::Builder::new()
        .disable_cleanup(std::env::var_os("LANTERNFISH_KEEP_FIXTURES").is_some())
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let m = make_corpus_of(&dir.path().join("mirrors"), specs);
    let side = Side {
        snap: build_index(&m, &dir.path().join("idx")),
        graph: build_graph(&m, &dir.path().join(graph_name)),
    };
    (dir, side)
}

fn core_with(side: &Side, vis: Arc<dyn Visibility>, arm: Arm, budgets: Budgets) -> Core {
    let deps = arm.has_deps().then(|| DepsDb::open(&side.graph).unwrap());
    Core::with_config(
        Arc::new(StaticSource::new(side.snap.clone())),
        vis,
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(arm, deps).unwrap(),
            budgets,
            ..Default::default()
        },
    )
}

fn open_core(side: &Side) -> Core {
    core_with(
        side,
        Arc::new(AllVisible::new(t0())),
        Arm::Full,
        Budgets::default(),
    )
}

fn bob_core(side: &Side) -> Core {
    let vis = RefSetVisibility::from_rules([("bob", BOB), ("alice", &["h/*"][..])], t0()).unwrap();
    core_with(side, Arc::new(vis), Arm::Full, Budgets::default())
}

fn answer(core: &Core, p: &Principal, args: &Value) -> Value {
    match tools::call(core, p, "verify_claims", args, CancelToken::new()) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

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

fn claim(repo: &str, kind: &str, subject: Value) -> Value {
    json!({"repo": repo, "kind": kind, "subject": subject})
}

fn with_cite(mut c: Value, cite: &str) -> Value {
    c["cite"] = json!(cite);
    c
}

/// The battery: one call per claim (so each answer stands alone), then a
/// few batches.
fn battery() -> Vec<Value> {
    let q = |s: &str| json!({"query": s});
    let dep = |c: &str, via: &str| json!({"coordinate": c, "via": via});
    let singles = vec![
        // contains
        claim("h/app", "contains", q("RetryPolicy")),
        claim("h/app", "contains", q("NoSuchThingAnywhere")),
        claim("h/app", "contains", q("SECRETPHRASE")),
        claim(
            "h/app",
            "contains",
            json!({"query": "Retry", "scope": {"path": "src/**"}}),
        ),
        claim("h/app", "contains", json!({"query": "(", "regex": true})),
        claim("h/hid", "contains", q("RetryPolicy")),
        claim("h/nosuch", "contains", q("RetryPolicy")),
        claim("h/app@other", "contains", q("RetryPolicy")),
        claim("h/app@nosuch", "contains", q("RetryPolicy")),
        claim("h/app@refs/heads/other", "contains", q("RetryPolicy")),
        claim("not a repo id!", "contains", q("RetryPolicy")),
        json!({"repo": "h/app", "kind": "contains"}),
        claim("h/app", "teleports", json!({})),
        // depends_on
        claim("h/app", "depends_on", dep("maven:org.s:starter", "direct")),
        claim("h/app", "depends_on", dep("maven:org.nope:nope", "direct")),
        claim(
            "h/app",
            "depends_on",
            dep("maven:org.other:thing", "direct"),
        ),
        claim(
            "h/app",
            "depends_on",
            dep("maven:org.leaf:leaf", "transitive"),
        ),
        claim("h/app", "depends_on", dep("maven:org.leaf:leaf", "any")),
        claim("h/app", "depends_on", dep("maven:org.h:hidlib", "direct")),
        claim(
            "h/app",
            "depends_on",
            json!({"coordinate": "maven:org.s:starter@[1,2)", "via": "direct"}),
        ),
        claim(
            "h/app",
            "depends_on",
            json!({"coordinate": "maven:org.s:starter", "via": "direct", "exposure": "compile"}),
        ),
        claim(
            "h/starter",
            "depends_on",
            dep("maven:org.leaf:leaf", "transitive"),
        ),
        claim(
            "h/conv",
            "depends_on",
            dep("maven:org.magic:magic", "direct"),
        ),
        claim("h/conv", "depends_on", dep("maven:org.x:y", "direct")),
        claim("h/hid", "depends_on", dep("maven:org.leaf:leaf", "direct")),
        // resolved_version_in_range
        claim(
            "h/app",
            "resolved_version_in_range",
            json!({"coordinate": "maven:org.s:starter", "range": "[1,2)"}),
        ),
        claim(
            "h/app",
            "resolved_version_in_range",
            json!({"coordinate": "maven:org.s:starter", "range": "[2,)"}),
        ),
        claim(
            "h/app",
            "resolved_version_in_range",
            json!({"coordinate": "maven:org.nope:nope", "range": "[1,)"}),
        ),
        // publishes
        claim("h/r", "publishes", json!({"coordinate": "maven:org.r:agg"})),
        claim(
            "h/r",
            "publishes",
            json!({"coordinate": "maven:org.r:nope"}),
        ),
        claim(
            "h/leaf",
            "publishes",
            json!({"coordinate": "maven:org.leaf:nope"}),
        ),
        claim(
            "h/goapp",
            "depends_on",
            dep("go:example.test/acme/lib/retry", "direct"),
        ),
        claim(
            "h/goapp",
            "depends_on",
            dep("go:example.test/acme/libx", "direct"),
        ),
        claim(
            "h/hid",
            "publishes",
            json!({"coordinate": "maven:org.h:hidlib"}),
        ),
        // exposes
        claim(
            "h/r",
            "exposes",
            json!({"publication": "maven:org.r:agg", "dependency": "maven:org.r:impl"}),
        ),
        claim(
            "h/r",
            "exposes",
            json!({"publication": "maven:org.r:impl", "dependency": "maven:org.leaf:leaf", "exposure": "compile"}),
        ),
        claim(
            "h/r",
            "exposes",
            json!({"publication": "maven:org.r:agg", "dependency": "maven:org.leaf:leaf"}),
        ),
        claim(
            "h/r",
            "exposes",
            json!({"publication": "maven:org.r:none", "dependency": "maven:org.leaf:leaf"}),
        ),
        // vendors
        claim(
            "h/app",
            "vendors",
            json!({"source": "h/leaf@main:src/Util.java"}),
        ),
        claim(
            "h/app",
            "vendors",
            json!({"source": "h/hid@main:src/Hid.java"}),
        ),
        claim(
            "h/app",
            "vendors",
            json!({"source": "h/zzz@main:src/Hid.java"}),
        ),
        claim("h/app", "vendors", json!({"snippet": "return 2 * x;"})),
        claim("h/app", "vendors", json!({"snippet": "hiddenpolicy"})),
        claim(
            "h/app",
            "vendors",
            json!({"coordinate": "git-submodule:https://h.invalid/x.git"}),
        ),
        // cites
        with_cite(
            claim("h/app", "depends_on", dep("maven:org.s:starter", "direct")),
            "h/app@main:src/App.java#L4",
        ),
        with_cite(
            claim("h/app", "depends_on", dep("maven:org.s:starter", "direct")),
            "h/app@main:pom.xml",
        ),
        with_cite(
            claim("h/app", "contains", q("RetryPolicy")),
            "h/app@main:src/App.java#L4",
        ),
        with_cite(
            claim("h/app", "contains", q("RetryPolicy")),
            "h/app@main:pom.xml#L1",
        ),
        with_cite(
            claim("h/app", "contains", q("RetryPolicy")),
            "h/hid@main:src/Hid.java#L2",
        ),
        with_cite(
            claim("h/app", "contains", q("RetryPolicy")),
            "h/zzz@main:src/Hid.java#L2",
        ),
        with_cite(
            claim("h/app", "contains", q("RetryPolicy")),
            "h/app@other:src/App.java#L4",
        ),
    ];
    let mut out: Vec<Value> = singles.iter().map(|c| json!({"claims": [c]})).collect();
    // Batches: input order kept, one bad claim fails only itself.
    out.push(json!({"claims": [singles[0], singles[11], singles[5], singles[13]]}));
    out.push(json!({"claims": [singles[6], singles[1]], "response_format": "detailed"}));
    out
}

fn oracle_case(on_a: &Core, on_r: &Core, who: &str) -> Vec<Value> {
    let p = Principal::user(who);
    let calls = battery();
    let a: Vec<Value> = calls.iter().map(|c| answer(on_a, &p, c)).collect();
    let r: Vec<Value> = calls.iter().map(|c| answer(on_r, &p, c)).collect();
    let (na, nr) = (normalize(&a), normalize(&r));
    for (i, (c, (x, y))) in calls.iter().zip(na.iter().zip(&nr)).enumerate() {
        assert_eq!(x, y, "{who}: call {i} {c} differs from the oracle");
    }
    for (c, ans) in calls.iter().zip(&a) {
        let req = c.to_string();
        let body = ans.to_string();
        for t in BOB_TAINT {
            if req.contains(t) {
                continue;
            }
            assert!(!body.contains(t), "{who}: {c} leaks {t:?}:\n{body}");
        }
    }
    a
}

fn result(a: &Value) -> &Value {
    &a["ok"]["results"][0]
}

#[test]
fn bob_sees_nothing_derived_from_hidden_refs() {
    let f = fixture();
    let on_a = bob_core(&f.full);
    let on_r = open_core(&f.bob);
    let answers = oracle_case(&on_a, &on_r, "bob");
    // Golden concise text, snapshot tokens normalized.
    let text: Vec<String> = normalize(&answers)
        .iter()
        .map(|s| {
            let v: Value = serde_json::from_str(s).unwrap();
            v["text"].as_str().unwrap_or_default().to_string()
        })
        .collect();
    let calls = battery();
    let mut g = String::new();
    for (c, t) in calls.iter().zip(&text) {
        g.push_str(&format!("$ {c}\n{t}\n\n"));
    }
    check_golden("verify_claims_concise.txt", &g);
}

#[test]
fn hidden_and_absent_targets_answer_alike() {
    let f = fixture();
    let c = bob_core(&f.full);
    let p = Principal::user("bob");
    let norm = |v: Value| {
        let mut v = v;
        let repo = v["ok"]["results"][0]["repo"].as_str().unwrap().to_string();
        v["ok"]["results"][0]["repo"] = json!("<repo>");
        normalize(&[v])[0].replace(&repo, "<repo>")
    };
    let q = json!({"query": "RetryPolicy"});
    let one = |repo: &str| {
        answer(
            &c,
            &p,
            &json!({"claims": [claim(repo, "contains", q.clone())]}),
        )
    };
    // Hidden repo vs absent repo; hidden ref vs absent ref.
    assert_eq!(norm(one("h/hid")), norm(one("h/nosuch")));
    assert_eq!(norm(one("h/app@other")), norm(one("h/app@nosuch")));
    let r = one("h/hid");
    assert_eq!(result(&r)["reason_code"], json!("unknown_target"));
    assert_eq!(result(&r)["reason"], json!("repo or ref not found"));
    // Cites into hidden vs absent objects.
    let cited = |cite: &str| {
        answer(
            &c,
            &p,
            &json!({"claims": [with_cite(claim("h/app", "contains", q.clone()), cite)]}),
        )
    };
    let a = cited("h/hid@main:src/Hid.java#L2");
    let b = cited("h/zzz@main:src/Hid.java#L2");
    let d = cited("h/app@other:src/App.java#L4");
    assert_eq!(result(&a)["cite_check"], json!("not_found"));
    assert_eq!(normalize(std::slice::from_ref(&a)), normalize(&[b]));
    assert_eq!(normalize(&[a]), normalize(&[d]));
}

/// A cite can name any line that matches, not only the first one.
#[test]
fn a_cite_may_name_a_later_matching_line() {
    let files = vec![("f.txt", "needle\nplain\nneedle\n".to_string())];
    let (_dir, side) = local_side(vec![("h/r", "main", vec![("main", files)])], "g.db");
    let core = open_core(&side);
    for (line, want) in [
        (1, "ok"),
        (2, "not_evidence"),
        (3, "ok"),
        (4, "not_evidence"),
    ] {
        let c = claim("h/r", "contains", json!({"query": "needle"}));
        let c = with_cite(c, &format!("h/r@main:f.txt#L{line}"));
        let a = answer(&core, &Principal::user("alice"), &json!({"claims": [c]}));
        assert_eq!(result(&a)["cite_check"], json!(want), "line {line}: {a}");
    }
}

#[test]
fn verdicts_for_an_unrestricted_principal() {
    let f = fixture();
    let c = open_core(&f.full);
    let p = Principal::user("alice");
    let ask = |cl: Value| {
        let a = answer(&c, &p, &json!({"claims": [cl]}));
        result(&a).clone()
    };
    let code = |cl: Value| {
        let r = ask(cl);
        (
            r["verdict"].as_str().unwrap().to_string(),
            r["reason_code"].as_str().unwrap().to_string(),
        )
    };
    let pair = |v: &str, c: &str| (v.to_string(), c.to_string());
    let q = |s: &str| json!({"query": s});
    let dep = |c: &str, via: &str| json!({"coordinate": c, "via": via});

    // contains: support, complete negative, the oversize negative control.
    let r = ask(claim("h/app", "contains", q("RetryPolicy")));
    assert_eq!(r["verdict"], json!("supported"));
    // D63: a subject's `rev:` is refused, never dropped (the claim's ref is
    // its target's); the same subject without it is supported.
    let r = ask(claim(
        "h/app",
        "contains",
        json!({"query": "rev:other RetryPolicy", "syntax": "zoekt"}),
    ));
    assert_eq!(r["verdict"], json!("unverifiable"), "{r}");
    assert_eq!(r["reason_code"], json!("invalid_claim"), "{r}");
    assert!(
        r.to_string()
            .contains("unsupported_query: rev: is not supported in this query"),
        "{r}"
    );
    // A `rev:` glob without a namespace: the reason does not name a `rev:`
    // that would be refused in turn.
    let r = ask(claim(
        "h/app",
        "contains",
        json!({"query": "rev:release-* RetryPolicy", "syntax": "zoekt"}),
    ));
    assert_eq!(r["reason_code"], json!("invalid_claim"), "{r}");
    assert!(
        r.to_string().contains(
            "invalid_ref: rule: glob_needs_namespace (drop the rev: term; the refs come from \
             this tool's own arguments)"
        ),
        "{r}"
    );
    // R31, and R6's L3 and L4: a subject with a term of a migrated query is
    // refused as search_code refuses it, never searched as text. The
    // reason is one line of at most 160 bytes (`MAX_REASON_BYTES`) and
    // never carries part of a hint: the whole hint when it fits, else the
    // hint without its quoted rewrite, else no hint. The whole reason,
    // exactly.
    let subset =
        |n: &str| format!("invalid claim: unsupported_query: `{n}:` is not in the query subset");
    let long = format!("author:{}", "a".repeat(200));
    let repo_no_rewrite = "invalid claim: unsupported_query: `Repo:` is not a field (field names \
                           are lower-case, so for the field write `repo:`)";
    for (query, reason) in [
        // The commit and context hints do not fit even without the
        // rewrite, for a short, a long and a multi-byte term.
        ("context:global RetryPolicy".to_string(), subset("context")),
        ("author:alice RetryPolicy".to_string(), subset("author")),
        (format!("{long} RetryPolicy"), subset("author")),
        ("author:日本語 RetryPolicy".to_string(), subset("author")),
        ("RetryPolicy -m:oMath".to_string(), subset("m")),
        ("type:commit RetryPolicy".to_string(), subset("type")),
        // The whole hint, rewrite included, at exactly 160 bytes.
        (
            "Repo:x RetryPolicy".to_string(),
            "invalid claim: unsupported_query: `Repo:` is not a field (to search for this text, \
             write `\"Repo:x\"`; field names are lower-case, so for the field write `repo:`)"
                .to_string(),
        ),
        // A longer or a multi-byte term: the hint without the rewrite.
        (
            "Repo:app RetryPolicy".to_string(),
            repo_no_rewrite.to_string(),
        ),
        (
            "Repo:é RetryPolicy".to_string(),
            repo_no_rewrite.to_string(),
        ),
        // R60: one byte, but its rewrite is escaped (`"Repo:\\."`), two
        // bytes over: the rewrite is left out whole, never cut.
        (
            "Repo:. RetryPolicy".to_string(),
            repo_no_rewrite.to_string(),
        ),
        // Backlog R40 (D74): a reserved name in another case. The hint
        // without the rewrite fits; the rewrite is left out whole.
        (
            "Author:alice RetryPolicy".to_string(),
            "invalid claim: unsupported_query: `Author:` is not in the query subset (field \
             names are lower-case, and `author:` is not in the query subset either)"
                .to_string(),
        ),
        (
            "RetryPolicy -Type:file".to_string(),
            "invalid claim: unsupported_query: `Type:` is not in the query subset (field names \
             are lower-case, and `type:` is not in the query subset either)"
                .to_string(),
        ),
        // Too long without the rewrite: no hint (it would have sent the
        // caller to a `rev:` that a subject refuses).
        (
            "Rev:main RetryPolicy".to_string(),
            "invalid claim: unsupported_query: `Rev:` is not a field".to_string(),
        ),
        (
            "repo:^h/[a-z]+$@v1 RetryPolicy".to_string(),
            "invalid claim: unsupported_query: `repo:^h/[a-z]+$@v1` names a revision".to_string(),
        ),
    ] {
        let r = ask(claim(
            "h/app",
            "contains",
            json!({"query": query, "syntax": "zoekt"}),
        ));
        assert_eq!(r["verdict"], json!("unverifiable"), "{query}: {r}");
        assert_eq!(r["reason_code"], json!("invalid_claim"), "{query}: {r}");
        assert!(reason.len() <= 160, "{query}");
        assert_eq!(r["reason"], json!(reason), "{query}: {r}");
    }
    // Backlog R40: every name of both tables in upper case (the longest,
    // `PATTERNTYPE:`, is the worst case), with a value. The reason is at
    // most 160 bytes and never cut: a reserved name's keeps the hint
    // without its rewrite, left out whole.
    let names = lanternfish_server::qs::RESERVED
        .iter()
        .map(|(n, _)| *n)
        .chain(lanternfish_server::qs::field_names());
    for lower in names {
        let upper = lower.to_uppercase();
        if upper == lower {
            continue;
        }
        let query = format!("{upper}:x RetryPolicy");
        let r = ask(claim(
            "h/app",
            "contains",
            json!({"query": query, "syntax": "zoekt"}),
        ));
        assert_eq!(r["reason_code"], json!("invalid_claim"), "{query}: {r}");
        let reason = r["reason"].as_str().unwrap();
        assert!(reason.len() <= 160, "{query}: {reason}");
        assert!(!reason.contains('…'), "{query}: {reason}");
        let rewrite = format!("to search for this text, write `\"{upper}:x\"`; ");
        if lanternfish_server::qs::field_names().any(|f| f == lower) {
            // A field's hint: whole, rewrite included, when it fits (`R:x`,
            // below), else without the rewrite or none (`REV:`); never a
            // part of the rewrite.
            if reason.contains("to search for this text") {
                assert!(reason.contains(&rewrite), "{query}: {reason}");
                assert!(reason.ends_with("`)"), "{query}: {reason}");
            }
            continue;
        }
        // A reserved name's hint never fits with its rewrite.
        assert!(
            !reason.contains("to search for this text"),
            "{query}: {reason}"
        );
        assert!(
            !reason.contains(&format!("\"{upper}:x\"")),
            "{query}: {reason}"
        );
        assert!(
            reason.ends_with(&format!(
                "(field names are lower-case, and `{}:` is not in the query subset either)",
                lower.to_ascii_lowercase()
            )),
            "{query}: {reason}"
        );
    }
    // Two reasons exactly: a field letter (the whole hint fits, rewrite
    // included) and a reserved letter (the hint without its rewrite).
    for (query, reason) in [
        (
            "R:x RetryPolicy",
            "invalid claim: unsupported_query: `R:` is not a field (to search for this text, \
             write `\"R:x\"`; field names are lower-case, so for the field write `r:`)",
        ),
        (
            "M:x RetryPolicy",
            "invalid claim: unsupported_query: `M:` is not in the query subset (field names are \
             lower-case, and `m:` is not in the query subset either)",
        ),
    ] {
        let r = ask(claim(
            "h/app",
            "contains",
            json!({"query": query, "syntax": "zoekt"}),
        ));
        assert_eq!(r["reason"], json!(reason), "{query}: {r}");
    }
    // In quotes the term is text, and so is an R31 name with a second
    // colon: a complete search that finds none.
    for query in ["\"author:alice\"", "message::Kind"] {
        let r = ask(claim(
            "h/starter",
            "contains",
            json!({"query": query, "syntax": "zoekt"}),
        ));
        assert_eq!(r["verdict"], json!("contradicted"), "{query}: {r}");
        assert_eq!(r["reason_code"], json!("no_match_complete"), "{query}: {r}");
    }
    let r = ask(claim(
        "h/app",
        "contains",
        json!({"query": "RetryPolicy", "syntax": "zoekt"}),
    ));
    assert_eq!(r["verdict"], json!("supported"), "{r}");
    assert_eq!(r["evidence"], json!(["h/app@main:src/App.java#L4"]));
    assert_eq!(
        code(claim("h/starter", "contains", q("NoSuchThingAnywhere"))),
        pair("contradicted", "no_match_complete")
    );
    // Any text could sit in h/app's oversize file: no negative there.
    assert_eq!(
        code(claim("h/app", "contains", q("NoSuchThingAnywhere"))),
        pair("unverifiable", "path_only_in_scope")
    );
    let r = ask(claim("h/app", "contains", q("SECRETPHRASE")));
    assert_eq!(r["verdict"], json!("unverifiable"), "{r}");
    assert_eq!(r["reason_code"], json!("path_only_in_scope"));
    // Scoped away from the big file, the negative is complete.
    assert_eq!(
        code(claim(
            "h/app",
            "contains",
            json!({"query": "SECRETPHRASE", "scope": {"path": "src/**"}})
        )),
        pair("contradicted", "no_match_complete")
    );

    // depends_on direct, per (repo, ref): org.other:thing is only on the
    // other branch, so main is a complete negative, and other supports it.
    assert_eq!(
        code(claim(
            "h/app",
            "depends_on",
            dep("maven:org.s:starter", "direct")
        )),
        pair("supported", "edge")
    );
    assert_eq!(
        code(claim(
            "h/app",
            "depends_on",
            dep("maven:org.other:thing", "direct")
        )),
        pair("contradicted", "no_edge_complete")
    );
    // The graph of this fixture covers every ref: the other branch
    // supports it, from its own facts only.
    assert_eq!(
        code(claim(
            "h/app@other",
            "depends_on",
            dep("maven:org.other:thing", "direct")
        )),
        pair("supported", "edge")
    );
    // A convention plugin makes the declarations incomplete: never
    // contradicted.
    assert_eq!(
        code(claim(
            "h/conv",
            "depends_on",
            dep("maven:org.magic:magic", "direct")
        )),
        pair("unverifiable", "model_incomplete")
    );
    // A mention the graph left unmodelled blocks the negative too.
    let r = ask(claim(
        "h/app",
        "depends_on",
        dep("maven:org.zzz:hidlib", "direct"),
    ));
    assert_eq!(r["reason_code"], json!("unmodelled_mention"), "{r}");

    // Transitive: alice's nearest route runs through h/hid (kept); the
    // transitive-21 route through the flattened aggregate is the starter's.
    let r = ask(claim(
        "h/app",
        "depends_on",
        dep("maven:org.leaf:leaf", "transitive"),
    ));
    assert_eq!(r["verdict"], json!("supported"), "{r}");
    let r = ask(claim(
        "h/starter",
        "depends_on",
        dep("maven:org.leaf:leaf", "transitive"),
    ));
    assert_eq!(r["verdict"], json!("unverifiable"), "{r}");
    assert_eq!(r["reason_code"], json!("route_drops"), "{r}");
    assert!(r["reason"].as_str().unwrap().contains("hop 2"), "{r}");
    // Transitive claims are never contradicted.
    assert_ne!(
        ask(claim(
            "h/app",
            "depends_on",
            dep("maven:org.nope:nope", "transitive")
        ))["verdict"],
        json!("contradicted")
    );

    // resolved_version_in_range.
    assert_eq!(
        code(claim(
            "h/app",
            "resolved_version_in_range",
            json!({"coordinate": "maven:org.s:starter", "range": "[1,2)", "include_lock_only": false})
        )),
        pair("supported", "fact_inside")
    );
    // Counting indirect packages, a POM does not say what they are.
    assert_eq!(
        code(claim(
            "h/app",
            "resolved_version_in_range",
            json!({"coordinate": "maven:org.s:starter", "range": "[1,2)"})
        )),
        pair("unverifiable", "model_incomplete")
    );
    assert_eq!(
        code(claim(
            "h/app",
            "resolved_version_in_range",
            json!({"coordinate": "maven:org.s:starter", "range": "[2,)"})
        )),
        pair("contradicted", "fact_outside")
    );
    assert_eq!(
        code(claim(
            "h/app",
            "resolved_version_in_range",
            json!({"coordinate": "maven:org.nope:nope", "range": "[1,)"})
        )),
        pair("unverifiable", "no_fact")
    );

    // publishes / exposes. h/r's groupId is inherited (a convention): no
    // negative there; h/leaf spells its coordinate literally.
    assert_eq!(
        code(claim(
            "h/r",
            "publishes",
            json!({"coordinate": "maven:org.r:agg"})
        )),
        pair("supported", "published")
    );
    assert_eq!(
        code(claim(
            "h/r",
            "publishes",
            json!({"coordinate": "maven:org.r:nope"})
        )),
        pair("unverifiable", "model_incomplete")
    );
    assert_eq!(
        code(claim(
            "h/leaf",
            "publishes",
            json!({"coordinate": "maven:org.leaf:nope"})
        )),
        pair("contradicted", "not_published_complete")
    );
    // A Go package path is served by its module.
    assert_eq!(
        code(claim(
            "h/goapp",
            "depends_on",
            dep("go:example.test/acme/lib/retry", "direct")
        )),
        pair("supported", "edge")
    );
    assert_ne!(
        code(claim(
            "h/goapp",
            "depends_on",
            dep("go:example.test/acme/libx", "direct")
        ))
        .1,
        "edge"
    );
    assert_eq!(
        code(claim(
            "h/r",
            "exposes",
            json!({"publication": "maven:org.r:agg", "dependency": "maven:org.r:impl"})
        )),
        pair("contradicted", "not_exposed")
    );
    assert_eq!(
        code(claim(
            "h/r",
            "exposes",
            json!({"publication": "maven:org.r:impl", "dependency": "maven:org.leaf:leaf", "exposure": "compile"})
        )),
        pair("supported", "exposed")
    );

    // vendors: exact copy; never contradicted.
    let r = ask(claim(
        "h/app",
        "vendors",
        json!({"source": "h/leaf@main:src/Util.java"}),
    ));
    assert_eq!(r["verdict"], json!("supported"), "{r}");
    assert_eq!(r["evidence"], json!(["h/app@main:third_party/Util.java"]));
    assert_eq!(
        code(claim(
            "h/starter",
            "vendors",
            json!({"source": "h/leaf@main:src/Util.java"})
        )),
        pair("unverifiable", "no_copy_found")
    );

    // Cite check: a wrong file gets better_cite; a path-only cite of the
    // declaring file is ok.
    let r = ask(with_cite(
        claim("h/app", "depends_on", dep("maven:org.s:starter", "direct")),
        "h/app@main:src/App.java#L4",
    ));
    assert_eq!(r["verdict"], json!("supported"));
    assert_eq!(r["cite_check"], json!("not_evidence"));
    assert!(
        r["better_cite"]
            .as_str()
            .unwrap()
            .starts_with("h/app@main:pom.xml#L"),
        "{r}"
    );
    let r = ask(with_cite(
        claim("h/app", "depends_on", dep("maven:org.s:starter", "direct")),
        "h/app@main:pom.xml",
    ));
    assert_eq!(r["cite_check"], json!("ok"), "{r}");
    let r = ask(with_cite(
        claim("h/app", "contains", q("RetryPolicy")),
        "h/app@main:src/App.java#L4",
    ));
    assert_eq!(r["cite_check"], json!("ok"), "{r}");
    let r = ask(with_cite(
        claim("h/app", "contains", q("RetryPolicy")),
        "h/app@main:pom.xml#L1",
    ));
    assert_eq!(r["cite_check"], json!("not_evidence"), "{r}");
    assert_eq!(r["better_cite"], json!("h/app@main:src/App.java#L4"));
}

#[test]
fn a_batch_keeps_input_order_and_isolates_bad_claims() {
    let f = fixture();
    let c = open_core(&f.full);
    let p = Principal::user("alice");
    let a = answer(
        &c,
        &p,
        &json!({"claims": [
            {"id": "x", "repo": "h/app", "kind": "contains", "subject": {"query": "RetryPolicy"}},
            {"id": "bad", "repo": "h/app", "kind": "contains"},
            {"repo": "h/starter", "kind": "contains", "subject": {"query": "NoSuchThingAnywhere"}},
        ]}),
    );
    let rs = a["ok"]["results"].as_array().unwrap();
    let ids: Vec<&str> = rs.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["x", "bad", "2"]);
    assert_eq!(rs[1]["reason_code"], json!("invalid_claim"));
    assert_eq!(rs[0]["verdict"], json!("supported"));
    assert_eq!(rs[2]["verdict"], json!("contradicted"));
    assert_eq!(a["ok"]["complete"], json!(true));
    // Argument errors of the call itself.
    let e = answer(&c, &p, &json!({"claims": []}));
    assert_eq!(e["err"]["error"]["code"], json!("invalid_argument"));
    let many: Vec<Value> = (0..26)
        .map(|_| claim("h/app", "contains", json!({"query": "x"})))
        .collect();
    let e = answer(&c, &p, &json!({"claims": many}));
    assert_eq!(e["err"]["error"]["code"], json!("invalid_argument"));
}

/// A budget that runs out mid-batch: the same claims become `budget` on
/// every run, never `contradicted`, and the envelope says so.
/// The shared budget is summed over claims: with the batch cap at exactly
/// the bytes the first claim verifies, the second claim is gated before
/// it runs.
#[test]
fn the_budget_is_shared_across_claims() {
    let f = fixture();
    let budgets = Budgets {
        verify_bytes_batch: APP_JAVA.len() as u64,
        ..Budgets::default()
    };
    let c = core_with(&f.full, Arc::new(AllVisible::new(t0())), Arm::Full, budgets);
    let p = Principal::user("alice");
    let args = json!({"claims": [
        claim("h/app", "contains", json!({"query": "RetryPolicy", "scope": {"path": "src/**"}})),
        claim("h/app", "contains", json!({"query": "class App", "scope": {"path": "src/**"}})),
    ]});
    let a = answer(&c, &p, &args);
    let rs = a["ok"]["results"].as_array().unwrap();
    assert_eq!(rs[0]["verdict"], json!("supported"), "{a}");
    assert_eq!(rs[1]["reason_code"], json!("budget"), "{a}");
    assert_eq!(a["ok"]["complete"], json!(false));
    // Alone, the second claim is supported.
    let b = answer(&c, &p, &json!({"claims": [args["claims"][1]]}));
    assert_eq!(b["ok"]["results"][0]["verdict"], json!("supported"), "{b}");
}

#[test]
fn the_budget_exhausts_deterministically_and_never_negatively() {
    let f = fixture();
    let budgets = Budgets {
        verify_bytes_batch: 1,
        verify_bytes_interactive: 1,
        ..Budgets::default()
    };
    let c = core_with(&f.full, Arc::new(AllVisible::new(t0())), Arm::Full, budgets);
    let p = Principal::user("alice");
    // Every claim's subject has candidates to verify.
    let args = json!({"claims": [
        claim("h/app", "contains", json!({"query": "RetryPolicy;", "scope": {"path": "src/**"}})),
        claim("h/app", "contains", json!({"query": "RetryPolicy"})),
        claim("h/app", "depends_on", json!({"coordinate": "maven:org.zzz:artifactId", "via": "direct"})),
        claim("h/r", "publishes", json!({"coordinate": "maven:org.r:agg"})),
    ]});
    let a = answer(&c, &p, &args);
    let b = answer(&c, &p, &args);
    assert_eq!(normalize(std::slice::from_ref(&a)), normalize(&[b]));
    let rs = a["ok"]["results"].as_array().unwrap();
    for r in &rs[..3] {
        assert_ne!(r["verdict"], json!("contradicted"), "{r}");
    }
    assert_eq!(rs[0]["reason_code"], json!("budget"), "{a}");
    assert_eq!(rs[2]["reason_code"], json!("budget"), "{a}");
    // A claim that needs no content run is still answered.
    assert_eq!(rs[3]["verdict"], json!("supported"));
    assert_eq!(a["ok"]["complete"], json!(false));
    assert_eq!(a["ok"]["truncation_reason"]["kind"], json!("budget"));
    assert!(
        a["ok"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["reason"] == json!("budget"))
    );
}

/// A module whose declarations are not all modelled (a computed
/// coordinate) may build the coordinate at any version: an `any` claim
/// with every visible row outside, or an `all` claim with every visible
/// row inside, is not settled; a definite witness still is.
#[test]
fn in_range_over_rows_waits_for_an_unmodelled_module() {
    let (_dir, side) = local_side(gv_corpus(), "gv.db");
    let c = open_core(&side);
    let p = Principal::user("alice");
    let code = |subject: Value| {
        let a = answer(
            &c,
            &p,
            &json!({"claims": [claim("h/gv", "resolved_version_in_range", subject)]}),
        );
        let r = result(&a).clone();
        (
            r["verdict"].as_str().unwrap().to_string(),
            r["reason_code"].as_str().unwrap().to_string(),
        )
    };
    let pair = |v: &str, c: &str| (v.to_string(), c.to_string());
    let lib = "maven:org.x:lib";
    assert_eq!(
        code(json!({"coordinate": lib, "range": "[2.0,)", "quantifier": "any"})),
        pair("unverifiable", "model_incomplete")
    );
    assert_eq!(
        code(json!({"coordinate": lib, "range": "[1.0,2.0)", "quantifier": "all"})),
        pair("unverifiable", "model_incomplete")
    );
    // Definite witnesses stand.
    assert_eq!(
        code(json!({"coordinate": lib, "range": "[2.0,)", "quantifier": "all"})),
        pair("contradicted", "fact_outside")
    );
    assert_eq!(
        code(json!({"coordinate": lib, "range": "[1.0,2.0)", "quantifier": "any"})),
        pair("supported", "fact_inside")
    );
    // Asked about module a alone, b's gap does not matter.
    assert_eq!(
        code(
            json!({"coordinate": lib, "range": "[1.0,2.0)", "module": "a/build.gradle.kts",
                    "include_lock_only": false})
        ),
        pair("supported", "fact_inside")
    );
    // With no lockfile its indirect packages are not known.
    assert_eq!(
        code(json!({"coordinate": lib, "range": "[1.0,2.0)", "module": "a/build.gradle.kts"})),
        pair("unverifiable", "model_incomplete")
    );
}

/// Gradle builds whose versions have no certain place, and a publisher.
fn minimum_corpus() -> Vec<(&'static str, &'static str, Vec<Branch>)> {
    let script = |deps: &str| {
        format!(
            "plugins {{\n    java\n}}\n\ndependencyLocking {{ lockAllConfigurations() }}\ndependencies {{\n{deps}}}\n"
        )
    };
    let on = |v: &str| script(&format!("    implementation(\"org.x:lib:{v}\")\n"));
    let one = |id, files| (id, "main", vec![("main", files)]);
    vec![
        one(
            "h/lib",
            vec![(
                "pom.xml",
                "<project><groupId>org.x</groupId><artifactId>lib</artifactId><version>1.6</version></project>\n".into(),
            )],
        ),
        one("h/min", vec![("build.gradle.kts", on("1.2.1"))]),
        one("h/strict", vec![("build.gradle.kts", on("1.2.1!!"))]),
        one(
            "h/two",
            vec![
                (
                    "settings.gradle.kts",
                    "rootProject.name = \"two\"\ninclude(\":a\", \":b\")\n".into(),
                ),
                ("a/build.gradle.kts", on("5.0")),
                ("b/build.gradle.kts", on("1.2.1")),
            ],
        ),
        one(
            "h/locked",
            vec![
                ("build.gradle.kts", script("    implementation(\"org.x:top:1.0\")\n")),
                (
                    "gradle.lockfile",
                    "org.x:deep:1.0.0.SP1=compileClasspath,runtimeClasspath\n\
                     org.x:top:1.0=compileClasspath,runtimeClasspath\nempty=\n"
                        .into(),
                ),
            ],
        ),
    ]
}

/// `maybe` settles no claim, neither for nor against it: a declared Gradle
/// version is a minimum, `1.2.1.0.M1` can replace `1.2.1`, and Maven has that
/// in `(,1.2.1)`.
#[test]
fn a_version_that_may_be_in_the_range_settles_no_claim() {
    let (_dir, side) = local_side(minimum_corpus(), "minimum.db");
    // No parser joins a transitive lock row to its fact today: joined here, so
    // that the claims are seen to read what it says.
    let joined = rusqlite::Connection::open(&side.graph)
        .unwrap()
        .execute(
            "UPDATE bf_fact SET dependency_id =
                (SELECT id FROM dependency d WHERE d.name = bf_fact.name AND d.lock_only = 1)
              WHERE name = 'org.x:deep'",
            [],
        )
        .unwrap();
    assert!(joined > 0);
    let c = open_core(&side);
    let p = Principal::user("alice");
    let ask = |repo: &str, kind: &str, subject: Value| {
        let a = answer(&c, &p, &json!({"claims": [claim(repo, kind, subject)]}));
        let r = result(&a).clone();
        let text = |k: &str| r[k].as_str().unwrap_or_default().to_string();
        (text("verdict"), text("reason_code"))
    };
    let built = |repo: &str, range: &str, quantifier: &str| {
        let subject = json!({"coordinate": "maven:org.x:lib", "range": range,
            "quantifier": quantifier, "include_lock_only": false});
        ask(repo, "resolved_version_in_range", subject)
    };
    let pair = |v: &str, c: &str| (v.to_string(), c.to_string());
    let maybe = pair("unverifiable", "fact_maybe");
    let outside = pair("contradicted", "fact_outside");
    for quantifier in ["any", "all"] {
        assert_eq!(
            built("h/min", "(,1.2.1)", quantifier),
            maybe,
            "{quantifier}"
        );
        assert_eq!(
            built("h/min", "[1.2.1,2)", quantifier),
            maybe,
            "{quantifier}"
        );
        assert_eq!(
            built("h/min", "(,1.2.0]", quantifier),
            outside,
            "{quantifier}"
        );
        assert_eq!(
            built("h/strict", "(,1.2.1)", quantifier),
            outside,
            "{quantifier}"
        );
    }
    // One module outside and one that may be inside.
    assert_eq!(built("h/two", "(,1.2.1)", "any"), maybe);
    assert_eq!(built("h/two", "(,1.2.1)", "all"), outside);

    let depends = |repo: &str, coordinate: &str, via: &str| {
        ask(
            repo,
            "depends_on",
            json!({"coordinate": coordinate, "via": via}),
        )
    };
    assert_eq!(
        depends("h/two", "maven:org.x:lib@(,1.2.1)", "direct"),
        maybe
    );
    assert_eq!(
        depends("h/min", "maven:org.x:lib@(,1.2.1)", "direct"),
        maybe
    );
    // The two orders disagree on the locked `1.0.0.SP1`.
    assert_eq!(
        depends("h/locked", "maven:org.x:deep@(,2.0.0]", "any"),
        pair("supported", "path")
    );
    assert_eq!(
        depends("h/locked", "maven:org.x:deep@(,1.0.0]", "any"),
        pair("unverifiable", "route_unchecked")
    );

    // The same through the tools of the graph.
    let tool = |name: &str, args: Value| match tools::call(&c, &p, name, &args, CancelToken::new())
    {
        Ok(o) => o.structured["results"].clone(),
        Err(e) => panic!("{}", e.to_json()),
    };
    let lib = "maven:org.x:lib";
    let got = tool(
        "lf_deps_resolved_versions",
        json!({"coordinate": lib, "range": "(,1.2.1)"}),
    );
    let bucket = |repo: &str| {
        let rows = got["results"].as_array().unwrap();
        let row = rows.iter().find(|r| r["repo"] == json!(repo)).unwrap();
        row["bucket"].as_str().unwrap().to_string()
    };
    assert_eq!(
        (bucket("h/min"), bucket("h/strict")),
        ("maybe".into(), "outside".into())
    );
    let got = tool("lf_deps_dependents", json!({"coordinate": lib}));
    let compat = |repo: &str| {
        let rows = got["results"].as_array().unwrap();
        let row = rows.iter().find(|r| r["repo"] == json!(repo)).unwrap();
        row["compat"].as_str().unwrap().to_string()
    };
    assert_eq!(
        (compat("h/min"), compat("h/strict")),
        ("satisfies".into(), "outside".into())
    );
}

/// `vendors` claims run `where_else`, whose reads are charged to the call's
/// shared budget like any content run: with the batch cap at exactly the
/// bytes the first claim verifies, the second is gated before it runs.
#[test]
fn vendors_claims_share_the_budget() {
    let f = fixture();
    let budgets = Budgets {
        verify_bytes_batch: APP_JAVA.len() as u64,
        ..Budgets::default()
    };
    let c = core_with(&f.full, Arc::new(AllVisible::new(t0())), Arm::Full, budgets);
    let p = Principal::user("alice");
    let args = json!({"claims": [
        claim("h/app", "vendors", json!({"snippet": "RetryPolicy policy;"})),
        claim("h/app", "vendors", json!({"snippet": "class App {"})),
    ]});
    let a = answer(&c, &p, &args);
    let rs = a["ok"]["results"].as_array().unwrap();
    assert_eq!(rs[0]["verdict"], json!("supported"), "{a}");
    assert_eq!(rs[1]["reason_code"], json!("budget"), "{a}");
    assert_eq!(a["ok"]["complete"], json!(false));
    // Alone, the second claim is supported.
    let b = answer(&c, &p, &json!({"claims": [args["claims"][1]]}));
    assert_eq!(b["ok"]["results"][0]["verdict"], json!("supported"), "{b}");
}

// ===================================================================
// perm_stale (lane/e2e x lane/agent-tools merge)
// ===================================================================

/// `inner`'s view with a host-level `perm_stale` disclosure.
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

#[test]
fn perm_stale_graph_negatives_are_unverifiable() {
    let f = fixture();
    let vis = RefSetVisibility::from_rules([("bob", BOB)], t0()).unwrap();
    let sound = core_with(&f.full, Arc::new(vis), Arm::Full, Budgets::default());
    let vis = RefSetVisibility::from_rules([("bob", BOB)], t0()).unwrap();
    let stale = core_with(
        &f.full,
        Arc::new(StaleVis(Arc::new(vis))),
        Arm::Full,
        Budgets::default(),
    );
    let p = Principal::user("bob");
    let ask = |c: &Core, cl: Value| {
        let a = answer(c, &p, &json!({"claims": [cl]}));
        (a["ok"]["complete"].clone(), result(&a).clone())
    };
    // org.other:thing is declared only on h/app@other, hidden from bob; the
    // others are graph negatives over h/app@main and h/leaf@main.
    let negatives = [
        claim(
            "h/app",
            "depends_on",
            json!({"coordinate": "maven:org.other:thing", "via": "direct"}),
        ),
        claim(
            "h/app",
            "resolved_version_in_range",
            json!({"coordinate": "maven:org.s:starter", "range": "[2,)"}),
        ),
        claim(
            "h/leaf",
            "publishes",
            json!({"coordinate": "maven:org.leaf:nope"}),
        ),
    ];
    for cl in negatives {
        let (_, r) = ask(&sound, cl.clone());
        assert_eq!(r["verdict"], json!("contradicted"), "control: {r}");
        let (complete, r) = ask(&stale, cl);
        assert_eq!(complete, json!(false), "{r}");
        assert_eq!(r["verdict"], json!("unverifiable"), "{r}");
        assert_eq!(r["reason_code"], json!("perm_stale"), "{r}");
        let s = r.to_string();
        for t in BOB_TAINT {
            assert!(!s.contains(t), "{t} in {s}");
        }
    }
    // A content negative over the one claimed (visible) ref stays definite:
    // an under-grant hides refs, never part of a visible ref.
    let (_, r) = ask(
        &stale,
        claim(
            "h/leaf",
            "contains",
            json!({"query": "NoSuchThingAnywhere"}),
        ),
    );
    assert_eq!(r["verdict"], json!("contradicted"), "{r}");
    assert_eq!(r["reason_code"], json!("no_match_complete"), "{r}");
}

/// `inner`'s view with the quick start's `setup_skipped` disclosure
/// (R175), and with `perm_stale` as well when `stale`.
#[derive(Debug)]
struct SetupSkippedVis(Arc<dyn Visibility>, bool);

impl Visibility for SetupSkippedVis {
    fn view(
        &self,
        p: &Principal,
        snap: &dyn IndexSnapshot,
    ) -> anyhow::Result<lanternfish_server::visibility::VisibleView> {
        let v = if self.1 {
            StaleVis(self.0.clone()).view(p, snap)?
        } else {
            self.0.view(p, snap)?
        };
        Ok(v.with_setup_skipped(2))
    }
}

/// R175 (review M1): under `setup_skipped` a graph negative is
/// `unverifiable` with that reason (a repository may be missing from the
/// view), `perm_stale` wins when both apply, and a content negative over
/// the claimed ref stays definite.
#[test]
fn setup_skipped_graph_negatives_are_unverifiable() {
    let f = fixture();
    let cores = [false, true].map(|stale| {
        let vis = RefSetVisibility::from_rules([("bob", BOB)], t0()).unwrap();
        core_with(
            &f.full,
            Arc::new(SetupSkippedVis(Arc::new(vis), stale)),
            Arm::Full,
            Budgets::default(),
        )
    });
    let p = Principal::user("bob");
    let ask = |c: &Core, cl: Value| {
        let a = answer(c, &p, &json!({"claims": [cl]}));
        (a["ok"]["complete"].clone(), result(&a).clone())
    };
    let negative = claim(
        "h/app",
        "resolved_version_in_range",
        json!({"coordinate": "maven:org.s:starter", "range": "[2,)"}),
    );
    for (c, code) in cores.iter().zip(["setup_skipped", "perm_stale"]) {
        let (complete, r) = ask(c, negative.clone());
        assert_eq!(complete, json!(false), "{r}");
        assert_eq!(r["verdict"], json!("unverifiable"), "{r}");
        assert_eq!(r["reason_code"], json!(code), "{r}");
    }
    let (_, r) = ask(
        &cores[0],
        claim(
            "h/leaf",
            "contains",
            json!({"query": "NoSuchThingAnywhere"}),
        ),
    );
    assert_eq!(r["verdict"], json!("contradicted"), "{r}");
    assert_eq!(r["reason_code"], json!("no_match_complete"), "{r}");
}

// ===================================================================
// index lag (index-lag port A5, review item 4)
// ===================================================================

/// `inner`'s view with the given served refs `(repo, ref)` behind the
/// store (index-lag port A5).
#[derive(Debug)]
struct LagVis(Arc<dyn Visibility>, Vec<(&'static str, &'static str)>);

impl Visibility for LagVis {
    fn view(
        &self,
        p: &Principal,
        snap: &dyn IndexSnapshot,
    ) -> anyhow::Result<lanternfish_server::visibility::VisibleView> {
        let mut pv = lanternfish_server::visibility::PendingView::default();
        for (repo, rf) in &self.1 {
            pv.stale_refs
                .entry((*repo).to_string())
                .or_default()
                .insert((*rf).to_string());
        }
        Ok(self.0.view(p, snap)?.with_pending(snap, pv))
    }
}

/// A `contradicted` is guarded only by lag in what it rests on: the
/// claimed ref and the repos its evidence cites. Lag in an unrelated repo
/// leaves it definite (review item 4: before, any lag anywhere in the view
/// turned every graph negative into `unverifiable`).
#[test]
fn index_lag_guards_only_what_a_negative_rests_on() {
    let f = fixture();
    let p = Principal::user("bob");
    let lagging = |lag: Vec<(&'static str, &'static str)>| {
        let vis = RefSetVisibility::from_rules([("bob", BOB)], t0()).unwrap();
        core_with(
            &f.full,
            Arc::new(LagVis(Arc::new(vis), lag)),
            Arm::Full,
            Budgets::default(),
        )
    };
    let ask = |c: &Core, cl: &Value| {
        let a = answer(c, &p, &json!({"claims": [cl]}));
        result(&a).clone()
    };
    let app_negatives = [
        claim(
            "h/app",
            "depends_on",
            json!({"coordinate": "maven:org.other:thing", "via": "direct"}),
        ),
        claim(
            "h/app",
            "resolved_version_in_range",
            json!({"coordinate": "maven:org.s:starter", "range": "[2,)"}),
        ),
    ];
    let leaf_negative = claim(
        "h/leaf",
        "publishes",
        json!({"coordinate": "maven:org.leaf:nope"}),
    );
    // Lag in a repo none of them rests on: every negative stays definite.
    let unrelated = lagging(vec![("h/r", "refs/heads/main")]);
    for cl in app_negatives.iter().chain([&leaf_negative]) {
        let r = ask(&unrelated, cl);
        assert_eq!(r["verdict"], json!("contradicted"), "{r}");
    }
    // Lag on the claimed ref: its negatives are not definite; the other
    // repo's stays.
    let app = lagging(vec![("h/app", "refs/heads/main")]);
    for cl in &app_negatives {
        let r = ask(&app, cl);
        assert_eq!(r["verdict"], json!("unverifiable"), "{r}");
        assert_eq!(r["reason_code"], json!("index_stale"), "{r}");
    }
    assert_eq!(ask(&app, &leaf_negative)["verdict"], json!("contradicted"));
    let leaf = lagging(vec![("h/leaf", "refs/heads/main")]);
    assert_eq!(
        ask(&leaf, &leaf_negative)["reason_code"],
        json!("index_stale")
    );
    // A repo the evidence cites (other than the claimed one) blocks it
    // too.
    let sound = lagging(vec![]);
    for cl in &app_negatives {
        let r = ask(&sound, cl);
        assert_eq!(r["verdict"], json!("contradicted"), "control: {r}");
        let cited: Vec<String> = r["evidence"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c.as_str()?.split_once('@').map(|(x, _)| x.to_string()))
            .filter(|x| x != "h/app")
            .collect();
        for repo in cited {
            let repo: &'static str = Box::leak(repo.into_boxed_str());
            let r = ask(&lagging(vec![(repo, "refs/heads/main")]), cl);
            assert_eq!(r["reason_code"], json!("index_stale"), "{repo}: {r}");
        }
    }
}

/// A Maven child whose dependency version comes from a property of a
/// parent POM published by another repo of the corpus.
fn parent_corpus() -> Vec<(&'static str, &'static str, Vec<Branch>)> {
    vec![
        (
            "h/parent",
            "main",
            vec![(
                "main",
                vec![(
                    "pom.xml",
                    "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>org.p</groupId>\n  <artifactId>parent</artifactId>\n  <version>1</version>\n  <packaging>pom</packaging>\n  <properties>\n    <lib.version>1.0</lib.version>\n  </properties>\n</project>\n".into(),
                )],
            )],
        ),
        (
            "h/child",
            "main",
            vec![(
                "main",
                vec![(
                    "pom.xml",
                    "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <parent>\n    <groupId>org.p</groupId>\n    <artifactId>parent</artifactId>\n    <version>1</version>\n  </parent>\n  <artifactId>child</artifactId>\n  <dependencies>\n    <dependency>\n      <groupId>org.x</groupId>\n      <artifactId>lib</artifactId>\n      <version>${lib.version}</version>\n    </dependency>\n  </dependencies>\n</project>\n".into(),
                )],
            )],
        ),
        (
            "h/other",
            "main",
            vec![("main", vec![("README.md", "other\n".into())])],
        ),
    ]
}

/// Review item 4's cited-repo branch: a `contradicted` whose evidence
/// cites another repo (the parent POM supplying the version) is
/// `unverifiable/index_stale` when that repo lags, and stays definite
/// when an unrelated repo lags.
#[test]
fn a_negative_resting_on_another_repos_line_is_guarded_by_its_lag() {
    let (_dir, side) = local_side(parent_corpus(), "parent.db");
    let p = Principal::user("alice");
    let cl = claim(
        "h/child",
        "resolved_version_in_range",
        json!({"coordinate": "maven:org.x:lib", "range": "[2,)"}),
    );
    let ask = |lag: Vec<(&'static str, &'static str)>| {
        let c = core_with(
            &side,
            Arc::new(LagVis(Arc::new(AllVisible::new(t0())), lag)),
            Arm::Full,
            Budgets::default(),
        );
        result(&answer(&c, &p, &json!({"claims": [cl]}))).clone()
    };
    let sound = ask(vec![]);
    assert_eq!(sound["verdict"], json!("contradicted"), "{sound}");
    let cites: Vec<&str> = sound["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c.as_str())
        .collect();
    assert!(
        cites.iter().any(|c| c.starts_with("h/parent@")),
        "the fixture must cite the parent repo: {sound}"
    );
    let r = ask(vec![("h/other", "refs/heads/main")]);
    assert_eq!(r["verdict"], json!("contradicted"), "unrelated lag: {r}");
    let r = ask(vec![("h/parent", "refs/heads/main")]);
    assert_eq!(r["verdict"], json!("unverifiable"), "{r}");
    assert_eq!(r["reason_code"], json!("index_stale"), "{r}");
}

/// `ref_stale` on a ref.
#[derive(Debug)]
struct RefStaleVis(Arc<dyn Visibility>, &'static str, &'static str);

impl Visibility for RefStaleVis {
    fn view(
        &self,
        p: &Principal,
        snap: &dyn IndexSnapshot,
    ) -> anyhow::Result<lanternfish_server::visibility::VisibleView> {
        let mut pv = lanternfish_server::visibility::PendingView {
            lag_bound_s: 30,
            ..Default::default()
        };
        pv.ref_stale
            .entry(self.1.to_string())
            .or_default()
            .insert(self.2.to_string(), 400);
        Ok(self.0.view(p, snap)?.with_pending(snap, pv))
    }
}

/// Second leak review: an answer that cites a repo it never resolved (a
/// parent POM in another repo) carries that repo's `ref_stale`: the
/// scope widens to every repo the answer names. Before, the scope was
/// the claimed repo only, and the answer was complete.
#[test]
fn an_answer_citing_another_repo_carries_its_shortfall() {
    let (_dir, side) = local_side(parent_corpus(), "parent.db");
    let p = Principal::user("alice");
    let cl = claim(
        "h/child",
        "resolved_version_in_range",
        json!({"coordinate": "maven:org.x:lib", "range": "[2,)"}),
    );
    let ask = |repo: &'static str| {
        let c = core_with(
            &side,
            Arc::new(RefStaleVis(
                Arc::new(AllVisible::new(t0())),
                repo,
                "refs/heads/main",
            )),
            Arm::Full,
            Budgets::default(),
        );
        answer(&c, &p, &json!({"claims": [cl]}))["ok"].clone()
    };
    // A tool over a repo that records no ref of it (a graph read of the
    // repo's default): every ref of that repo is in scope.
    let c = core_with(
        &side,
        Arc::new(RefStaleVis(
            Arc::new(AllVisible::new(t0())),
            "h/parent",
            "refs/heads/main",
        )),
        Arm::Full,
        Budgets::default(),
    );
    let o = match tools::call(
        &c,
        &p,
        "lf_deps_publishes",
        &json!({"repo": "h/parent"}),
        CancelToken::new(),
    ) {
        Ok(o) => o.structured,
        Err(e) => panic!("{}", e.to_json()),
    };
    assert_eq!(o["complete"], json!(false), "lf_deps_publishes: {o}");
    let other = ask("h/other");
    assert_eq!(other["complete"], json!(true), "unrelated repo: {other}");
    let parent = ask("h/parent");
    assert_eq!(parent["complete"], json!(false), "{parent}");
    assert!(
        parent["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["reason"] == "ref_stale" && s["scope"]["repo"] == "h/parent"),
        "{parent}"
    );
}

/// Second leak review, LOW b: the graph tools that span repos
/// (dependencies, publishes, impact) see the whole view's shortfalls,
/// a lagging repo they do not name included.
#[test]
fn graph_tools_spanning_repos_see_the_whole_view() {
    let (_dir, side) = local_side(parent_corpus(), "parent.db");
    let p = Principal::user("alice");
    let c = core_with(
        &side,
        Arc::new(RefStaleVis(
            Arc::new(AllVisible::new(t0())),
            "h/other",
            "refs/heads/main",
        )),
        Arm::Full,
        Budgets::default(),
    );
    for tool in [
        "lf_deps_dependencies",
        "lf_deps_publishes",
        "lf_deps_impact",
    ] {
        let o = match tools::call(
            &c,
            &p,
            tool,
            &json!({"repo": "h/parent"}),
            CancelToken::new(),
        ) {
            Ok(o) => o.structured,
            Err(e) => panic!("{tool}: {}", e.to_json()),
        };
        assert_eq!(o["complete"], json!(false), "{tool}: {o}");
    }
    // Control: a target-scoped tool does not.
    let o = tools::call(
        &c,
        &p,
        "read_file",
        &json!({"repo": "h/parent", "path": "pom.xml"}),
        CancelToken::new(),
    )
    .unwrap()
    .structured;
    assert_eq!(o["complete"], json!(true), "read_file: {o}");
}

/// R122 (absence audit A2): a file indexed as `binary` (a NUL in its first
/// bytes: UTF-16 text, some logs and exports) could hold the text, so no
/// `contradicted` is asserted over it; scoped away from it, the negative
/// is complete. Its own corpus (the shared one feeds frozen golden text).
#[test]
fn a_binary_file_blocks_a_contains_negative() {
    let specs = vec![(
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
    let (_dir, side) = local_side(specs, "bin.db");
    let c = open_core(&side);
    let p = Principal::user("alice");
    let code = |subject: Value| {
        let a = answer(
            &c,
            &p,
            &json!({"claims": [claim("h/bin", "contains", subject)]}),
        );
        let r = result(&a).clone();
        (
            r["verdict"].as_str().unwrap().to_string(),
            r["reason_code"].as_str().unwrap().to_string(),
        )
    };
    let pair = |v: &str, c: &str| (v.to_string(), c.to_string());
    for query in ["BINMARK_ONE", "NoSuchThingAnywhere"] {
        assert_eq!(
            code(json!({"query": query})),
            pair("unverifiable", "path_only_in_scope"),
            "{query}"
        );
    }
    assert_eq!(
        code(json!({"query": "BINMARK_ONE", "scope": {"path": "src/**"}})),
        pair("contradicted", "no_match_complete")
    );
}

/// The response cap can turn every budget claim into a `cap` one: the
/// answer still names the budget; one that no budget cut does not.
#[test]
fn a_cap_over_every_budget_claim_still_names_the_budget() {
    let f = fixture();
    let mut c = claim("h/app", "contains", json!({"query": "RetryPolicy;"}));
    c["id"] = json!("i".repeat(100 << 10));
    let args = json!({"claims": [c]});
    for (verify_bytes_batch, also) in [(1, Some(json!(["budget"]))), (1 << 30, None)] {
        let budgets = Budgets {
            verify_bytes_batch,
            ..Budgets::default()
        };
        let core = core_with(&f.full, Arc::new(AllVisible::new(t0())), Arm::Full, budgets);
        let a = answer(&core, &Principal::user("alice"), &args);
        let e = &a["ok"];
        assert_eq!(e["results"][0]["reason_code"], "cap", "{e:.400}");
        let t = &e["truncation_reason"];
        assert_eq!(t["kind"], "cap", "{t}");
        assert_eq!(t.get("also"), also.as_ref(), "{t}");
    }
}

/// Claims cut by the budget, of which the response cap then cuts the last
/// one only: the answer names both, the budget first.
#[test]
fn a_cap_beside_a_budget_claim_is_named_too() {
    let f = fixture();
    let budgets = Budgets {
        verify_bytes_batch: 1,
        ..Budgets::default()
    };
    let core = core_with(&f.full, Arc::new(AllVisible::new(t0())), Arm::Full, budgets);
    let ask = |id_bytes: usize| {
        let claims: Vec<Value> = (0..3)
            .map(|i| {
                let mut c = claim("h/app", "contains", json!({"query": "RetryPolicy;"}));
                c["id"] = json!(if i == 0 {
                    "i".repeat(id_bytes)
                } else {
                    i.to_string()
                });
                c
            })
            .collect();
        let args = json!({"claims": claims, "response_format": "detailed"});
        answer(&core, &Principal::user("alice"), &args)["ok"].clone()
    };
    let codes = |e: &Value| -> Vec<String> {
        let rows = e["results"].as_array().unwrap();
        rows.iter()
            .map(|r| r["reason_code"].as_str().unwrap().to_owned())
            .collect()
    };
    // The longest id with which the results are still whole.
    let short = ask(1);
    let size = serde_json::to_vec(&short["results"]).unwrap().len();
    let most = 1 + MAX_STRUCTURED_BYTES - size;
    let whole = ask(most);
    assert_eq!(codes(&whole)[1..], ["budget", "budget"]);
    assert_eq!(whole["truncation_reason"]["kind"], "budget");
    assert_eq!(whole["truncation_reason"].get("also"), None);
    let cut = ask(most + 1);
    assert_eq!(codes(&cut)[1..], ["budget", "cap"]);
    assert_eq!(cut["truncation_reason"]["kind"], "budget");
    assert_eq!(cut["truncation_reason"]["also"], json!(["cap"]));
    assert_eq!(cut["complete"], false);
}
