//! Per-tool operator metrics (`lf_tool_*`, [`lanternfish_server::tool_metrics`])
//! over the served router on `127.0.0.1:0`:
//!
//! - one call through each entry point (`/v1/tools`, `/mcp`, `/api/search`
//!   and the web UI) shows up under its fixed `tool`, `transport` and
//!   `outcome` labels, with the histogram counting every call once;
//! - an unknown tool, a tool the arm does not serve, an unauthenticated or
//!   wrongly authenticated call, and a malformed body create no series
//!   (the rendered text is byte for byte the same);
//! - a cancelled call is counted once, as `cancelled`;
//! - no label or value names a principal, repository, path or query.

#[path = "support/web.rs"]
mod web;

use std::collections::BTreeMap;
use std::sync::Arc;

use lanternfish_server::admission::CancelToken;
use lanternfish_server::core::Core;
use lanternfish_server::error::ErrorCode;
use lanternfish_server::http::{HttpConfig, call_logged, router};
use lanternfish_server::principal::Principal;
use lanternfish_server::tool_metrics::{REASONS, TRANSPORTS};
use lanternfish_server::web::UiConfig;
use serde_json::{Value, json};
use web::*;

/// Serve `core` (UI on) and keep a handle on it for its metrics.
fn start(core: Arc<Core>) -> Srv {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let ui = UiConfig::new(&format!("http://{addr}")).unwrap();
    let host = ui.public_url.authority().to_string();
    let origin = ui.public_url.origin().to_string();
    let cfg = HttpConfig {
        ui: Some(ui),
        ..HttpConfig::default()
    };
    let app = router(core, tokens(), &cfg);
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
    Srv { addr, host, origin }
}

fn post(s: &Srv, path: &str, token: Option<&str>, body: &[u8]) -> Resp {
    let auth = token.map(|t| format!("Bearer {t}"));
    let mut h: Vec<(&str, &str)> = vec![
        ("Host", &s.host),
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
        ("MCP-Protocol-Version", "2025-06-18"),
    ];
    if let Some(a) = &auth {
        h.push(("Authorization", a));
    }
    raw(&s.addr, "POST", path, &h, body)
}

fn tool(s: &Srv, name: &str, args: Value) -> Resp {
    post(
        s,
        &format!("/v1/tools/{name}"),
        Some(ALICE),
        args.to_string().as_bytes(),
    )
}

fn mcp_call(s: &Srv, token: Option<&str>, name: &str, args: Value) -> Resp {
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": args}});
    post(s, "/mcp", token, req.to_string().as_bytes())
}

/// Every `name{labels} value` sample line, by its series.
fn samples(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.rsplit_once(' '))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn calls(text: &str, tool: &str, transport: &str, outcome: &str) -> u64 {
    let key = format!(
        "lf_tool_calls_total{{tool=\"{tool}\",transport=\"{transport}\",outcome=\"{outcome}\"}}"
    );
    samples(text).get(&key).map_or(0, |v| v.parse().unwrap())
}

/// Every label value is from a fixed set; for each tool the histogram
/// counts exactly its calls.
fn assert_well_formed(core: &Core, text: &str) {
    let mut tools: Vec<&str> = core.toolset().names();
    tools.extend(lanternfish_server::tools::UI_TOOLS);
    tools.push("search");
    let mut outcomes: Vec<&str> = ErrorCode::ALL.iter().map(|c| c.as_str()).collect();
    outcomes.push("ok");
    let mut by_tool: BTreeMap<String, u64> = BTreeMap::new();
    for (series, v) in samples(text) {
        let Some((name, labels)) = series.split_once('{') else {
            continue;
        };
        let labels: BTreeMap<&str, &str> = labels
            .trim_end_matches('}')
            .split(',')
            .map(|kv| {
                let (k, v) = kv.split_once('=').unwrap();
                (k, v.trim_matches('"'))
            })
            .collect();
        assert!(tools.contains(&labels["tool"]), "{series}");
        match name {
            "lf_tool_calls_total" => {
                assert_eq!(labels.len(), 3, "{series}");
                assert!(TRANSPORTS.contains(&labels["transport"]), "{series}");
                assert!(outcomes.contains(&labels["outcome"]), "{series}");
                *by_tool.entry(labels["tool"].to_string()).or_default() +=
                    v.parse::<u64>().unwrap();
            }
            "lf_tool_incomplete_total" => {
                assert_eq!(labels.len(), 2, "{series}");
                assert!(REASONS.contains(&labels["reason"]), "{series}");
            }
            "lf_tool_in_flight_refused_total" => {
                assert_eq!(labels.len(), 3, "{series}");
                assert!(TRANSPORTS.contains(&labels["transport"]), "{series}");
                assert!(
                    ["interactive", "batch"].contains(&labels["class"]),
                    "{series}"
                );
            }
            "lf_tool_call_duration_seconds_bucket" => assert_eq!(labels.len(), 2, "{series}"),
            "lf_tool_call_duration_seconds_sum" | "lf_tool_call_duration_seconds_count" => {
                assert_eq!(labels.len(), 1, "{series}")
            }
            other => panic!("unexpected family {other}"),
        }
    }
    let s = samples(text);
    for (tool, n) in &by_tool {
        let count = format!("lf_tool_call_duration_seconds_count{{tool=\"{tool}\"}}");
        assert_eq!(s.get(&count), Some(&n.to_string()), "{tool}: {text}");
    }
}

