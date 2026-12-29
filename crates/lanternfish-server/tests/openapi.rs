//! The OpenAPI description (backlog R14): generated from the toolset,
//! pinned per combination, and checked against what the server lists and
//! answers.
//!
//! - **Goldens.** `tests/golden/openapi_default.json`,
//!   `openapi_default_nav.json` and `openapi_deps1.json` (a frozen arm) are
//!   the printed document, compared byte for byte with the in-process
//!   document; the binary's `openapi` subcommand is compared with the
//!   in-process document too (not the files, which blessing rewrites). Changing one needs
//!   `LANTERNFISH_BLESS=1 cargo test -p lanternfish-server --test openapi`,
//!   the same mechanism as the tool-list goldens.
//! - **The same tools as `tools/list`.** For every arm, with and without
//!   navigation, the `/v1/tools` paths are exactly the listed tools and
//!   each request schema is the `inputSchema` the MCP handler of the same
//!   toolset lists (through rmcp's `Tool`, not the generator's input).
//! - **Structure** without a network: the required OpenAPI fields, every
//!   `$ref` resolves, every response has a description, the printed bytes
//!   are deterministic and canonical.
//! - **Honest bodies.** Real answers of a running server (a tool answer,
//!   tool errors, the 401, the origin 403, the 413, `/v1/identity`'s
//!   refusal, `/api/search`, the not-ready 503) and the `/api/search`
//!   goldens validate against the documented schema of their operation
//!   and status.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/golden.rs"]
mod golden;
#[path = "support/web.rs"]
mod web;

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, OnceLock};

use golden::{canonical, check_golden};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::http::{HttpConfig, NotReadyMcp, not_ready_router};
use lanternfish_server::openapi::{self, CONDITIONAL, describe, describe_text};
use lanternfish_server::toolset::{ARMS, Arm, Toolset};
use rmcp::ServerHandler;
use serde_json::{Value, json};
use web::*;

// ---- fixtures ---------------------------------------------------------------

/// A small dependency graph, built once: the deps arms refuse to
/// construct without one (their definitions do not depend on it).
fn graph() -> &'static Path {
    static G: OnceLock<(tempfile::TempDir, std::path::PathBuf)> = OnceLock::new();
    let (_, p) = G.get_or_init(|| {
        let dir = crate::web::dirs::static_tempdir();
        let m = corpus::make_corpus(
            &dir.path().join("repos"),
            "openapi",
            vec![(
                "h/o/r",
                "main",
                vec![("main", vec![("go.mod", "module h/o/r\n\ngo 1.22\n".into())])],
            )],
        );
        let p = corpus::build_graph(&m, &dir.path().join("deps.db"));
        (dir, p)
    });
    p
}

/// Every toolset a server can serve: each arm, nav off and (where the arm
/// takes it) on.
fn all_toolsets() -> Vec<(String, Toolset)> {
    let mut v = Vec::new();
    for arm in ARMS {
        let deps = arm.has_deps().then(|| DepsDb::open(graph()).unwrap());
        let t = Toolset::new(arm, deps).unwrap();
        v.push((format!("{arm}"), t.clone()));
        if let Ok(on) = t.with_nav(true) {
            v.push((format!("{arm}+nav"), on));
        }
    }
    v
}

fn toolset(arm: Arm, nav: bool) -> Toolset {
    let deps = arm.has_deps().then(|| DepsDb::open(graph()).unwrap());
    Toolset::new(arm, deps).unwrap().with_nav(nav).unwrap()
}

fn golden_text(name: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden")
            .join(name),
    )
    .unwrap()
}

// ---- goldens -----------------------------------------------------------------

