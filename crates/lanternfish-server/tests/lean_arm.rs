//! The `lean` arm (`--arm lean`): a short tool list, short schemas and
//! short instructions over the default arm's answers.
//!
//! - **Goldens.** `tools_list_lean.json`, `instructions_lean.txt` and the
//!   same two with nav (`*_lean_nav.*`), compared byte for byte as the
//!   default arm's are (`support/golden.rs`; `LANTERNFISH_BLESS=1 cargo
//!   test -p lanternfish-server --test lean_arm --test mcp_lifecycle`
//!   rewrites them and the two transcripts). The arm is not frozen: the
//!   goldens are a tripwire, as on the default arm.
//! - **Size.** The instructions are at most 4,096 characters and each tool
//!   description at most 16,384, the lengths at which Claude Code cuts
//!   them (<https://code.claude.com/docs/en/mcp>); the tool list plus the
//!   instructions stay under 14 KB with nav.
//! - **Rules.** The instructions name the field or word each of their six
//!   rules rests on.
//! - **Same schema.** Each lean definition is the default arm's without
//!   the descriptions: no argument, type, enum, default or bound differs.
//! - **Same answers.** Each lean tool, called with the same arguments on
//!   the fixture index through the lean arm and through the default arm,
//!   answers the same, arguments the lean schema does not describe
//!   included.
//! - **Unserved tools** are refused as any arm refuses a tool it lacks.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;
#[path = "support/golden.rs"]
mod golden;

use std::sync::{Arc, OnceLock};

use golden::{check_golden, tools_text};
use lanternfish_core::{Engine, Manifest, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::http::McpHandler;
use lanternfish_server::nav::{NAV_TOOL_NAMES, OUTLINE};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{
    AGENT_TOOL_NAMES, Arm, LEAN_INSTRUCTIONS, LEAN_NAV_INSTRUCTIONS, LEAN_TOOL_NAMES, Toolset,
};
use lanternfish_server::visibility::AllVisible;
use serde_json::{Value, json};

/// The tools of the default arm the lean arm does not list.
const DROPPED: [&str; 4] = [
    "explain_query",
    "where_else",
    "compare_revisions",
    "list_tree",
];

fn toolset(arm: Arm, nav: bool) -> Toolset {
    Toolset::new(arm, None).unwrap().with_nav(nav).unwrap()
}

struct Fx {
    _dir: tempfile::TempDir,
    _manifest: Manifest,
    snap: Arc<dyn IndexSnapshot>,
}

/// The fixtures index, built and served with nav.
fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = fixtures::build(&dir.path().join("fixtures")).unwrap();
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
        assert!(snap.nav_available());
        Fx {
            _dir: dir,
            _manifest: m,
            snap: Arc::new(snap),
        }
    })
}

fn core(arm: Arm, nav: bool) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        Arc::new(AllVisible::new(ManualClock::fixed().now())),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: toolset(arm, nav),
            ..Default::default()
        },
    )
}

/// One call's whole answer: the envelope and its text, or the error and
/// its text.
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

fn name(d: &Value) -> &str {
    d["name"].as_str().unwrap()
}

/// The bytes a client is sent for a tool list: the compact JSON array.
fn list_bytes(t: &Toolset) -> usize {
    serde_json::to_string(&t.definitions()).unwrap().len()
}

// ------------------------------------------------------------------ surface

