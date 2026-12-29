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
//!   the descriptions, but for what [`lean_schema`] names: `response_format`
//!   has `grouped`, the default; `lines_per_file` is 5 by default and may be
//!   null; `glob` has `cursor`. It lacks `from` and `imports` of the nav
//!   finders.
//! - **Same answers.** Each lean tool, called with the same arguments on
//!   the fixture index through the lean arm and through the default arm,
//!   answers the same in the `concise` format with `lines_per_file` null,
//!   arguments the lean schema does not describe included; a `glob` that
//!   leaves paths out also has its cursor. In the grouped format the JSON
//!   is the same but for `scope_repos`. (`lean_text.rs` tests what differs.)
//! - **Hints.** No answer or error of a walk over the arm's tools (failing,
//!   cut and empty calls included) names a tool the arm lacks; where a
//!   hint differs from the default arm's, only the hint does. The same
//!   walk on the default arm answers as recorded before hints were worded
//!   for the arm (`hint_walk_default.txt`).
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
    eprintln!("lean surface with nav: {list} + {text} bytes");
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
fn rule_3_says_that_a_rev_term_stands_for_refs() {
    // The text: the rule, the query string's terms and `refs` name `rev:`.
    let t = toolset(Arm::Lean, false);
    let text = t.instructions();
    let r = rule(&text, &["Without `refs`", "default branch"]);
    assert!(r.contains("rev:") && r.contains("zoekt"), "{r}");
    let defs = t.definitions();
    let props = &defs[0]["inputSchema"]["properties"];
    assert_eq!(name(&defs[0]), "search_code");
    for arg in ["syntax", "refs"] {
        let d = props[arg]["description"].as_str().unwrap();
        assert!(d.contains("rev:"), "{arg}: {d}");
    }
    assert!(
        props["refs"]["description"]
            .as_str()
            .unwrap()
            .contains("not both")
    );
    // The code: without `refs` and without rev:, default branches only;
    // a rev: term of a query string names the refs instead; both together
    // are refused; outside a query string rev: is text.
    let c = core(Arm::Lean, false);
    let refs = |args: Value| -> Vec<String> {
        let a = call(&c, "search_code", &args);
        let rows = a["ok"]["results"]
            .as_array()
            .unwrap_or_else(|| panic!("{a}"));
        rows.iter()
            .map(|r| r["ref"].as_str().unwrap().to_string())
            .collect()
    };
    let plain = refs(json!({"query": "func", "syntax": "zoekt"}));
    assert!(!plain.is_empty());
    // (`trunk` is the default branch of fixtures/vendorer.)
    let default = |r: &String| r == "refs/heads/main" || r == "refs/heads/trunk";
    assert!(plain.iter().all(default), "{plain:?}");
    let rev = refs(json!({"query": "rev:release-1.0 func", "syntax": "zoekt"}));
    assert!(!rev.is_empty());
    assert!(rev.iter().all(|r| r == "refs/heads/release-1.0"), "{rev:?}");
    let both = call(
        &c,
        "search_code",
        &json!({"query": "rev:release-1.0 func", "syntax": "zoekt", "refs": ["main"]}),
    );
    assert_eq!(outcome(&both), "invalid_argument", "{both}");
    assert_eq!(
        both["err"]["error"]["detail"],
        json!("rev: in the query and the refs parameter are both set")
    );
    assert!(refs(json!({"query": "rev:release-1.0 func"})).is_empty());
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

/// The default arm's schema of `tool` with the constraints that differ on
/// the lean arm, and no other.
fn lean_schema(tool: &str, mut full: Value) -> Value {
    let props = &mut full["properties"];
    props["response_format"]["enum"] = json!(["grouped", "concise", "detailed"]);
    props["response_format"]["default"] = json!("grouped");
    if tool == "search_code" {
        props["lines_per_file"]["type"] = json!(["integer", "null"]);
        props["lines_per_file"]["default"] = json!(5);
    }
    if tool == "glob" {
        assert!(props.get("cursor").is_none());
        props["cursor"] = json!({"type": "string"});
    }
    full
}

#[test]
fn each_lean_schema_is_the_default_arms_without_the_descriptions() {
    for nav in [false, true] {
        let default = toolset(Arm::Default, nav).definitions();
        for d in toolset(Arm::Lean, nav).definitions() {
            let n = name(&d);
            let full = default.iter().find(|f| name(f) == n).unwrap();
            // The import labels of the nav finders are the default arm's
            // alone.
            let mut offered = full["inputSchema"].clone();
            let args = offered["properties"].as_object_mut().unwrap();
            for arg in ["from", "imports"] {
                let had = args.remove(arg).is_some();
                assert_eq!(had, NAV_TOOL_NAMES.contains(&n), "{n}.{arg}");
            }
            assert_eq!(
                without_descriptions(d["inputSchema"].clone()),
                lean_schema(n, without_descriptions(offered)),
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
                    // rule of the default arm's instructions), and the two
                    // that differ on it.
                    "lines_per_file" | "cursor" if was.is_null() => {
                        assert!(lean.is_string(), "{n}.{arg}");
                    }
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

/// `args` in the format both arms have, with every matching line: the calls
/// the two arms answer the same.
fn alike(tool: &str, args: &Value) -> Value {
    let mut a = args.clone();
    if a.get("response_format").is_none() {
        a["response_format"] = json!("concise");
    }
    if tool == "search_code" && a.get("lines_per_file").is_none() {
        a["lines_per_file"] = json!(null);
    }
    a
}

/// A lean answer of `glob` without its cursor, whose hint then is the
/// default arm's again.
fn without_glob_cursor(mut a: Value) -> Value {
    use lanternfish_server::file_tools::GLOB_K_CURSOR_HINT;
    let ok = a.get_mut("ok").and_then(Value::as_object_mut);
    let Some(cursor) = ok.and_then(|o| o.remove("cursor")) else {
        return a;
    };
    let line = format!(
        "cursor: {} (more results: pass it as cursor)\n",
        cursor.as_str().unwrap()
    );
    let was = "more paths matched: raise k, or narrow the pattern";
    let text = a["text"].as_str().unwrap().to_owned();
    assert!(
        text.contains(&line) && text.contains(GLOB_K_CURSOR_HINT),
        "{text}"
    );
    let text = text.replace(&line, "").replace(GLOB_K_CURSOR_HINT, was);
    a["text"] = json!(text);
    let hint = &mut a["ok"]["truncation_reason"]["hint"];
    assert_eq!(hint, GLOB_K_CURSOR_HINT);
    *hint = json!(was);
    a
}

/// In the grouped format, which it has alone, the lean arm's JSON is the
/// default arm's with the number of repositories in scope.
#[test]
fn the_grouped_answers_hold_what_the_default_arms_do() {
    let (lean, default) = (core(Arm::Lean, true), core(Arm::Default, true));
    let mut grouped = 0;
    for (tool, args) in calls() {
        if args.get("response_format").is_some() {
            continue;
        }
        let like = alike(tool, &args);
        let mut mine = like.clone();
        mine["response_format"] = json!("grouped");
        let mut a = call(&lean, tool, &mine);
        let b = call(&default, tool, &like);
        if tool == "glob" && a.pointer("/ok/cursor").is_some() {
            // The cursor's own words are compared in the concise text.
            a["ok"].as_object_mut().unwrap().remove("cursor");
            a["ok"]["truncation_reason"]["hint"] = b["ok"]["truncation_reason"]["hint"].clone();
        }
        let ok = a.get_mut("ok").and_then(Value::as_object_mut);
        let counted = ok.and_then(|o| o.remove("scope_repos"));
        let rows = matches!(tool, "search_code" | "glob") && a.get("ok").is_some();
        assert_eq!(counted.is_some(), rows, "{tool} {args}: {a}");
        // The JSON alone: the text of an error is the error.
        for key in ["ok", "err"] {
            let of = |v: &Value| v.get(key).map(same_run);
            assert_eq!(of(&a), of(&b), "{tool} {args}");
        }
        grouped += usize::from(a.get("ok").is_some());
    }
    assert!(grouped >= 12, "{grouped}");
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
            let args = alike(tool, &args);
            let (a, b) = (call(&lean, tool, &args), call(&default, tool, &args));
            let a = match tool {
                "glob" => without_glob_cursor(a),
                _ => a,
            };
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

// -------------------------------------------------------------------- hints

/// Every tool name a server of some arm can list.
fn every_tool_name() -> Vec<&'static str> {
    tools::TOOL_NAMES
        .into_iter()
        .chain(lanternfish_server::deps::DEPS_TOOL_NAMES)
        .chain(AGENT_TOOL_NAMES)
        .chain(NAV_TOOL_NAMES)
        .chain([OUTLINE])
        .chain(lanternfish_server::history::TOOL_NAMES)
        .collect()
}

/// A walk over the lean arm's tools: [`calls`], then calls that fail (a
/// directory, a missing path, a missing ref, an unknown repository, a file
/// that is not text, a query term that is refused) and calls whose answer
/// is cut or empty. Each with the error code it answers, or `ok`.
fn walk() -> Vec<(&'static str, Value, &'static str)> {
    let zoekt = |q: &str| json!({"query": q, "syntax": "zoekt"});
    let alpha = |path: &str| json!({"repo": "fixtures/alpha", "path": path});
    let edge = |path: &str| json!({"repo": "fixtures/edge", "path": path});
    let mut walk: Vec<(&'static str, Value, &'static str)> = calls()
        .into_iter()
        .map(|(tool, args)| (tool, args, ""))
        .collect();
    walk.extend([
        // A directory, a missing path, a missing ref, an unknown repo.
        ("read_file", alpha("src"), "not_a_file"),
        ("read_file", edge("dir with space"), "not_a_file"),
        ("read_file", alpha("src/none.go"), "unknown_path"),
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "README.md", "ref": "none"}),
            "unknown_ref",
        ),
        ("read_file", edge("README.md"), "unknown_path"),
        (
            "read_file",
            json!({"repo": "fixtures/none", "path": "README.md"}),
            "unknown_repo",
        ),
        // Path-only files, each with its reason.
        ("read_file", edge("link_to_crlf"), "not_text"),
        ("read_file", edge("binary.bin"), "not_text"),
        ("read_file", edge("too_large.txt"), "not_text"),
        ("read_file", edge("assets/model.bin"), "not_text"),
        // A window past the end, a bad window, and a cut one.
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "README.md", "offset": 9999}),
            "invalid_argument",
        ),
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "README.md", "offset": 0}),
            "invalid_argument",
        ),
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "src/main.go", "limit": 2}),
            "ok",
        ),
        ("read_file", edge("empty.txt"), "ok"),
        // Query terms the server refuses, each with a hint.
        (
            "search_code",
            zoekt("author:ann Handler"),
            "unsupported_query",
        ),
        (
            "search_code",
            zoekt("type:commit Handler"),
            "unsupported_query",
        ),
        (
            "search_code",
            zoekt("Rev:main Handler"),
            "unsupported_query",
        ),
        (
            "search_code",
            zoekt("context:global Handler"),
            "unsupported_query",
        ),
        (
            "search_code",
            zoekt("sym:healthHandler"),
            "unsupported_query",
        ),
        ("search_code", zoekt("select:repo Handler"), "ok"),
        ("search_code", zoekt("file:\\.go$"), "invalid_query"),
        ("search_code", zoekt("-Handler"), "invalid_query"),
        (
            "search_code",
            zoekt("repo:alpha@v1.0 Handler"),
            "unsupported_query",
        ),
        ("search_code", zoekt("rev:* Handler"), "unsupported_query"),
        ("search_code", zoekt("(Handler"), "invalid_query"),
        // A missing ref, an unknown repo, an empty answer, cut answers.
        (
            "search_code",
            json!({"query": "Handler", "refs": ["none"]}),
            "ok",
        ),
        (
            "search_code",
            json!({"query": "Handler", "refs": ["*"]}),
            "invalid_ref",
        ),
        ("search_code", json!({"query": "NO_SUCH_TEXT_q9"}), "ok"),
        ("search_code", json!({"query": ""}), "invalid_query"),
        (
            "search_code",
            json!({"query": "e", "k": 1, "per_repo_limit": 1}),
            "ok",
        ),
        (
            "search_code",
            json!({"query": "e", "k": 2, "mode": "files", "refs": ["refs/heads/*"]}),
            "ok",
        ),
        ("search_code", json!({"query": "BINARY_MARKER"}), "ok"),
        (
            "search_code",
            json!({"query": "e", "k": 1, "on_incomplete": "error"}),
            "ok",
        ),
        ("glob", json!({"pattern": "**/*.nothing"}), "ok"),
        ("glob", json!({"pattern": "**/*", "k": 1}), "ok"),
        ("glob", json!({"pattern": "src/**"}), "ok"),
        ("glob", json!({"pattern": "**/*", "refs": ["none"]}), "ok"),
        (
            "glob",
            json!({"pattern": "**/*", "scope": {"repos": ["fixtures/none"]}}),
            "ok",
        ),
        (
            "glob",
            json!({"pattern": "a/**/**b[", "k": 1}),
            "invalid_glob",
        ),
        (
            "glob",
            json!({"pattern": "**/*", "k": 1, "on_incomplete": "error"}),
            "",
        ),
        (
            "list_refs",
            json!({"repo": "fixtures/none"}),
            "unknown_repo",
        ),
        (
            "list_refs",
            json!({"repo": "fixtures/alpha", "glob": "refs/heads/zz*"}),
            "ok",
        ),
        (
            "list_refs",
            json!({"repo": "fixtures/alpha", "glob": "zz*"}),
            "invalid_ref",
        ),
        (
            "list_refs",
            json!({"repo": "fixtures/alpha", "contains_commit": "abc"}),
            "invalid_commit",
        ),
        (
            "list_refs",
            json!({"repo": "fixtures/alpha",
                   "contains_commit": "0123456789abcdef0123456789abcdef01234567"}),
            "",
        ),
        ("list_repos", json!({"match": "zzzz"}), "ok"),
        ("list_repos", json!({"limit": 1}), "ok"),
        ("list_repos", json!({"limit": 0}), "invalid_argument"),
        ("list_repos", json!({"after": "fixtures/zzzz"}), "ok"),
        (
            "lf_nav_definitions",
            json!({"symbol": "noSuchSymbolQ9"}),
            "ok",
        ),
        (
            "lf_nav_definitions",
            json!({"symbol": "healthHandler", "repo": "fixtures/none"}),
            "unknown_repo",
        ),
        (
            "lf_nav_definitions",
            json!({"symbol": "healthHandler", "repo": "fixtures/alpha", "ref": "none"}),
            "unknown_ref",
        ),
        (
            "lf_nav_definitions",
            json!({"symbol": "health handler"}),
            "invalid_argument",
        ),
        (
            "lf_nav_references",
            json!({"symbol": "healthHandler", "scope": "deps_of_repo",
                   "repo": "fixtures/alpha"}),
            "",
        ),
        (
            "lf_nav_references",
            json!({"symbol": "healthHandler", "limit": 1, "refs": ["refs/heads/*"]}),
            "ok",
        ),
        (
            "lf_nav_references",
            json!({"symbol": "healthHandler", "path": "**/*.nothing"}),
            "ok",
        ),
    ]);
    walk
}

