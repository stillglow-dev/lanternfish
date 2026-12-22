//! The `lf_nav_*` tools on a small real index (docs/design/nav.md §7, §9.4;
//! fixture-verified only).
//!
//! - **Toolset.** The default arm with nav off is the frozen golden (also
//!   checked by `tools_list.rs`); default plus nav has its own golden; the
//!   non-frozen arms without a db accept nav; `--backend` with `--nav` is
//!   refused at startup.
//! - **Labels.** Each role and reason on a fixture with Go, Markdown, a
//!   parse error and path-only files; the per-tool order; counts over the
//!   uncut set under `roles` and `limit`.
//! - **Path-only disclosure** is exactly `search_code`'s, with and without
//!   a `path` argument.
//! - **Graph scopes** are refused with the fixed text on a server without a
//!   graph, whatever the other arguments.
//! - **Nav unavailable** (an index built without nav) answers every row at
//!   the search tier.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/golden.rs"]
mod golden;
#[path = "support/non_utf8.rs"]
mod non_utf8;

use std::path::Path;
use std::sync::{Arc, OnceLock};

use corpus::{RepoSpec, make_corpus};
use golden::{check_golden, tools_text};
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::{Budgets, CancelToken, Stop};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::nav::{GRAPH_ARGS, NAV_TOOL_NAMES, NO_GRAPH, OCCURRENCES_HINT};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{ARMS, Arm, Toolset};
use lanternfish_server::visibility::AllVisible;
use serde_json::{Value, json};

const CONFIG_GO: &str = "package config

// parseConfig reads the file.
func parseConfig(path string) error {
\tmsg := \"parseConfig failed\"
\treturn parseConfig2(path, msg)
}

func run() { _ = parseConfig(\"x\") }
";

fn specs() -> Vec<RepoSpec> {
    let mut huge = "x".repeat((1 << 20) + 16);
    huge.push_str("\nfunc parseConfig() {}\n");
    vec![(
        "h/acme/api",
        "main",
        vec![
            (
                "main",
                vec![
                    ("src/config.go", CONFIG_GO.into()),
                    ("docs/setup.md", "Call parseConfig first.\n".into()),
                    (
                        "src/broken.go",
                        "package x\n\nfunc ( { parseConfig ) ]]] {{\n".into(),
                    ),
                    ("big/huge.go", huge),
                    ("bin/blob.bin", "\0\0func parseConfig\0\0".into()),
                    (
                        "src/lib.rs",
                        "mod a { pub fn b() {} }\nfn main() { a::b(); }\n".into(),
                    ),
                ],
            ),
            (
                "dev",
                vec![("src/config.go", CONFIG_GO.replace("run()", "runDev()"))],
            ),
        ],
    )]
}

struct Fx {
    _dir: tempfile::TempDir,
    manifest: Manifest,
    nav: Arc<dyn IndexSnapshot>,
    plain: Arc<dyn IndexSnapshot>,
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = make_corpus(&dir.path().join("mirrors"), "nav", specs());
        let nb = NavBuild::in_process();
        let scheme = nb.scheme();
        let nav_dir = dir.path().join("idx-nav");
        std::fs::create_dir_all(&nav_dir).unwrap();
        SpikeEngine::legacy_d2()
            .with_nav(nb)
            .index(&m, &nav_dir)
            .unwrap();
        let nav = SpikeSnapshot::open(&m, &nav_dir, 1)
            .unwrap()
            .with_nav(scheme)
            .unwrap();
        assert!(nav.nav_available(), "the nav build is nav-available");
        let plain_dir = dir.path().join("idx-plain");
        std::fs::create_dir_all(&plain_dir).unwrap();
        SpikeEngine::legacy_d2().index(&m, &plain_dir).unwrap();
        // Served with nav, but built without: unavailable.
        let plain = SpikeSnapshot::open(&m, &plain_dir, 1)
            .unwrap()
            .with_nav(scheme)
            .unwrap();
        assert!(!plain.nav_available());
        Fx {
            _dir: dir,
            manifest: m,
            nav: Arc::new(nav),
            plain: Arc::new(plain),
        }
    })
}

fn core_of(snap: &Arc<dyn IndexSnapshot>, toolset: Toolset) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        Arc::new(AllVisible::new(ManualClock::fixed().now())),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset,
            ..Default::default()
        },
    )
}