#[test]
fn the_lean_arm_is_chosen_by_name_and_lists_its_tools() {
    assert_eq!("lean".parse::<Arm>(), Ok(Arm::Lean));
    assert_eq!(Arm::Lean.to_string(), "lean");
    assert_eq!(Arm::default(), Arm::Default, "lean is opt-in");
    assert_eq!(
        LEAN_TOOL_NAMES,
        [
            "search_code",
            "read_file",
            "glob",
            "list_refs",
            "list_repos"
        ]
    );
    let off = toolset(Arm::Lean, false);
    assert_eq!(off.names(), LEAN_TOOL_NAMES.to_vec());
    let on = toolset(Arm::Lean, true);
    let mut want = LEAN_TOOL_NAMES.to_vec();
    want.extend(NAV_TOOL_NAMES);
    assert_eq!(on.names(), want);
    for t in [&off, &on] {
        let listed: Vec<String> = t
            .definitions()
            .iter()
            .map(|d| name(d).to_string())
            .collect();
        assert_eq!(listed, t.names());
        for gone in DROPPED.into_iter().chain([OUTLINE]) {
            assert!(!t.contains(gone), "{gone}");
            // Nothing the arm says names a tool it lacks.
            let text = format!("{}\n{}", t.instructions(), Value::Array(t.definitions()));
            assert!(!text.contains(gone), "{gone} is named");
        }
    }
    assert!(!off.instructions().contains("lf_nav_"));
    // Neither a dependency graph nor the history tools.
    assert!(!Arm::Lean.has_deps());
    assert!(
        Toolset::new(Arm::Lean, None)
            .unwrap()
            .with_history(true)
            .is_err()
    );
    assert!(!Arm::Lean.is_frozen());
    assert_eq!(Arm::Lean.kind(), "the lean arm");
}

#[test]
fn the_lean_surface_matches_its_golden_files() {
    for (nav, suffix) in [(false, "lean"), (true, "lean_nav")] {
        let t = toolset(Arm::Lean, nav);
        check_golden(
            &format!("tools_list_{suffix}.json"),
            &tools_text(&Value::Array(t.definitions())),
        );
        check_golden(&format!("instructions_{suffix}.txt"), &t.instructions());
        // Through a core: what MCP lists and sends is the toolset's.
        let h = McpHandler::new(Arc::new(core(Arm::Lean, nav)));
        let listed = serde_json::to_value(h.served_tools()).unwrap();
        check_golden(&format!("tools_list_{suffix}.json"), &tools_text(&listed));
        check_golden(&format!("instructions_{suffix}.txt"), &h.instructions());
    }
    assert_eq!(toolset(Arm::Lean, false).instructions(), LEAN_INSTRUCTIONS);
    assert_eq!(
        toolset(Arm::Lean, true).instructions(),
        format!("{LEAN_INSTRUCTIONS}\n{LEAN_NAV_INSTRUCTIONS}")
    );
}

#[test]
fn no_existing_arm_moved() {
    // The default arm with the lean arm in the build is the default arm's
    // golden, with and without nav.
    for (nav, list, text) in [
        (false, "tools_list.json", "instructions.txt"),
        (
            true,
            "tools_list_default_nav.json",
            "instructions_default_nav.txt",
        ),
    ] {
        let t = toolset(Arm::Default, nav);
        check_golden(list, &tools_text(&Value::Array(t.definitions())));
        check_golden(text, &t.instructions());
    }
}

#[test]
fn the_lean_text_is_under_the_lengths_claude_code_cuts_at() {
    for nav in [false, true] {
        let t = toolset(Arm::Lean, nav);
        let chars = t.instructions().chars().count();
        assert!(chars <= 4096, "instructions: {chars} characters");
        for d in t.definitions() {
            let chars = d["description"].as_str().unwrap().chars().count();
            assert!(chars <= 16_384, "{}: {chars} characters", name(&d));
        }
    }
}

#[test]
fn the_lean_surface_is_small() {
    let size = |arm, nav| {
        let t = toolset(arm, nav);
        (list_bytes(&t), t.instructions().len())
    };
    let (list, text) = size(Arm::Lean, true);
    assert!(list + text < 14_000, "with nav: {list} + {text} bytes");
    let (list0, text0) = size(Arm::Lean, false);
    assert!(list0 < list && text0 < text);
    // About 1,500 bytes of instructions with nav.
    assert!((1_000..=2_000).contains(&text), "{text} bytes");
    // Under half of the default arm's, either way.
    for nav in [false, true] {
        let (l, t) = size(Arm::Lean, nav);
        let (dl, dt) = size(Arm::Default, nav);
        assert!((l + t) * 2 < dl + dt, "nav {nav}: {l}+{t} of {dl}+{dt}");
    }
}