/// SHA-256 of `openapi_deps1.json` and `openapi_default.json`, pinned so
/// that blessing alone cannot rewrite them.
///
/// - `openapi_deps1.json` as it was before R67 (`56f59e7a`): a frozen
///   evaluation arm never changes (D44 item 2), except `info.version`,
///   which follows the workspace version (D105); the test below
///   checks that everything else is still the pre-R67 document.
/// - `openapi_default.json` as it was before R67, R67 adding nothing the
///   default arm without nav can emit, until R92 (D97) changed the default
///   arm's contract on purpose (`on_incomplete` and the 422 `incomplete`
///   error). The default arm is not frozen (D44 item 1), so its pin moves
///   only with a recorded decision; this is D97's document, with
///   the workspace's `info.version` (D105) and `query_note` in `ToolAnswer` and in
///   the tool error (R212).
const PRE_R67_OPENAPI_SHA256: [(Arm, &str, &str); 2] = [
    (
        Arm::Deps1,
        "openapi_deps1.json",
        // Pre-R67, version 0.1.0: b7ff4b75cbbe37a8f88a098e7c42087744243b1eceaa05047607ceef681e74f9
        // (D105: only info.version moved, to 0.2.0: 92e856db29890f23894bbd8496bfbe2b536d6f313df83501180db5673a99e1a4;
        // then to 0.2.1: 6bfa73f45d6dde1e3a7d7db39052c8e910eb4c7b44f6c99da455ec6e7d977d57;
        // then to 0.2.2)
        "ab618f31b4e1261da88d537dcec530752c14af7000ceab0bac688a691ee02c97",
    ),
    (
        Arm::Default,
        "openapi_default.json",
        // Pre-R67 (and pre-R92): 2a7f43df9bd487ef5c34a0372e3262ee40daa27c58f05d8d91cbb9146dce9dee
        // D97, version 0.1.0: 44426574a074c2a7a7b2af6a2a17fc3d65f65492a7c5b4d637feec3d4aba02aa
        // D105, only info.version moved, to 0.2.0: 241c23cffbc9d831b3d0d03737433852b1055afa9397ecf994a1ab098d2762f9
        // Then only ToolAnswer's `query_note` was added: 9c2a91f47c6f3e32aff2989718744a7af798fb33e08a024de6abc64d7ecbc9cc
        // Then only the tool error's `query_note` was added: f75c0b915fef3b9d938b2277e94345950e2382478e2aec8bd86358132ecf918f
        // Then only info.version moved, to 0.2.1: 7996ca2b80e328868d8fed37da045b1ea1d1b62947d096d6ff88dc726134e523
        // (then only info.version moved, to 0.2.2)
        "f3ee7f665dcf39f940e7f11071346075bbf2b82e7a6f7fa92ff9cda5c1ccf8a3",
    ),
];

#[test]
fn the_pre_r67_documents_are_byte_identical_to_their_pins() {
    use sha2::{Digest, Sha256};
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    for (arm, file, want) in PRE_R67_OPENAPI_SHA256 {
        let text = describe_text(&toolset(arm, false));
        assert_eq!(hex(&Sha256::digest(text.as_bytes())), want, "{file}");
        assert_eq!(golden_text(file), text, "{file}");
    }
}