#[test]
fn each_entry_point_counts_under_fixed_labels() {
    let core = Arc::new(core());
    let s = start(core.clone());
    let before = core.tool_metrics().render();
    assert!(
        !before.lines().any(|l| !l.starts_with('#')),
        "no series before a call: {before}"
    );

    // /v1/tools: an answer, an error, an incomplete answer.
    assert_eq!(
        tool(&s, "search_code", json!({"query": "healthHandler"})).status,
        200
    );
    let r = tool(
        &s,
        "read_file",
        json!({"repo": "fixtures/nope", "path": "README.md"}),
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&r.body).unwrap()["error"]["code"],
        "unknown_repo"
    );
    let r = tool(&s, "search_code", json!({"query": "e", "k": 1}));
    let env: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(env["truncation_reason"]["kind"], "k_limit", "{env}");
    // /mcp.
    let r = mcp_call(
        &s,
        Some(ALICE),
        "read_file",
        json!({"repo": "fixtures/alpha", "path": "README.md"}),
    );
    assert_eq!(r.status, 200, "{}", r.text());
    // /api/search.
    let r = post(&s, "/api/search", Some(ALICE), br#"{"Q": "healthHandler"}"#);
    assert_eq!(r.status, 200, "{}", r.text());
    // The web UI's search page.
    let cookie = s.sign_in(ALICE);
    let r = s.get("/search?q=healthHandler", Some(&cookie), &[]);
    assert_eq!(r.status, 200);

    let t = core.tool_metrics().render();
    assert_eq!(calls(&t, "search_code", "http", "ok"), 2, "{t}");
    assert_eq!(calls(&t, "read_file", "http", "unknown_repo"), 1, "{t}");
    assert_eq!(calls(&t, "read_file", "mcp", "ok"), 1, "{t}");
    assert_eq!(calls(&t, "search", "api_search", "ok"), 1, "{t}");
    assert!(calls(&t, "search_code", "ui", "ok") >= 1, "{t}");
    assert_eq!(
        samples(&t).get("lf_tool_incomplete_total{tool=\"search_code\",reason=\"k_limit\"}"),
        Some(&"1".to_string()),
        "{t}"
    );
    for family in [
        "lf_tool_calls_total",
        "lf_tool_call_duration_seconds",
        "lf_tool_incomplete_total",
    ] {
        assert!(t.contains(&format!("# TYPE {family} ")), "{t}");
    }
    assert!(t.contains("lf_tool_call_duration_seconds_bucket{tool=\"read_file\",le=\"+Inf\"} 2\n"));
    assert_well_formed(&core, &t);
    for leak in ["alice", "fixtures", "README", "healthHandler", "nope"] {
        assert!(!t.contains(leak), "{leak}: {t}");
    }
}

#[test]
fn refused_and_unknown_calls_create_no_series() {
    let core = Arc::new(core());
    let s = start(core.clone());
    // One counted call first, so "no new series" is checked against a
    // non-empty table too.
    assert_eq!(
        tool(&s, "list_refs", json!({"repo": "fixtures/alpha"})).status,
        200
    );
    let before = core.tool_metrics().render();

    // Unknown and unserved tool names (`lf_nav_outline` needs nav, which
    // this server does not have).
    for name in ["no_such_tool", "lf_nav_outline", "Search_Code", "search"] {
        let r = tool(&s, name, json!({}));
        assert_eq!(
            serde_json::from_slice::<Value>(&r.body).unwrap()["error"]["code"],
            "unknown_tool",
            "{name}"
        );
        let r = mcp_call(&s, Some(ALICE), name, json!({}));
        assert!(r.text().contains("unknown tool"), "{name}: {}", r.text());
    }
    // Unauthenticated and wrongly authenticated, on every surface.
    for token in [None, Some("tok-nobody-000000000")] {
        let args = json!({"query": "e"}).to_string();
        assert_eq!(
            post(&s, "/v1/tools/search_code", token, args.as_bytes()).status,
            401
        );
        assert_eq!(
            mcp_call(&s, token, "search_code", json!({"query": "e"})).status,
            401
        );
        assert_eq!(post(&s, "/api/search", token, br#"{"Q": "e"}"#).status, 401);
    }
    // Malformed bodies.
    assert_eq!(
        post(&s, "/v1/tools/search_code", Some(ALICE), b"[1]").status,
        400
    );
    assert_eq!(
        post(&s, "/v1/tools/search_code", Some(ALICE), b"{not json").status,
        400
    );
    assert_eq!(
        post(&s, "/api/search", Some(ALICE), b"{not json").status,
        400
    );

    assert_eq!(core.tool_metrics().render(), before);
}

#[test]
fn a_cancelled_call_counts_once() {
    let core = core();
    let cancel = CancelToken::new();
    cancel.cancel();
    let r = call_logged(
        &core,
        None,
        "mcp",
        &Principal::user("alice"),
        "search_code",
        &json!({"query": "e"}),
        cancel,
    );
    assert_eq!(r.unwrap_err().code, ErrorCode::Cancelled);
    let t = core.tool_metrics().render();
    let series: Vec<&str> = t
        .lines()
        .filter(|l| l.starts_with("lf_tool_calls_total"))
        .collect();
    assert_eq!(
        series,
        ["lf_tool_calls_total{tool=\"search_code\",transport=\"mcp\",outcome=\"cancelled\"} 1"]
    );
    assert!(t.contains("lf_tool_call_duration_seconds_count{tool=\"search_code\"} 1\n"));
    assert!(!t.contains("lf_tool_incomplete_total{"));
    assert_well_formed(&core, &t);
}