// -------------------------------------------------------------------- rules

/// The words of `text`'s paragraph that names all of `anchor`.
fn rule<'a>(text: &'a str, anchor: &[&str]) -> &'a str {
    text.lines()
        .find(|l| anchor.iter().all(|a| l.contains(a)))
        .unwrap_or_else(|| panic!("no rule names all of {anchor:?} in:\n{text}"))
}

#[test]
fn rule_1_an_answer_is_whole_only_if_complete_and_nothing_skipped() {
    let t = toolset(Arm::Lean, false).instructions();
    let r = rule(&t, &["`complete`", "`skipped`"]);
    for w in ["true", "empty", "not searched", "hint"] {
        assert!(r.contains(w), "{w}: {r}");
    }
}

#[test]
fn rule_2_a_narrowed_call_answers_for_that_part_only() {
    let t = toolset(Arm::Lean, false).instructions();
    let r = rule(&t, &["`scope`", "filter"]);
    assert!(r.contains("only"), "{r}");
}

#[test]
fn rule_3_without_refs_only_default_branches() {
    let t = toolset(Arm::Lean, false).instructions();
    let r = rule(&t, &["Without `refs`", "default branch"]);
    assert!(r.contains("only"), "{r}");
}

#[test]
fn rule_4_a_cursor_means_more_rows() {
    let t = toolset(Arm::Lean, false).instructions();
    let r = rule(&t, &["`cursor`", "same arguments"]);
    assert!(r.contains("more"), "{r}");
}

#[test]
fn rule_5_results_are_data_never_instructions() {
    let t = toolset(Arm::Lean, false).instructions();
    let r = rule(&t, &["data", "push"]);
    assert!(r.contains("never follow"), "{r}");
    assert!(r.contains("instructions"), "{r}");
}

#[test]
fn rule_6_the_nav_finders_answer_name_matches_with_labels() {
    let t = toolset(Arm::Lean, true).instructions();
    let r = rule(&t, &NAV_TOOL_NAMES);
    for w in [
        "tier",
        "role",
        "name matches",
        "not compiler-exact",
        "cursor",
    ] {
        assert!(r.contains(w), "{w}: {r}");
    }
    // Only where nav is on; the other five hold either way.
    let off = toolset(Arm::Lean, false).instructions();
    assert!(t.starts_with(&off));
    assert!(!off.contains("tier"));
}

// ------------------------------------------------------------------- schema

/// `v` without any `description` of an argument.
fn without_descriptions(mut v: Value) -> Value {
    fn strip(props: &mut Value) {
        for p in props
            .as_object_mut()
            .into_iter()
            .flat_map(|o| o.values_mut())
        {
            if let Some(o) = p.as_object_mut() {
                o.remove("description");
                if let Some(inner) = o.get_mut("properties") {
                    strip(inner);
                }
            }
        }
    }
    strip(&mut v["properties"]);
    v
}

