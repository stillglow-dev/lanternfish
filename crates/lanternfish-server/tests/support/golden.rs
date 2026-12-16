//! Golden-file helpers shared by `tools_list.rs` and `e2e.rs` (design
//! §17.7): canonical JSON (sorted keys) and `LANTERNFISH_BLESS=1`.

#![allow(dead_code)]

use std::path::PathBuf;

use serde_json::{Map, Value, json};

/// `v` with every object's keys sorted (recursively).
pub fn canonical(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            let mut m = Map::new();
            for k in keys {
                m.insert(k.clone(), canonical(&o[k]));
            }
            Value::Object(m)
        }
        Value::Array(a) => Value::Array(a.iter().map(canonical).collect()),
        v => v.clone(),
    }
}

fn golden(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

/// Compare `actual` with the golden file `name`, or rewrite it under
/// `LANTERNFISH_BLESS=1`.
pub fn check_golden(name: &str, actual: &str) {
    let path = golden(name);
    if std::env::var_os("LANTERNFISH_BLESS").is_some_and(|v| v == "1") {
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; bless it with LANTERNFISH_BLESS=1", path.display()));
    assert!(
        want == actual,
        "{name} differs from the golden file {}.\nA change to what agents see is made \
         deliberately with LANTERNFISH_BLESS=1 (D44 item 3); a frozen evaluation arm never \
         changes (D44 item 2, R62).\n--- live ---\n{actual}",
        path.display()
    );
}

/// The canonical text of a `tools/list` result's `tools` array.
pub fn tools_text(tools: &Value) -> String {
    let mut s = serde_json::to_string_pretty(&canonical(&json!({ "tools": tools }))).unwrap();
    s.push('\n');
    s
}