fn nav_core(snap: &Arc<dyn IndexSnapshot>) -> Core {
    core_of(
        snap,
        Toolset::new(Arm::Default, None)
            .unwrap()
            .with_nav(true)
            .unwrap(),
    )
}

fn call(core: &Core, tool: &str, args: &Value) -> Value {
    match tools::call(
        core,
        &Principal::user("alice"),
        tool,
        args,
        CancelToken::new(),
    ) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

fn rows(v: &Value) -> &Vec<Value> {
    v["ok"]["results"]["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
}

// ------------------------------------------------------------------ toolset

#[test]
fn default_with_nav_off_is_the_frozen_set_and_with_nav_its_own_golden() {
    let off = Toolset::new(Arm::Default, None).unwrap();
    let off2 = off.clone().with_nav(false).unwrap();
    check_golden(
        "tools_list.json",
        &tools_text(&Value::Array(off2.definitions())),
    );
    check_golden("instructions.txt", &off2.instructions());
    assert_eq!(off2.instructions(), tools::INSTRUCTIONS);
    let on = off.with_nav(true).unwrap();
    check_golden(
        "tools_list_default_nav.json",
        &tools_text(&Value::Array(on.definitions())),
    );
    check_golden("instructions_default_nav.txt", &on.instructions());
    let names = on.names();
    // The two nav tools, then the outline (default arm only, D47 item 1).
    assert_eq!(
        &names[names.len() - 3..names.len() - 1],
        &NAV_TOOL_NAMES[..]
    );
    assert_eq!(names.last(), Some(&lanternfish_server::nav::OUTLINE));
    // Through a core: served tools are the toolset's.
    let h = lanternfish_server::http::McpHandler::new(Arc::new(nav_core(&fx().nav)));
    let listed = serde_json::to_value(h.served_tools()).unwrap();
    check_golden("tools_list_default_nav.json", &tools_text(&listed));
}

#[test]
fn arms_without_a_db_take_nav_and_frozen_arms_refuse_it() {
    for arm in ARMS {
        let Ok(t) = Toolset::new(arm, None) else {
            // The deps arms need a db (nav_deps.rs covers them).
            assert!(arm.has_deps(), "{arm}");
            continue;
        };
        // `search_ranked1` (ranking §8.6) and `search1` (R62) are frozen
        // evaluation surfaces too: they refuse nav like the frozen deps
        // arms.
        assert_eq!(t.with_nav(true).is_ok(), !arm.is_frozen(), "{arm}");
    }
}

#[test]
fn backend_with_nav_is_refused_at_startup() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    for backend in ["rg", "zoekt"] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-server"))
            .args(["serve", "--listen", "127.0.0.1:0", "--index"])
            .arg(dir.path())
            .arg("--tokens")
            .arg(dir.path().join("tokens.json"))
            .args(["--backend", backend, "--arm", "search", "--nav"])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{backend}: accepted");
        assert!(
            err.contains("--nav needs --backend lanternfish"),
            "{backend}: {err}"
        );
    }
}

// ------------------------------------------------------------------- labels