/// The frozen deps1 arm's document, with `info.version` put back to 0.1.0,
/// is still byte for byte the pre-R67 one (D44 item 2, D105): a version
/// bump moves that one string and nothing the arm's tools, parameters or
/// answers say.
#[test]
fn the_frozen_deps1_document_differs_from_its_pre_r67_pin_only_in_the_version() {
    use sha2::{Digest, Sha256};
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let text = describe_text(&toolset(Arm::Deps1, false));
    let line = format!("\n    \"version\": \"{}\",\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(text.matches(&line).count(), 1, "one info.version line");
    let back = text.replace(&line, "\n    \"version\": \"0.1.0\",\n");
    assert_eq!(
        hex(&Sha256::digest(back.as_bytes())),
        "b7ff4b75cbbe37a8f88a098e7c42087744243b1eceaa05047607ceef681e74f9"
    );
}

/// Each arm's `ToolAnswer` `order` enum is exactly the orders that arm
/// can emit (R67), told from its tools: `canonical` and `rank` on every
/// arm (the UI's own calls may ask for `rank` on any arm, ranking §8.6),
/// `nav_role` only where the `lf_nav_*` tools are served.
#[test]
fn each_arms_order_enum_is_the_orders_it_emits() {
    for arm in ARMS {
        for nav in [false, true] {
            if nav && arm.is_frozen() {
                continue;
            }
            let set = toolset(arm, nav);
            let doc = describe(&set);
            let listed: Vec<&str> =
                doc["components"]["schemas"]["ToolAnswer"]["properties"]["order"]["enum"]
                    .as_array()
                    .expect("an order enum")
                    .iter()
                    .map(|v| v.as_str().unwrap())
                    .collect();
            let serves_nav = set.names().iter().any(|n| n.starts_with("lf_nav_"));
            let mut emitted = vec!["canonical", "rank"];
            if serves_nav {
                emitted.push("nav_role");
            }
            assert_eq!(listed, emitted, "{arm} nav={nav}");
            assert_eq!(set.orders(), emitted, "{arm} nav={nav}");
        }
    }
}

/// Every arm that is not frozen documents `query_note`; a frozen arm's
/// document stays as it was (D44 item 2).
#[test]
fn tool_answer_documents_query_note_except_on_frozen_arms() {
    for (name, set) in all_toolsets() {
        let doc = describe(&set);
        let schemas = &doc["components"]["schemas"];
        let note = &schemas["ToolAnswer"]["properties"]["query_note"];
        if set.arm().is_frozen() {
            assert!(note.is_null(), "{name}: {note}");
        } else {
            assert_eq!(note["type"], json!("string"), "{name}");
            assert!(note["description"].is_string(), "{name}");
        }
        // A refusal has it where an answer can be refused as incomplete.
        let error = &schemas["ToolError"]["properties"];
        assert!(error["code"].is_object(), "{name}: {error}");
        let refuses = set.arm().offers_on_incomplete();
        assert_eq!(error["query_note"].is_object(), refuses, "{name}");
    }
}

#[test]
fn the_pinned_combinations_match_their_goldens() {
    check_golden(
        "openapi_default.json",
        &describe_text(&toolset(Arm::Default, false)),
    );
    check_golden(
        "openapi_default_nav.json",
        &describe_text(&toolset(Arm::Default, true)),
    );
    check_golden(
        "openapi_deps1.json",
        &describe_text(&toolset(Arm::Deps1, false)),
    );
    // History (design history §7.3, R14 entries, S4): the default arm with
    // history on, without and with nav. New goldens; every one above is
    // unchanged by history.
    check_golden(
        "openapi_default_history.json",
        &describe_text(&history_toolset(false)),
    );
    check_golden(
        "openapi_default_nav_history.json",
        &describe_text(&history_toolset(true)),
    );
}

fn history_toolset(nav: bool) -> Toolset {
    toolset(Arm::Default, nav).with_history(true).unwrap()
}

/// R14 for history: the five history operations, and nothing else, carry
/// `x-lanternfish-conditional: history`; the surface says `history: true`;
/// with nav on too, nav's operations keep their own mark.
#[test]
fn history_tools_are_marked_conditional_and_nothing_else_is() {
    for nav in [false, true] {
        let doc = describe(&history_toolset(nav));
        assert_eq!(doc["info"]["x-lanternfish-surface"]["history"], json!(true));
        let without = describe(&toolset(Arm::Default, nav));
        assert!(
            without["info"]["x-lanternfish-surface"]
                .get("history")
                .is_none()
        );
        let mut marked = Vec::new();
        for name in tool_paths(&doc) {
            let path = format!("/v1/tools/{name}");
            let name = name.as_str();
            let op = &doc["paths"][&path]["post"];
            let cond = op.get("x-lanternfish-conditional").and_then(Value::as_str);
            if lanternfish_server::history::TOOL_NAMES.contains(&name) {
                assert!(cond.is_some_and(|c| c.starts_with("history:")), "{name}");
                marked.push(name.to_string());
            } else {
                assert!(!cond.is_some_and(|c| c.starts_with("history:")), "{name}");
                let mut base = op.clone();
                if matches!(name, "search_code" | "explain_query") {
                    let args = ["history", "author", "message", "before", "after"];
                    for key in args {
                        let cond = base[openapi::CONDITIONAL_ARGUMENTS]
                            .as_object_mut()
                            .unwrap()
                            .remove(key);
                        assert_eq!(cond, Some(json!(openapi::COND_HISTORY)), "{name}.{key}");
                        let props = &mut base["requestBody"]["content"]["application/json"]["schema"]
                            ["properties"];
                        assert!(
                            props.as_object_mut().unwrap().remove(key).is_some(),
                            "{name}.{key}"
                        );
                    }
                }
                assert_eq!(base, without["paths"][&path]["post"], "{name}");
            }
        }
        marked.sort();
        let mut want = lanternfish_server::history::TOOL_NAMES.to_vec();
        want.sort();
        assert_eq!(marked, want);
        assert_eq!(want.len(), 5);
    }
}

#[test]
fn the_cli_prints_the_in_process_document() {
    // Compared with `describe_text`, not with the golden files, which the
    // golden test rewrites under LANTERNFISH_BLESS=1.
    let bin = env!("CARGO_BIN_EXE_lanternfish-server");
    let g = graph().to_str().unwrap().to_string();
    for (args, want) in [
        (vec!["openapi"], toolset(Arm::Default, false)),
        (vec!["openapi", "--nav"], toolset(Arm::Default, true)),
        (vec!["openapi", "--history"], history_toolset(false)),
        (vec!["openapi", "--nav", "--history"], history_toolset(true)),
        (
            vec!["openapi", "--arm", "deps1", "--deps-db", g.as_str()],
            toolset(Arm::Deps1, false),
        ),
        (
            vec!["openapi", "--arm", "search"],
            toolset(Arm::Search, false),
        ),
    ] {
        let out = Command::new(bin).args(&args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            describe_text(&want),
            "{args:?}"
        );
    }
    // Refused exactly where `serve` refuses the same flags.
    for args in [
        vec![
            "openapi",
            "--arm",
            "deps1",
            "--nav",
            "--deps-db",
            g.as_str(),
        ],
        vec!["openapi", "--arm", "deps1"],
        vec!["openapi", "--arm", "search", "--deps-db", g.as_str()],
        vec![
            "openapi",
            "--arm",
            "search_ranked1",
            "--rank-enabled",
            "false",
        ],
        vec!["openapi", "--arm", "search", "--rank-eval-variants", "true"],
    ] {
        let out = Command::new(bin).args(&args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
}

/// The documents leave every existing golden as it was: the tool schemas
/// they carry are the frozen files' own.
#[test]
fn request_schemas_are_the_frozen_tool_lists() {
    for (arm, nav, file) in [
        (Arm::Default, false, "tools_list.json"),
        (Arm::Default, true, "tools_list_default_nav.json"),
        (Arm::Deps1, false, "tools_list_deps1.json"),
        (Arm::Search, false, "tools_list_search.json"),
    ] {
        let listed: Value = serde_json::from_str(&golden_text(file)).unwrap();
        let doc = describe(&toolset(arm, nav));
        let tools = listed["tools"].as_array().unwrap();
        assert_eq!(tool_paths(&doc).len(), tools.len(), "{file}");
        for t in tools {
            let name = t["name"].as_str().unwrap();
            assert_eq!(
                canonical(request_schema(&doc, name)),
                canonical(&t["inputSchema"]),
                "{file}: {name}"
            );
        }
    }
}

// ---- the same tools as tools/list ------------------------------------------

fn tool_paths(doc: &Value) -> Vec<String> {
    doc["paths"]
        .as_object()
        .unwrap()
        .keys()
        .filter_map(|p| p.strip_prefix("/v1/tools/").map(str::to_string))
        .collect()
}

fn request_schema<'a>(doc: &'a Value, tool: &str) -> &'a Value {
    &doc["paths"][format!("/v1/tools/{tool}")]["post"]["requestBody"]["content"]["application/json"]
        ["schema"]
}

#[test]
fn every_surface_documents_exactly_its_tools_list() {
    let all = all_toolsets();
    // 14 arms; nav on the six live ones that take it, `lean` among them
    // (the eight frozen arms refuse it).
    assert_eq!(all.len(), 14 + 6);
    for (what, t) in all {
        let doc = describe(&t);
        let mcp = NotReadyMcp::new(Arc::new(t.clone()));
        let mut want: Vec<String> = t.names().iter().map(|s| s.to_string()).collect();
        want.sort();
        let mut got = tool_paths(&doc);
        got.sort();
        assert_eq!(got, want, "{what}");
        for name in t.names() {
            let listed = mcp.get_tool(name).unwrap();
            let listed = serde_json::to_value(&listed).unwrap();
            assert_eq!(
                canonical(request_schema(&doc, name)),
                canonical(&listed["inputSchema"]),
                "{what}: {name}"
            );
            let op = &doc["paths"][format!("/v1/tools/{name}")]["post"];
            assert_eq!(op["operationId"], json!(name), "{what}");
            assert_eq!(op["description"], listed["description"], "{what}: {name}");
            // Navigation tools, and only they, are conditional.
            let base = t.clone().with_nav(false).unwrap();
            assert_eq!(
                op.get(CONDITIONAL).is_some(),
                !base.contains(name),
                "{what}: {name}"
            );
        }
        let surface = &doc["info"]["x-lanternfish-surface"];
        assert_eq!(surface["arm"], json!(t.arm().as_str()), "{what}");
        assert_eq!(surface["nav"], json!(t.has_nav()), "{what}");
        structure(&what, &doc);
    }
    // rank_eval is never advertised, so never documented (tools/list
    // omits it on every surface).
    let doc = describe(&toolset(Arm::Default, true));
    assert!(!doc.to_string().contains("rank_eval"));
}

// ---- structure ---------------------------------------------------------------

/// The value at a local JSON pointer (`#/a/b`).
fn resolve<'a>(doc: &'a Value, r: &str) -> Option<&'a Value> {
    doc.pointer(r.strip_prefix('#')?)
}