/// `ok`, or the error's code.
fn outcome(answer: &Value) -> &str {
    match answer.pointer("/err/error/code") {
        Some(code) => code.as_str().unwrap(),
        None => "ok",
    }
}

/// The walk's answers on `arm`, one call and its answer after the other,
/// tokens replaced ([`same_run`]).
fn walked(arm: Arm, nav: bool) -> Vec<(String, Value)> {
    let c = core(arm, nav);
    let mut unexpected = Vec::new();
    let answers = walk()
        .into_iter()
        .filter(|(tool, ..)| nav || !tool.starts_with("lf_nav_"))
        .map(|(tool, args, want)| {
            let a = call(&c, tool, &args);
            if !want.is_empty() && outcome(&a) != want {
                unexpected.push(format!("{tool} {args}: not {want}: {a:.300}"));
            }
            (format!("{tool} {args}"), a)
        })
        .collect();
    assert!(unexpected.is_empty(), "{arm}:\n{}", unexpected.join("\n"));
    answers
}

#[test]
fn no_answer_of_the_walk_names_a_tool_the_lean_arm_lacks() {
    for nav in [false, true] {
        let names = toolset(Arm::Lean, nav).names();
        let lacked: Vec<&str> = every_tool_name()
            .into_iter()
            .filter(|n| !names.contains(n))
            .collect();
        assert!(lacked.contains(&"list_tree") && lacked.contains(&"explain_query"));
        assert_eq!(lacked.contains(&NAV_TOOL_NAMES[0]), !nav);
        let answers = walked(Arm::Lean, nav);
        let mut seen: Vec<&str> = Vec::new();
        let (mut cut, mut empty, mut hints) = (0, 0, 0);
        for (called, a) in &answers {
            // The whole answer as it is sent: the text, and every string of
            // the envelope or the error (hints, details, skipped entries).
            let sent = a.to_string();
            for n in &lacked {
                assert!(!sent.contains(n), "nav {nav}: {called} names {n}: {a}");
            }
            seen.push(outcome(a));
            hints += usize::from(a.pointer("/err/error/hint").is_some());
            let ok = &a["ok"];
            cut += usize::from(
                ok["complete"] == json!(false)
                    || ok.get("cursor").is_some()
                    || ok["skipped"].as_array().is_some_and(|s| !s.is_empty()),
            );
            empty += usize::from(
                ok["results"].as_array().is_some_and(Vec::is_empty)
                    || a["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("(no results)")),
            );
        }
        // The walk met every kind of answer it is there for.
        for code in [
            "ok",
            "not_a_file",
            "unknown_path",
            "unknown_ref",
            "unknown_repo",
            "not_text",
            "unsupported_query",
            "invalid_argument",
            "incomplete",
        ] {
            assert!(seen.contains(&code), "nav {nav}: no {code} in {seen:?}");
        }
        assert!(
            cut >= 4 && empty >= 3 && hints >= 15,
            "{cut} {empty} {hints}"
        );
    }
}

#[test]
fn the_lean_hints_name_glob_for_what_glob_does() {
    use lanternfish_server::toolset::{
        ARM_HINTS, HINT_COMPARE, HINT_DIRECTORY, HINT_PATH_ONLY, HINT_PATHS, HINT_REV_TOOLS,
    };
    let (lean, default) = (core(Arm::Lean, false), core(Arm::Default, false));
    let zoekt = |q: &str| json!({"query": q, "syntax": "zoekt"});
    let edge = |path: &str| json!({"repo": "fixtures/edge", "path": path});
    // Each hint that names a tool: the call that raises it, as both arms
    // are sent it. Only the hint differs.
    let raised = [
        (HINT_PATHS, "read_file", edge("none.txt")),
        (HINT_PATH_ONLY, "read_file", edge("binary.bin")),
        (HINT_DIRECTORY, "read_file", edge("dir with space")),
        (HINT_COMPARE, "search_code", zoekt("author:ann x")),
        (HINT_REV_TOOLS, "search_code", zoekt("Rev:main x")),
    ];
    assert_eq!(raised.len(), ARM_HINTS.len());
    for (h, tool, args) in &raised {
        let (a, b) = (call(&lean, tool, args), call(&default, tool, args));
        let (at_lean, at_default) = (&a["err"]["error"], &b["err"]["error"]);
        let hint = at_default["hint"].as_str().unwrap();
        assert!(hint.contains(h.with), "{hint}");
        assert_eq!(at_lean["hint"], json!(hint.replace(h.with, h.without)));
        assert!(!at_lean["hint"].as_str().unwrap().contains(h.tool));
        let mut same = at_lean.clone();
        same["hint"] = at_default["hint"].clone();
        assert_eq!(&same, at_default, "{tool} {args}");
        // The text of an error is the error.
        assert_eq!(a["text"], json!(a["err"].to_string()));
    }
    // glob does what the lean wording says of it: the paths of a ref, the
    // files under a directory, and a path-only file with its reason.
    let rows = |args: Value| -> Vec<Value> {
        let a = call(&lean, "glob", &args);
        a["ok"]["results"].as_array().unwrap().clone()
    };
    let in_edge =
        |pattern: &str| rows(json!({"pattern": pattern, "scope": {"repos": ["fixtures/edge"]}}));
    assert!(in_edge("**/*").len() > 10);
    let under = in_edge("dir with space/**");
    assert_eq!(under.len(), 1);
    assert_eq!(under[0]["path"], json!("dir with space/a b.txt"));
    let binary = in_edge("binary.bin");
    assert_eq!(binary[0]["searchable"], json!(false), "{binary:?}");
    assert_eq!(binary[0]["reason"], json!("binary"), "{binary:?}");
}

#[test]
fn the_lean_nav_text_offers_no_scope_that_needs_a_graph() {
    // The arm takes no dependency graph (`Toolset::new` refuses one where
    // `has_deps` is false), so the two graph scopes are always refused.
    assert!(!Arm::Lean.has_deps());
    let c = core(Arm::Lean, true);
    for d in toolset(Arm::Lean, true).definitions() {
        if !NAV_TOOL_NAMES.contains(&name(&d)) {
            continue;
        }
        let props = d["inputSchema"]["properties"].as_object().unwrap();
        // The schema is the default arm's: the values stay listed.
        let scopes = props["scope"]["enum"].as_array().unwrap();
        for scope in ["deps_of_repo", "dependents"] {
            assert!(scopes.contains(&json!(scope)));
            let a = call(
                &c,
                name(&d),
                &json!({"symbol": "healthHandler", "scope": scope, "repo": "fixtures/alpha"}),
            );
            assert_eq!(
                a["err"]["error"]["detail"],
                json!(lanternfish_server::nav::NO_GRAPH),
                "{a}"
            );
            // No text offers it: where it is named, it is as refused.
            assert!(!d["description"].as_str().unwrap().contains(scope));
            for (arg, s) in props {
                let text = s["description"].as_str().unwrap_or("");
                assert!(
                    !text.contains(scope) || (arg == "scope" && text.contains("refused")),
                    "{}.{arg}: {text}",
                    name(&d)
                );
            }
        }
    }
    assert!(!toolset(Arm::Lean, true).instructions().contains("depend"));
}

#[test]
fn the_walk_on_the_default_arm_answers_as_it_did() {
    // Recorded before any hint was worded for the calling arm: the default
    // arm lists every tool a hint names, so nothing it answers moved. The
    // file holds the walk with nav, then the answers that differ without.
    let entry = |(called, a): &(String, Value)| format!("{called}\n{}\n", same_run(a));
    let on: Vec<String> = walked(Arm::Default, true).iter().map(entry).collect();
    let mut text = on.concat();
    text.push_str("-- without nav, where the answer differs --\n");
    let mut same = 0;
    for e in walked(Arm::Default, false).iter().map(entry) {
        if on.contains(&e) {
            same += 1;
        } else {
            text.push_str(&e);
        }
    }
    assert!(same > 50, "{same}");
    check_golden("hint_walk_default.txt", &text);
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