#[test]
fn roles_reasons_and_order() {
    let c = nav_core(&fx().nav);
    let d = call(
        &c,
        "lf_nav_definitions",
        &json!({"symbol": "parseConfig", "repo": "h/acme/api", "response_format": "detailed"}),
    );
    let r = &d["ok"]["results"];
    assert_eq!(r["nav"], "available", "{d}");
    assert_eq!(r["tiers_ran"], json!(["syntactic", "search"]));
    let got: Vec<(String, u64, String, Value)> = rows(&d)
        .iter()
        .map(|x| {
            (
                x["path"].as_str().unwrap().to_string(),
                x["line"].as_u64().unwrap(),
                x["role"].as_str().unwrap().to_string(),
                x.get("kind")
                    .or(x.get("reason"))
                    .cloned()
                    .unwrap_or(Value::Null),
            )
        })
        .collect();
    let row = |p: &str, l: u64, role: &str, k: Value| (p.to_string(), l, role.to_string(), k);
    assert_eq!(
        got,
        vec![
            row("src/config.go", 4, "definition", json!("function")),
            row(
                "docs/setup.md",
                1,
                "unparsed",
                json!("unsupported_language")
            ),
            row("src/broken.go", 3, "unparsed", json!("parse_error_region")),
            row("src/config.go", 9, "code", Value::Null),
            row("src/config.go", 5, "string", Value::Null),
            row("src/config.go", 3, "comment", Value::Null),
        ],
        "{d}"
    );
    // parseConfig2 is not a word-bounded occurrence; columns are bytes.
    let def = &rows(&d)[0];
    assert_eq!(
        (def["col_start"].as_u64(), def["col_end"].as_u64()),
        (Some(5), Some(16))
    );
    assert_eq!(def["tier"], "syntactic");
    assert_eq!(rows(&d)[1]["tier"], "search");
    let counts = &r["counts"];
    assert_eq!(counts["rows"], 6);
    assert_eq!(
        counts["by_role"],
        json!({"code": 1, "comment": 1, "definition": 1, "string": 1, "unparsed": 2})
    );
    assert_eq!(counts["by_tier"], json!({"search": 4, "syntactic": 2}));
    assert_eq!(
        r["coverage"],
        json!({"files": 3, "files_syntactic": 1,
               "files_search": {"parse_error_region": 1, "unsupported_language": 1}})
    );
    assert_eq!(d["ok"]["complete"], true);
    assert_eq!(d["ok"]["order"], "nav_role");

    // References: code first, then unparsed, string, comment, definition.
    let rf = call(
        &c,
        "lf_nav_references",
        &json!({"symbol": "parseConfig", "repo": "h/acme/api"}),
    );
    let roles: Vec<&str> = rows(&rf)
        .iter()
        .map(|x| x["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        [
            "code",
            "unparsed",
            "unparsed",
            "string",
            "comment",
            "definition"
        ]
    );
    // The concise text carries one line per row after two header lines.
    let text = rf["text"].as_str().unwrap();
    assert!(
        text.starts_with("6 occurrences of parseConfig (code 1, comment 1, definition 1, string 1, unparsed 2; nav available)"),
        "{text}"
    );
    assert!(
        text.contains("h/acme/api@main:src/config.go:9:18 [syntactic code] func run()"),
        "{text}"
    );

    // A symbol ending in a non-identifier byte, in Rust.
    let ab = call(&c, "lf_nav_references", &json!({"symbol": "a::b"}));
    assert_eq!(rows(&ab).len(), 1, "{ab}");
    assert_eq!(rows(&ab)[0]["role"], "code");
}

#[test]
fn roles_filter_and_limit_keep_exact_counts() {
    let c = nav_core(&fx().nav);
    let f = call(
        &c,
        "lf_nav_definitions",
        &json!({"symbol": "parseConfig", "repo": "h/acme/api", "roles": ["comment", "string"]}),
    );
    let r = &f["ok"]["results"];
    assert_eq!(r["roles_filter"], json!(["comment", "string"]));
    assert_eq!(r["counts"]["rows"], 6);
    assert_eq!(r["counts"]["selected"], 2);
    assert_eq!(rows(&f).len(), 2);
    assert_eq!(f["ok"]["complete"], true, "a filter is not a cut");

    let l = call(
        &c,
        "lf_nav_definitions",
        &json!({"symbol": "parseConfig", "repo": "h/acme/api", "limit": 2}),
    );
    assert_eq!(rows(&l).len(), 2);
    assert_eq!(l["ok"]["complete"], false);
    assert_eq!(l["ok"]["truncation_reason"]["kind"], "cap");
    assert_eq!(l["ok"]["results"]["counts"]["rows"], 6);
    assert_eq!(l["ok"]["results"]["counts"]["returned"], 2);
    assert!(l["text"].as_str().unwrap().contains("… 4 more rows"));

    // Every ref of the scope: the dev branch's rows too.
    let all = call(
        &c,
        "lf_nav_references",
        &json!({"symbol": "parseConfig", "refs": ["refs/heads/*"]}),
    );
    assert_eq!(all["ok"]["results"]["counts"]["rows"], 10, "{all}");
}