fn refs(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                if k == "$ref" {
                    out.push(x.as_str().unwrap().to_string());
                } else {
                    refs(x, out);
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| refs(x, out)),
        _ => {}
    }
}

fn structure(what: &str, doc: &Value) {
    assert_eq!(doc["openapi"], json!("3.1.0"), "{what}");
    assert!(doc["info"]["title"].is_string(), "{what}");
    assert_eq!(
        doc["info"]["version"],
        json!(env!("CARGO_PKG_VERSION")),
        "{what}"
    );
    assert!(doc["paths"].is_object(), "{what}");
    assert_eq!(
        doc["components"]["securitySchemes"]["bearer"],
        json!({"type": "http", "scheme": "bearer",
               "description": doc["components"]["securitySchemes"]["bearer"]["description"]}),
        "{what}"
    );
    assert_eq!(doc["security"], json!([{"bearer": []}]), "{what}");
    let mut rs = Vec::new();
    refs(doc, &mut rs);
    assert!(rs.len() > 10, "{what}");
    for r in &rs {
        assert!(r.starts_with("#/components/"), "{what}: {r}");
        assert!(resolve(doc, r).is_some(), "{what}: unresolved {r}");
    }
    for (path, item) in doc["paths"].as_object().unwrap() {
        assert!(path.starts_with('/'), "{what}: {path}");
        for (method, op) in item.as_object().unwrap() {
            assert!(["get", "post"].contains(&method.as_str()), "{what}: {path}");
            assert!(op["operationId"].is_string(), "{what}: {path}");
            assert!(op["summary"].is_string(), "{what}: {path}");
            let responses = op["responses"].as_object().unwrap();
            assert!(responses.contains_key("200"), "{what}: {path}");
            for (status, r) in responses {
                assert!(
                    status == "default" || status.parse::<u16>().is_ok(),
                    "{what}: {path} {status}"
                );
                let r = match r.get("$ref") {
                    Some(x) => resolve(doc, x.as_str().unwrap()).unwrap(),
                    None => r,
                };
                assert!(r["description"].is_string(), "{what}: {path} {status}");
            }
        }
    }
    let mut ids = std::collections::BTreeSet::new();
    for item in doc["paths"].as_object().unwrap().values() {
        for op in item.as_object().unwrap().values() {
            assert!(
                ids.insert(op["operationId"].as_str().unwrap()),
                "{what}: {op}"
            );
        }
    }
    // Only /healthz is unauthenticated.
    for (path, item) in doc["paths"].as_object().unwrap() {
        for op in item.as_object().unwrap().values() {
            assert_eq!(
                op.get("security") == Some(&json!([])),
                path == "/healthz",
                "{what}: {path}"
            );
            if path != "/healthz" {
                assert!(op["responses"]["401"].is_object(), "{what}: {path}");
            }
        }
    }
}