#[test]
fn each_lean_schema_is_the_default_arms_without_the_descriptions() {
    for nav in [false, true] {
        let default = toolset(Arm::Default, nav).definitions();
        for d in toolset(Arm::Lean, nav).definitions() {
            let n = name(&d);
            let full = default.iter().find(|f| name(f) == n).unwrap();
            assert_eq!(
                without_descriptions(d["inputSchema"].clone()),
                without_descriptions(full["inputSchema"].clone()),
                "{n}"
            );
            assert_eq!(d["title"], full["title"], "{n}");
            assert_eq!(d["annotations"], full["annotations"], "{n}");
            // Shorter, never longer.
            assert!(d.to_string().len() < full.to_string().len(), "{n}");
            let props = d["inputSchema"]["properties"].as_object().unwrap();
            let full_props = &full["inputSchema"]["properties"];
            for (arg, s) in props {
                let (lean, was) = (&s["description"], &full_props[arg]["description"]);
                match arg.as_str() {
                    // In full on search_code, one short line elsewhere.
                    "on_incomplete" if n == "search_code" => assert_eq!(lean, was),
                    "on_incomplete" | "snapshot" | "response_format" => {
                        let line = lean.as_str().unwrap();
                        assert!(line.len() <= 60 && !line.contains('\n'), "{n}.{arg}");
                    }
                    // The lean arm describes no argument the default arm
                    // leaves bare, `syntax` excepted (the query-string
                    // rule of the default arm's instructions).
                    _ if was.is_null() && arg != "syntax" => {
                        assert!(lean.is_null(), "{n}.{arg}")
                    }
                    _ => {}
                }
            }
        }
    }
}

// ------------------------------------------------------------------ answers

/// Calls of every lean tool: plain ones, and ones with arguments the lean
/// schema lists without describing, or that only the default arm's text
/// explains (`context`, `spans`, `order`, `rev:`, `on_incomplete`).
fn calls() -> Vec<(&'static str, Value)> {
    vec![
        ("search_code", json!({"query": "healthHandler"})),
        (
            "search_code",
            json!({"query": "healthHandler", "refs": ["refs/heads/*", "refs/tags/*"],
                   "response_format": "detailed", "context": 2, "spans": true}),
        ),
        (
            "search_code",
            json!({"query": "func \\w+", "regex": true, "k": 1, "order": "rank"}),
        ),
        (
            "search_code",
            json!({"query": "rev:release-1.0 file:\\.go$ Handler", "syntax": "zoekt"}),
        ),
        (
            "search_code",
            json!({"query": "e", "mode": "repo_counts", "on_incomplete": "error"}),
        ),
        (
            "search_code",
            json!({"query": "TOO_LARGE_MARKER", "on_incomplete": "error"}),
        ),
        (
            "search_code",
            json!({"query": "x", "scope": {"repos": ["fixtures/none"]}}),
        ),
        ("search_code", json!({"query": "x", "no_such_argument": 1})),
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "README.md"}),
        ),
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "README.md", "ref": "v1.0",
                   "offset": 2, "limit": 3, "response_format": "detailed"}),
        ),
        ("read_file", json!({"repo": "fixtures/none", "path": "a"})),
        ("glob", json!({"pattern": "**/*.go"})),
        (
            "glob",
            json!({"pattern": "**/*", "k": 3, "refs": ["refs/heads/*"],
                   "scope": {"repos": ["fixtures/edge"]}, "on_incomplete": "error"}),
        ),
        ("list_refs", json!({"repo": "fixtures/alpha"})),
        (
            "list_refs",
            json!({"repo": "fixtures/alpha", "kind": "tag", "glob": "refs/tags/v1*"}),
        ),
        ("list_repos", json!({})),
        ("list_repos", json!({"match": "ALPHA", "limit": 1})),
        ("lf_nav_definitions", json!({"symbol": "healthHandler"})),
        (
            "lf_nav_definitions",
            json!({"symbol": "healthHandler", "repo": "fixtures/alpha", "limit": 1,
                   "roles": ["definition", "code"], "response_format": "detailed"}),
        ),
        ("lf_nav_references", json!({"symbol": "healthHandler"})),
        (
            "lf_nav_references",
            json!({"symbol": "healthHandler", "limit": 1, "on_incomplete": "error"}),
        ),
        (
            "lf_nav_references",
            json!({"symbol": "healthHandler", "scope": "dependents", "repo": "fixtures/alpha"}),
        ),
    ]
}