/// The classification loop checks for cancellation and the deadline before
/// each group (it once checked only up to the search run, so a blob with
/// hundreds of thousands of occurrences pinned a query thread past its
/// deadline). A deadline there ends the call with `budget` and one
/// `budget` entry per (repo, ref) with unclassified files; cancellation
/// fails it.
#[test]
fn classification_stops_at_the_deadline_and_on_cancel() {
    let c = nav_core(&fx().nav);
    let args = json!({"symbol": "parseConfig", "refs": ["refs/heads/*"]});
    let run = |stop: &mut dyn FnMut() -> Option<Stop>| {
        lanternfish_server::nav::call_with_stop(
            &c,
            None,
            &Principal::user("alice"),
            "lf_nav_references",
            &args,
            CancelToken::new(),
            true,
            stop,
        )
    };
    let mut checks = 0u32;
    let full = run(&mut || {
        checks += 1;
        None
    })
    .unwrap();
    assert_eq!(full["complete"], true, "{full}");
    let groups = checks;
    assert!(groups >= 3, "one check per group: {groups}");
    let all_rows = full["results"]["counts"]["rows"].as_u64().unwrap();

    // Deadline after the first group, and a deadline already passed when
    // classification starts (the search run hit it): either way the first
    // group is classified and the rest are `budget`.
    for from in [2u32, 1] {
        let mut n = 0u32;
        let cut = run(&mut || {
            n += 1;
            (n >= from).then_some(Stop::Deadline)
        })
        .unwrap();
        deadline_cut(&cut, groups, all_rows);
    }

    // Cancelled mid-classification: an error, no partial rows.
    let mut m = 0u32;
    let err = run(&mut || {
        m += 1;
        (m > 1).then_some(Stop::Cancelled)
    })
    .unwrap_err();
    assert_eq!(
        err.to_json()["error"]["code"],
        "cancelled",
        "{}",
        err.to_json()
    );
}

fn deadline_cut(cut: &Value, groups: u32, all_rows: u64) {
    assert_eq!(cut["complete"], false, "{cut}");
    assert_eq!(cut["truncation_reason"]["kind"], "budget", "{cut}");
    let rows = cut["results"]["counts"]["rows"].as_u64().unwrap();
    assert!(rows > 0 && rows < all_rows, "{rows} of {all_rows}");
    let skipped: u64 = cut["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["reason"] == "budget")
        .map(|x| {
            assert!(x["scope"]["repo"].is_string() && x["scope"]["ref"].is_string());
            x["count"].as_u64().unwrap()
        })
        .sum();
    assert_eq!(skipped, u64::from(groups) - 1, "{cut}");
}

/// The occurrence budget (design §18.5; the MEDIUM memory residual of the
/// first run): a call holds at most `Budgets::nav_occurrences` classified
/// occurrences (plus the first file, always classified), and a call cut by
/// it says so: `complete: false`, `truncation_reason: budget`, and one
/// `budget` entry per `(repo, ref)` with unclassified files, carrying the
/// occurrence hint. Counts cover the classified files only. Without the
/// budget the same call is complete and holds every occurrence.
#[test]
fn the_occurrence_budget_bounds_a_call_and_says_so() {
    let args = json!({"symbol": "parseConfig", "refs": ["refs/heads/*"]});
    let full = call(&nav_core(&fx().nav), "lf_nav_references", &args);
    let full = &full["ok"];
    assert_eq!(full["complete"], true, "{full}");
    let all_rows = full["results"]["counts"]["rows"].as_u64().unwrap();
    let files = full["results"]["coverage"]["files"].as_u64().unwrap();
    assert!(files >= 3 && all_rows > files, "{full}");
    for cap in [1, all_rows / 2, all_rows - 1] {
        let c = Core::with_config(
            Arc::new(StaticSource::new(fx().nav.clone())),
            Arc::new(AllVisible::new(ManualClock::fixed().now())),
            Arc::new(ManualClock::fixed()),
            CoreConfig {
                budgets: Budgets {
                    nav_occurrences: cap,
                    ..Budgets::default()
                },
                toolset: Toolset::new(Arm::Default, None)
                    .unwrap()
                    .with_nav(true)
                    .unwrap(),
                ..Default::default()
            },
        );
        let v = call(&c, "lf_nav_references", &args);
        let cut = &v["ok"];
        assert_eq!(cut["complete"], false, "cap {cap}: {cut}");
        assert_eq!(cut["truncation_reason"]["kind"], "budget", "cap {cap}");
        let rows = cut["results"]["counts"]["rows"].as_u64().unwrap();
        let classified = cut["results"]["coverage"]["files"].as_u64().unwrap();
        assert!(rows < all_rows && classified < files, "cap {cap}: {cut}");
        assert!(
            rows <= cap || classified == 1,
            "cap {cap}: {rows} occurrences held"
        );
        let budget: Vec<&Value> = cut["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|x| x["reason"] == "budget")
            .collect();
        assert!(!budget.is_empty(), "cap {cap}: {cut}");
        let unclassified: u64 = budget
            .iter()
            .map(|x| {
                assert_eq!(x["suggested"]["hint"], OCCURRENCES_HINT, "cap {cap}");
                x["count"].as_u64().unwrap()
            })
            .sum();
        assert_eq!(classified + unclassified, files, "cap {cap}: {cut}");
        let text = v["text"].as_str().unwrap();
        assert!(
            text.contains("budget"),
            "cap {cap}: the text hides the cut:\n{text}"
        );
    }
}

// ---------------------------------------------------------- path-only files

#[test]
fn path_only_disclosure_is_search_codes() {
    let c = nav_core(&fx().nav);
    for path in ["**", "big/**", "**/*.bin", "src/**"] {
        let n = call(
            &c,
            "lf_nav_definitions",
            &json!({"symbol": "parseConfig", "path": path}),
        );
        let s = call(
            &c,
            "search_code",
            &json!({"query": "parseConfig", "scope": {"path": path}}),
        );
        assert_eq!(n["ok"]["skipped"], s["ok"]["skipped"], "{path}: {n}\n{s}");
        assert!(n["ok"].get("skipped_hint").is_none(), "{path}");
    }
    let n = call(
        &c,
        "lf_nav_definitions",
        &json!({"symbol": "parseConfig", "path": "**"}),
    );
    let reasons: Vec<&str> = n["ok"]["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["reason"].as_str().unwrap())
        .collect();
    assert!(
        reasons.contains(&"file_too_large") && reasons.contains(&"binary"),
        "{n}"
    );
    // Without a path: the generation's stored per-ref counts, as
    // search_code (R114 stage B), and no hint.
    let n = call(&c, "lf_nav_definitions", &json!({"symbol": "parseConfig"}));
    let s = call(&c, "search_code", &json!({"query": "parseConfig"}));
    assert!(n["ok"].get("skipped_hint").is_none(), "{n}");
    assert!(s["ok"].get("skipped_hint").is_none(), "{s}");
    assert!(
        n["ok"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["reason"] == "file_too_large" && x["scope"]["path"].is_null()),
        "{n}"
    );
    assert_eq!(n["ok"]["skipped"], s["ok"]["skipped"]);
}

/// R107: the synthetic fixtures, indexed with nav; `fixtures/edge` holds
/// `bad-\xff.txt`, a file at a non-UTF-8 path.
fn fixtures_nav() -> &'static Arc<dyn IndexSnapshot> {
    static F: OnceLock<(tempfile::TempDir, Arc<dyn IndexSnapshot>)> = OnceLock::new();
    &F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = lanternfish_core::fixtures::build(&dir.path().join("fixtures")).unwrap();
        let nb = NavBuild::in_process();
        let scheme = nb.scheme();
        let idx = dir.path().join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2()
            .with_nav(nb)
            .index(&m, &idx)
            .unwrap();
        let snap = SpikeSnapshot::open(&m, &idx, 1)
            .unwrap()
            .with_nav(scheme)
            .unwrap();
        (dir, Arc::new(snap) as Arc<dyn IndexSnapshot>)
    })
    .1
}