#[test]
fn the_document_is_deterministic_and_canonical() {
    for (what, t) in all_toolsets() {
        let a = describe_text(&t);
        assert_eq!(a, describe_text(&t), "{what}");
        let parsed: Value = serde_json::from_str(&a).unwrap();
        let mut again = serde_json::to_string_pretty(&canonical(&parsed)).unwrap();
        again.push('\n');
        assert_eq!(a, again, "{what}: keys not sorted");
    }
}

#[test]
fn conditional_routes_name_their_condition() {
    let doc = describe(&Toolset::default());
    let p = &doc["paths"];
    assert_eq!(
        p["/v1/identity"]["get"][CONDITIONAL],
        json!(openapi::COND_IDENTITY)
    );
    assert_eq!(
        p["/api/search"]["post"]["responses"]["404"][CONDITIONAL],
        json!(openapi::COND_BACKEND)
    );
    assert_eq!(
        doc["components"]["responses"]["Unauthorized"]["headers"]["WWW-Authenticate"][CONDITIONAL],
        json!(openapi::COND_OIDC)
    );
    assert!(
        p["/mcp"]["post"]["description"]
            .as_str()
            .unwrap()
            .contains(openapi::MCP_SPEC_URL)
    );
    // order is conditional on ranked order, on the operation (the request
    // schema stays the advertised one).
    for tool in ["search_code", "explain_query"] {
        assert_eq!(
            p[format!("/v1/tools/{tool}")]["post"][openapi::CONDITIONAL_ARGUMENTS],
            json!({"order": openapi::COND_RANK}),
            "{tool}"
        );
    }
    assert!(
        p["/v1/tools/glob"]["post"]
            .get(openapi::CONDITIONAL_ARGUMENTS)
            .is_none()
    );
    // Frozen arms have no order argument, so no marker.
    let frozen = describe(&toolset(Arm::Search, false));
    assert!(!frozen.to_string().contains(openapi::CONDITIONAL_ARGUMENTS));
    // The description names what it does not describe.
    let d = doc["info"]["description"].as_str().unwrap();
    for omitted in ["/auth/callback", "RFC 9728", "/readyz"] {
        assert!(d.contains(omitted), "{omitted}");
    }
    // The operator listener is a different listener: not described.
    assert!(p.get("/readyz").is_none());
    assert!(p.get("/metrics").is_none());
}

