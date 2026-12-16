//! The default toolset golden files (design §17.7, slice G; as built §21; D44).
//!
//! `tests/golden/tools_list.json` is the `tools/list` result and
//! `tests/golden/instructions.txt` the `initialize` instructions. Both are
//! compared **byte for byte** (after sorting object keys, so a serializer's
//! field order is not part of the freeze) with what the server lists, here
//! in process and in `e2e.rs` over MCP from the binary.
//!
//! Changing either needs `LANTERNFISH_BLESS=1 cargo test -p
//! lanternfish-server --test tools_list --test e2e --test nav_tools --test
//! openapi`, so a change to what agents see is always deliberate and
//! visible in review. The OpenAPI goldens (`openapi_*.json`, R14) carry
//! every tool's description and input schema, so they move with any
//! tool-list golden. The default
//! toolset is not frozen (D44); the evaluation arms are.

#[path = "support/golden.rs"]
mod golden;

use golden::{check_golden, tools_text};
use lanternfish_server::http::McpHandler;
use lanternfish_server::tools;
use serde_json::{Value, json};

#[test]
fn tools_list_matches_the_golden_file() {
    let listed = serde_json::to_value(McpHandler::tools()).unwrap();
    check_golden("tools_list.json", &tools_text(&listed));
    // The in-code definitions are the same tools (not just self-consistent:
    // both equal the golden file).
    let defs = Value::Array(tools::definitions());
    assert_eq!(tools_text(&defs), tools_text(&listed));
}

#[test]
fn instructions_match_the_golden_file() {
    check_golden("instructions.txt", tools::INSTRUCTIONS);
}

#[test]
fn freeze_rules_hold() {
    let defs = tools::definitions();
    // The original eight plus `list_repos` (web UI v2).
    assert_eq!(defs.len(), 9);
    for d in &defs {
        let name = d["name"].as_str().unwrap();
        let desc = d["description"].as_str().unwrap();
        for banned in ["Not available yet", "not available", "reserved", "stub"] {
            assert!(
                !desc.contains(banned),
                "{name}: {banned:?} in the description"
            );
        }
        let examples = desc.matches("\n{").count();
        let inline = usize::from(desc.contains("Example: {"));
        assert!(
            (1..=5).contains(&(examples + inline)),
            "{name}: 1-5 examples, got {}",
            examples + inline
        );
        assert_eq!(
            d["annotations"],
            json!({"title": d["title"], "readOnlyHint": true, "destructiveHint": false,
                   "idempotentHint": true, "openWorldHint": false}),
            "{name}"
        );
        assert!(
            d.get("outputSchema").is_none(),
            "{name}: outputSchema is absent on purpose"
        );
        no_open_objects(name, &d["inputSchema"]);
    }
}

/// Every object schema closes its properties, and every array of refs or
/// repos refuses `[]` (§17.1, LOW 4).
fn no_open_objects(name: &str, s: &Value) {
    if s["type"] == "object" && s.get("properties").is_some() {
        assert_eq!(s["additionalProperties"], json!(false), "{name}: {s}");
    }
    if s["type"] == "array" {
        assert_eq!(s["minItems"], json!(1), "{name}: {s}");
    }
    if let Some(p) = s.get("properties").and_then(Value::as_object) {
        for v in p.values() {
            no_open_objects(name, v);
        }
    }
}