/// R107: a symbol whose only occurrence is in a file at a non-UTF-8 path
/// (never indexed, never nameable) is disclosed, with or without a path,
/// never a complete "none"; a symbol not in that file adds no entry.
#[test]
fn a_symbol_at_a_non_utf8_path_is_never_a_silent_miss() {
    let c = nav_core(fixtures_nav());
    for tool in NAV_TOOL_NAMES {
        for args in [
            json!({"symbol": non_utf8::LINE}),
            json!({"symbol": non_utf8::LINE, "path": "**"}),
        ] {
            let n = call(&c, tool, &args);
            assert_eq!(
                non_utf8::entries(&n["ok"]["skipped"]),
                non_utf8::want(true),
                "{tool} {args}: {n}"
            );
            assert_eq!(n["ok"]["complete"], false, "{tool} {args}: {n}");
        }
        let n = call(&c, tool, &json!({"symbol": "healthHandler"}));
        assert_eq!(
            non_utf8::entries(&n["ok"]["skipped"]),
            non_utf8::want(false),
            "{tool}: {n}"
        );
    }
}

// ------------------------------------------------------------- refusals

#[test]
fn graph_scopes_are_refused_without_a_graph() {
    let c = nav_core(&fx().nav);
    let mut texts = std::collections::BTreeSet::new();
    for scope in ["deps_of_repo", "dependents"] {
        for extra in [
            json!({"repo": "h/acme/api"}),
            json!({"repo": "h/nope/none"}),
            json!({"repo": "h/acme/api", "ref": "main"}),
            json!({"repo": "h/acme/api", "refs": ["main"]}),
            json!({}),
        ] {
            let mut a = json!({"symbol": "parseConfig", "scope": scope});
            a.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            for t in NAV_TOOL_NAMES {
                let v = call(&c, t, &a);
                assert_eq!(v["err"]["error"]["code"], "invalid_argument", "{a}");
                assert_eq!(v["err"]["error"]["detail"], json!(NO_GRAPH), "{a}");
                texts.insert(v["text"].as_str().unwrap().to_string());
            }
        }
    }
    assert_eq!(texts.len(), 1, "one fixed text: {texts:?}");
    assert_ne!(NO_GRAPH, GRAPH_ARGS);
    // A hidden and a nonexistent repo answer alike on scope repo.
    let v = call(
        &c,
        "lf_nav_definitions",
        &json!({"symbol": "x", "repo": "h/nope/none"}),
    );
    assert_eq!(v["err"]["error"]["code"], "unknown_repo", "{v}");
    // Unknown fields are refused.
    let v = call(
        &c,
        "lf_nav_definitions",
        &json!({"symbol": "x", "principal": "bob"}),
    );
    assert_eq!(v["err"]["error"]["code"], "invalid_argument", "{v}");
    // A tool off the toolset is unknown.
    let plain = core_of(&fx().nav, Toolset::new(Arm::Default, None).unwrap());
    let v = call(&plain, "lf_nav_definitions", &json!({"symbol": "x"}));
    assert_eq!(v["err"]["error"]["code"], "unknown_tool", "{v}");
}