// ---- honest bodies -----------------------------------------------------------

/// A JSON Schema subset, enough for the document's own schemas: `$ref`,
/// `allOf`, `oneOf`, `type`, `enum`, `const`, `properties`, `required`,
/// `additionalProperties`, `items`. Errors name the path.
fn validate(doc: &Value, s: &Value, v: &Value, at: &str) -> Result<(), String> {
    if let Some(r) = s.get("$ref") {
        let t = resolve(doc, r.as_str().unwrap()).ok_or(format!("{at}: bad $ref"))?;
        return validate(doc, t, v, at);
    }
    if let Some(all) = s.get("allOf").and_then(Value::as_array) {
        for x in all {
            validate(doc, x, v, at)?;
        }
    }
    if let Some(one) = s.get("oneOf").and_then(Value::as_array) {
        let ok = one
            .iter()
            .filter(|x| validate(doc, x, v, at).is_ok())
            .count();
        if ok != 1 {
            return Err(format!("{at}: {ok} oneOf branches match {v}"));
        }
    }
    if let Some(t) = s.get("type") {
        let types: Vec<&str> = match t {
            Value::String(x) => vec![x.as_str()],
            Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        let is = |ty: &str| match ty {
            "object" => v.is_object(),
            "array" => v.is_array(),
            "string" => v.is_string(),
            "integer" => v.is_i64() || v.is_u64(),
            "number" => v.is_number(),
            "boolean" => v.is_boolean(),
            "null" => v.is_null(),
            _ => false,
        };
        if !types.iter().any(|ty| is(ty)) {
            return Err(format!("{at}: {v} is not {t}"));
        }
    }
    if let Some(e) = s.get("enum").and_then(Value::as_array)
        && !e.contains(v)
    {
        return Err(format!("{at}: {v} not in {e:?}"));
    }
    if let Some(c) = s.get("const")
        && c != v
    {
        return Err(format!("{at}: {v} is not {c}"));
    }
    if let Some(o) = v.as_object() {
        let props = s.get("properties").and_then(Value::as_object);
        if let Some(req) = s.get("required").and_then(Value::as_array) {
            for r in req {
                if !o.contains_key(r.as_str().unwrap()) {
                    return Err(format!("{at}: missing {r}"));
                }
            }
        }
        for (k, x) in o {
            match props.and_then(|p| p.get(k)) {
                Some(ps) => validate(doc, ps, x, &format!("{at}.{k}"))?,
                None if s.get("additionalProperties") == Some(&json!(false)) => {
                    return Err(format!("{at}: unexpected {k}"));
                }
                None => {}
            }
        }
    }
    if let (Some(a), Some(items)) = (v.as_array(), s.get("items")) {
        for (i, x) in a.iter().enumerate() {
            validate(doc, items, x, &format!("{at}[{i}]"))?;
        }
    }
    Ok(())
}

/// The documented schema of `path`'s `method` answer `status`.
fn response_schema<'a>(doc: &'a Value, path: &str, method: &str, status: u16) -> &'a Value {
    let mut r = &doc["paths"][path][method]["responses"][status.to_string()];
    if let Some(x) = r.get("$ref") {
        r = resolve(doc, x.as_str().unwrap()).unwrap();
    }
    assert!(r.is_object(), "{method} {path}: {status} is not documented");
    &r["content"]["application/json"]["schema"]
}

fn check_body(doc: &Value, path: &str, method: &str, status: u16, body: &[u8]) {
    let v: Value = serde_json::from_slice(body)
        .unwrap_or_else(|e| panic!("{path} {status}: {e}: {}", String::from_utf8_lossy(body)));
    let s = response_schema(doc, path, method, status);
    validate(doc, s, &v, "$").unwrap_or_else(|e| panic!("{method} {path} {status}: {e}"));
}