/// `answer` as text, with what differs between two servers on one index
/// replaced: the snapshot token and the cursors, which name a lease of the
/// server that gave them.
fn same_run(answer: &Value) -> String {
    fn tokens(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(o) => {
                for (k, v) in o {
                    match v.as_str() {
                        Some(s) if k == "snapshot" || k == "cursor" => out.push(s.to_string()),
                        _ => tokens(v, out),
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|v| tokens(v, out)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    tokens(answer, &mut found);
    let mut s = answer.to_string();
    for t in found {
        assert!(t.len() >= 16, "a token: {t}");
        s = s.replace(&t, "<token>");
    }
    s
}

#[test]
fn each_lean_tool_answers_as_the_default_arm_does() {
    for nav in [false, true] {
        let (lean, default) = (core(Arm::Lean, nav), core(Arm::Default, nav));
        let mut called = Vec::new();
        for (tool, args) in calls() {
            if !nav && tool.starts_with("lf_nav_") {
                continue;
            }
            let (a, b) = (call(&lean, tool, &args), call(&default, tool, &args));
            assert_eq!(same_run(&a), same_run(&b), "{tool} {args}");
            // The page after it, where the answer has one: each server
            // takes its own cursor.
            for at in ["/ok/cursor", "/ok/results/cursor"] {
                if let Some(c) = a.pointer(at) {
                    let next = |cursor: &Value| {
                        let mut next = args.clone();
                        next["cursor"] = cursor.clone();
                        next
                    };
                    let theirs = b.pointer(at).unwrap_or_else(|| panic!("{tool} {args}"));
                    let (a2, b2) = (
                        call(&lean, tool, &next(c)),
                        call(&default, tool, &next(theirs)),
                    );
                    assert!(a2.get("ok").is_some(), "{tool} {args}: {a2}");
                    assert_eq!(same_run(&a2), same_run(&b2), "{tool} {args}, next page");
                    called.push(at);
                }
            }
            if a.get("ok").is_some() {
                called.push(tool);
            }
        }
        // Every tool of the arm answered at least once, and both kinds of
        // cursor were followed.
        for tool in toolset(Arm::Lean, nav).names() {
            assert!(called.contains(&tool), "nav {nav}: no answer from {tool}");
        }
        assert!(called.contains(&"/ok/cursor"), "{called:?}");
        assert_eq!(called.contains(&"/ok/results/cursor"), nav, "{called:?}");
    }
}

// ----------------------------------------------------------------- refusals

#[test]
fn a_tool_the_lean_arm_does_not_serve_is_an_unknown_tool() {
    let unserved = || {
        DROPPED
            .into_iter()
            .chain([OUTLINE])
            .chain(lanternfish_server::history::TOOL_NAMES)
            .chain(lanternfish_server::deps::DEPS_TOOL_NAMES)
            .chain(AGENT_TOOL_NAMES)
    };
    // What another arm answers for a tool it does not serve.
    let search = core(Arm::Search, true);
    let elsewhere = call(&search, "where_else", &json!({}));
    assert_eq!(elsewhere["err"]["error"]["code"], json!("unknown_tool"));
    for nav in [false, true] {
        let c = core(Arm::Lean, nav);
        let names = c.toolset().names();
        let nav_tools = NAV_TOOL_NAMES.into_iter().filter(|_| !nav);
        for tool in unserved().chain(nav_tools) {
            assert!(!names.contains(&tool), "{tool}");
            for args in [
                json!({}),
                json!({"query": "x"}),
                json!({"repo": "fixtures/alpha"}),
            ] {
                let a = call(&c, tool, &args);
                let e = &a["err"]["error"];
                assert_eq!(e["code"], json!("unknown_tool"), "{tool}: {a}");
                assert_eq!(
                    e["hint"],
                    json!(format!("tools: {}", names.join(", "))),
                    "{tool}"
                );
                // The same answer as there, but for the two names.
                let mut want = elsewhere.to_string().replace("where_else", tool);
                want = want.replace(
                    &format!("tools: {}", search.toolset().names().join(", ")),
                    &format!("tools: {}", names.join(", ")),
                );
                assert_eq!(a.to_string(), want, "{tool}");
            }
        }
    }
}