/// The `sym:` refusal's hint before backlog R15, byte for byte.
const SYM_HINT_OLD: &str =
    "symbol search is not available; search the definition text, e.g. `func Name\\(`";

/// R15: on the default arm with nav on, an agent's `sym:` refusal points to
/// `lf_nav_definitions`; nav off, another arm with nav on, and the web
/// UI's calls with nav on keep the old hint byte for byte.
#[test]
fn sym_refusal_points_to_nav_on_the_default_arm_with_nav() {
    use lanternfish_server::nav::{SYM_NAV_HINT, SYM_REFUSAL};
    let p = Principal::user("alice");
    let hint = |c: &Core, tool: &str, q: &str, ui: bool| {
        let a = json!({"query": q, "syntax": "zoekt"});
        let e = tools::call_as(c, &p, tool, &a, CancelToken::new(), ui)
            .err()
            .unwrap_or_else(|| panic!("{tool} {q}: accepted"));
        assert_eq!(e.code.as_str(), "unsupported_query", "{tool} {q}");
        assert_eq!(e.detail.as_deref(), Some(SYM_REFUSAL), "{tool} {q}");
        e.hint.unwrap()
    };
    let on = nav_core(&fx().nav);
    let off = core_of(&fx().nav, Toolset::new(Arm::Default, None).unwrap());
    let search_nav = core_of(
        &fx().nav,
        Toolset::new(Arm::Search, None)
            .unwrap()
            .with_nav(true)
            .unwrap(),
    );
    assert!(SYM_NAV_HINT.contains("lf_nav_definitions"));
    for tool in ["search_code", "explain_query"] {
        for q in ["sym:parseConfig", "parseConfig -sym:x", "(sym:x or y)"] {
            assert_eq!(hint(&on, tool, q, false), SYM_NAV_HINT, "{tool} {q}");
            assert_eq!(hint(&on, tool, q, true), SYM_HINT_OLD, "ui {tool} {q}");
            assert_eq!(hint(&off, tool, q, false), SYM_HINT_OLD, "off {tool} {q}");
            assert_eq!(hint(&off, tool, q, true), SYM_HINT_OLD, "off ui {tool} {q}");
            assert_eq!(
                hint(&search_nav, tool, q, false),
                SYM_HINT_OLD,
                "search {tool} {q}"
            );
        }
    }
    // Only the `sym:` refusal is reworded: another reserved name keeps its
    // hint on the default arm with nav on.
    let a = json!({"query": "branch:main x", "syntax": "zoekt"});
    let e = tools::call(&on, &p, "search_code", &a, CancelToken::new()).unwrap_err();
    let e_off = tools::call(&off, &p, "search_code", &a, CancelToken::new()).unwrap_err();
    assert_eq!(e.hint, e_off.hint);
    // A quoted `"sym:x"` is still text, not a refusal.
    let a = json!({"query": "\"sym:x\"", "syntax": "zoekt"});
    assert!(tools::call(&on, &p, "search_code", &a, CancelToken::new()).is_ok());
}