#[test]
fn the_validator_refuses_what_it_should() {
    let doc = describe(&Toolset::default());
    let s = response_schema(&doc, "/v1/tools/search_code", "post", 400);
    // A code mapped to another status.
    assert!(validate(&doc, s, &json!({"error": {"code": "overloaded"}}), "$").is_err());
    assert!(
        validate(
            &doc,
            s,
            &json!({"error": {"code": "unknown_repo", "x": 1}}),
            "$"
        )
        .is_err()
    );
    assert!(validate(&doc, s, &json!({"error": {"code": "unknown_repo"}}), "$").is_ok());
    let r = response_schema(&doc, "/api/search", "post", 200);
    assert!(validate(&doc, r, &json!({"Result": {}}), "$").is_err());
}

#[test]
fn a_running_server_answers_as_documented() {
    let srv = serve(core(), tokens(), None, |_| {});
    let doc = describe(&Toolset::default());
    let auth = format!("Bearer {ALICE}");
    let h: Vec<(&str, &str)> = vec![
        ("Host", srv.host.as_str()),
        ("Content-Type", "application/json"),
        ("Authorization", auth.as_str()),
    ];
    let call =
        |path: &str, body: &[u8], hs: &[(&str, &str)]| raw(&srv.addr, "POST", path, hs, body);
    let mut seen = std::collections::BTreeSet::new();
    let mut answered = std::collections::BTreeSet::new();
    // A tool answer, every tool, and tool errors.
    for (tool, args, want) in [
        ("search_code", json!({"query": "healthHandler"}), 200),
        ("list_repos", json!({}), 200),
        ("list_refs", json!({"repo": "fixtures/alpha"}), 200),
        (
            "glob",
            json!({"pattern": "**/*.go", "refs": ["refs/**"]}),
            200,
        ),
        (
            "list_tree",
            json!({"repo": "fixtures/alpha", "depth": 2}),
            200,
        ),
        (
            "compare_revisions",
            json!({"repo": "fixtures/alpha", "base": "v0.9", "head": "feature-x", "k": 1}),
            200,
        ),
        (
            "where_else",
            json!({"target": {"file": {"repo": "fixtures/alpha", "path": "src/main.go"}}}),
            200,
        ),
        ("explain_query", json!({"query": "healthHandler"}), 200),
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "README.md"}),
            200,
        ),
        (
            "read_file",
            json!({"repo": "fixtures/nope", "path": "README.md"}),
            400,
        ),
        ("search_code", json!({"query": "x", "k": 0}), 400),
        (
            "search_code",
            json!({"query": "x", "snapshot": "lfs1.garbage"}),
            409,
        ),
    ] {
        let path = format!("/v1/tools/{tool}");
        let r = call(&path, args.to_string().as_bytes(), &h);
        assert_eq!(
            r.status,
            want,
            "{tool} {args}: {}",
            String::from_utf8_lossy(&r.body)
        );
        check_body(&doc, &path, "post", r.status, &r.body);
        seen.insert(r.status);
        if r.status == 200 {
            answered.insert(tool);
        }
    }
    // Not a JSON object.
    let r = call("/v1/tools/search_code", b"[1]", &h);
    assert_eq!(r.status, 400);
    check_body(&doc, "/v1/tools/search_code", "post", 400, &r.body);
    // Over the body limit.
    let big = vec![b' '; lanternfish_server::http::MAX_BODY_BYTES + 1];
    let r = call("/v1/tools/search_code", &big, &h);
    assert_eq!(r.status, 413);
    check_body(&doc, "/v1/tools/search_code", "post", 413, &r.body);
    // An unknown tool: the mapped 404 (documented on every tool path).
    let r = call("/v1/tools/no_such_tool", b"{}", &h);
    assert_eq!(r.status, 404);
    check_body(&doc, "/v1/tools/search_code", "post", 404, &r.body);
    // The 401 and the origin 403.
    let r = call("/v1/tools/search_code", b"{}", &h[..2]);
    assert_eq!(r.status, 401);
    check_body(&doc, "/v1/tools/search_code", "post", 401, &r.body);
    let mut ho = h.clone();
    ho.push(("Origin", "https://evil.example.test"));
    let r = call("/v1/tools/search_code", b"{}", &ho);
    assert_eq!(r.status, 403);
    check_body(&doc, "/v1/tools/search_code", "post", 403, &r.body);
    // /v1/identity: this server has no identity info, so the refusal.
    let r = raw(&srv.addr, "GET", "/v1/identity", &h, b"");
    assert_eq!(r.status, 404);
    check_body(&doc, "/v1/identity", "get", 404, &r.body);
    // /api/search: an answer and a refusal.
    let q = json!({"Q": "healthHandler", "Opts": {"MaxDocDisplayCount": 0}});
    let r = call("/api/search", q.to_string().as_bytes(), &h);
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    check_body(&doc, "/api/search", "post", 200, &r.body);
    let q = json!({"Q": "x", "Opts": {"ChunkMatches": true}});
    let r = call("/api/search", q.to_string().as_bytes(), &h);
    assert_eq!(r.status, 400);
    check_body(&doc, "/api/search", "post", 400, &r.body);
    // /healthz is plain text, from the documented words.
    let r = raw(&srv.addr, "GET", "/healthz", &h[..1], b"");
    assert_eq!(r.status, 200);
    let words = &doc["paths"]["/healthz"]["get"]["responses"]["200"]["content"]["text/plain"]["schema"]
        ["enum"];
    assert!(
        words
            .as_array()
            .unwrap()
            .contains(&json!(String::from_utf8_lossy(&r.body)))
    );
    // /mcp: a notification is accepted with 202; GET is 405 (documented
    // under `default`).
    let mut hm = h.clone();
    hm.push(("Accept", "application/json, text/event-stream"));
    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let r = call("/mcp", note.to_string().as_bytes(), &hm);
    assert_eq!(r.status, 202, "{}", String::from_utf8_lossy(&r.body));
    let mcp = &doc["paths"]["/mcp"]["post"]["responses"];
    assert!(mcp["202"].is_object());
    let r = raw(&srv.addr, "GET", "/mcp", &hm, b"");
    assert_eq!(r.status, 405);
    assert!(
        mcp["default"]["description"]
            .as_str()
            .unwrap()
            .contains("405")
    );
    assert!(seen.contains(&200) && seen.contains(&400) && seen.contains(&409));
    // Every tool of the default arm answered once.
    assert_eq!(answered.len(), lanternfish_server::tools::TOOL_NAMES.len());
}

#[test]
fn the_api_search_goldens_answer_as_documented() {
    let doc = describe(&Toolset::default());
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/api_search");
    let mut n = 0;
    for e in std::fs::read_dir(dir).unwrap() {
        let text = std::fs::read_to_string(e.unwrap().path()).unwrap();
        let (status, body) = text.split_once('\n').unwrap();
        check_body(
            &doc,
            "/api/search",
            "post",
            status.parse().unwrap(),
            body.trim_end().as_bytes(),
        );
        n += 1;
    }
    assert_eq!(n, 4);
}

#[test]
fn a_server_that_is_not_ready_answers_as_documented() {
    let app = not_ready_router(Toolset::default(), tokens(), &HttpConfig::default());
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    let doc = describe(&Toolset::default());
    let auth = format!("Bearer {ALICE}");
    let h = [("Host", "127.0.0.1"), ("Authorization", auth.as_str())];
    let r = raw(&addr, "POST", "/v1/tools/search_code", &h, b"{}");
    assert_eq!(r.status, 503);
    check_body(&doc, "/v1/tools/search_code", "post", 503, &r.body);
    let r = raw(&addr, "GET", "/v1/identity", &h, b"");
    assert_eq!(r.status, 503);
    check_body(&doc, "/v1/identity", "get", 503, &r.body);
    let r = raw(&addr, "POST", "/api/search", &h, br#"{"Q": "x"}"#);
    assert_eq!(r.status, 503);
    check_body(&doc, "/api/search", "post", 503, &r.body);
    let r = raw(&addr, "GET", "/healthz", &h[..1], b"");
    assert_eq!(r.status, 503);
    let words = &doc["paths"]["/healthz"]["get"]["responses"]["503"]["content"]["text/plain"]["schema"]
        ["enum"];
    assert!(
        words
            .as_array()
            .unwrap()
            .contains(&json!(String::from_utf8_lossy(&r.body)))
    );
}

/// What only the lean arm's agents are sent, the number of repositories in
/// scope and `glob`'s cursor, is described in its document and in no other.
#[test]
fn the_lean_document_alone_describes_the_lean_answers() {
    for (what, t) in all_toolsets() {
        let doc = describe(&t);
        let lean = t.arm() == Arm::Lean;
        let answer = &doc["components"]["schemas"]["ToolAnswer"]["properties"];
        assert_eq!(answer.get("scope_repos").is_some(), lean, "{what}");
        for key in ["before", "cursor"] {
            let says = answer[key]["description"].as_str().unwrap();
            assert!(says.contains("search_code"), "{what}: {says}");
            assert_eq!(says.contains("glob"), lean, "{what}: {says}");
        }
        let glob = &request_schema(&doc, "glob")["properties"];
        assert_eq!(glob.get("cursor").is_some(), lean, "{what}");
    }
}