// ------------------------------------------------------- nav unavailable

#[test]
fn an_index_without_nav_answers_at_the_search_tier() {
    let c = nav_core(&fx().plain);
    let d = call(
        &c,
        "lf_nav_definitions",
        &json!({"symbol": "parseConfig", "repo": "h/acme/api"}),
    );
    let r = &d["ok"]["results"];
    assert_eq!(r["nav"], "unavailable", "{d}");
    assert_eq!(r["tiers_ran"], json!(["search"]));
    assert_eq!(r["counts"]["rows"], 6, "the same lexical set");
    for x in rows(&d) {
        assert_eq!(x["tier"], "search", "{x}");
        assert_eq!(x["reason"], "nav_unavailable", "{x}");
    }
    assert_eq!(r["coverage"]["files_search"], json!({"nav_unavailable": 3}));
    // The available index gives the same rows (positions), labelled.
    let a = call(
        &nav_core(&fx().nav),
        "lf_nav_definitions",
        &json!({"symbol": "parseConfig", "repo": "h/acme/api"}),
    );
    let pos = |v: &Value| {
        let mut p: Vec<(String, u64, u64)> = rows(v)
            .iter()
            .map(|x| {
                (
                    x["path"].as_str().unwrap().to_string(),
                    x["line"].as_u64().unwrap(),
                    x["col_start"].as_u64().unwrap(),
                )
            })
            .collect();
        p.sort();
        p
    };
    assert_eq!(pos(&a), pos(&d), "labels never filter");
    let _: &Path = fx()._dir.path();
}

// --------------------------------------------------------------- provenance

#[test]
fn provenance_carries_the_nav_state_only_when_served_with_nav() {
    let f = fx();
    let on = f.nav.provenance();
    let off = f.plain.provenance();
    assert!(on.contains(";nav=") && on.ends_with(":1"), "{on}");
    assert!(off.contains(";nav=") && off.ends_with(":0"), "{off}");
    // Without nav the provenance is exactly what it was before nav.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    SpikeEngine::legacy_d2()
        .index(&f.manifest, dir.path())
        .unwrap();
    let bare = SpikeSnapshot::open(&f.manifest, dir.path(), 1).unwrap();
    assert!(
        !bare.provenance().contains(";nav="),
        "{}",
        bare.provenance()
    );
    assert!(!bare.nav_available());
    assert_eq!(off.split(";nav=").next(), Some(bare.provenance()));
}

/// A nav answer the occurrence budget stopped and the row limit then cut
/// names both cuts; cut by one of them it has no `also`.
#[test]
fn a_nav_budget_cut_does_not_hide_the_row_cut() {
    let core = |nav_occurrences| {
        Core::with_config(
            Arc::new(StaticSource::new(fx().nav.clone())),
            Arc::new(AllVisible::new(ManualClock::fixed().now())),
            Arc::new(ManualClock::fixed()),
            CoreConfig {
                budgets: Budgets {
                    nav_occurrences,
                    ..Budgets::default()
                },
                toolset: Toolset::new(Arm::Default, None)
                    .unwrap()
                    .with_nav(true)
                    .unwrap(),
                ..Default::default()
            },
        )
    };
    let args = |limit| json!({"symbol": "parseConfig", "refs": ["refs/heads/*"], "limit": limit});
    let why = |occ, limit| {
        let v = call(&core(occ), "lf_nav_references", &args(limit));
        assert!(v["ok"]["results"]["results"].as_array().is_some(), "{v}");
        v["ok"]["truncation_reason"].clone()
    };
    let free = Budgets::default().nav_occurrences;
    let both = why(1, 1);
    assert_eq!(both["kind"], "budget", "{both}");
    assert_eq!(both["also"], json!(["cap"]), "{both}");
    let budget = why(1, 200);
    assert_eq!(budget["kind"], "budget", "{budget}");
    assert!(budget.get("also").is_none(), "{budget}");
    let limit = why(free, 1);
    assert_eq!(limit["kind"], "cap", "{limit}");
    assert!(limit.get("also").is_none(), "{limit}");
}
