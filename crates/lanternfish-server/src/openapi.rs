//! The OpenAPI 3.1 description of the HTTP API (backlog R14), generated
//! from a [`Toolset`], never written by hand per tool.
//!
//! [`describe`] reads the toolset a server would serve (arm × navigation)
//! and returns one JSON document:
//!
//! - one `POST /v1/tools/<name>` path per tool the toolset lists, in
//!   [`Toolset::names`] order, whose request body schema **is** the
//!   tool's `inputSchema` from [`Toolset::definitions`] (the same value
//!   `tools/list` sends), so evaluation-only arguments appear exactly
//!   where `tools/list` offers them;
//! - the tool error object and every [`ErrorCode`] under the HTTP status
//!   [`tools::http_status`] maps it to (iterated from [`ErrorCode::ALL`],
//!   so a new code appears without an edit here);
//! - the single 401, the origin 403 and the body-size 413 the transport
//!   answers before any tool runs;
//! - `GET /v1/identity`, `GET /healthz`, `POST /api/search` (the
//!   Zoekt-shaped endpoint, as far as [`crate::zoekt_api`]'s types define
//!   it) and `/mcp` as one opaque operation that points at the MCP
//!   specification;
//! - the bearer security scheme.
//!
//! The tools declare no output schema (`tools/list` sends none, on
//! purpose), so the 200 answer is described as a permissive object with a
//! description, never an invented structure.
//!
//! Anything that depends on operator configuration carries
//! `x-lanternfish-conditional` naming the condition (the navigation
//! tools; `/v1/identity`; the alt-backend 404 of `/api/search`; the OIDC
//! form of the challenge), so a copy printed from one configuration does
//! not claim more than it is.
//!
//! The generator only reads: it calls [`Toolset::names`],
//! [`Toolset::definitions`] and [`tools::http_status`] and changes
//! nothing they return. Delivery is printing (`lanternfish-server
//! openapi`, design decision under D54 item 3); a served route would
//! call [`describe`] on the server's own toolset behind the same bearer
//! layer as `/v1` (docs/status/openapi.md).

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::error::{ErrorCode, ToolError};
use crate::tools;
use crate::toolset::Toolset;

/// The OpenAPI version of the document.
pub const OPENAPI_VERSION: &str = "3.1.0";

/// The extension that names the operator setting a part depends on.
pub const CONDITIONAL: &str = "x-lanternfish-conditional";

/// The condition of the navigation tools.
pub const COND_NAV: &str = "navigation: listed only when the server runs with navigation on (lanternfish-server \
     serve --nav; the daemon's [index.nav] enabled)";

/// The condition of the history tools.
pub const COND_HISTORY: &str = "history: listed only when the server runs with history on \
     (lanternfish-server serve --history; the daemon's [history] enabled), on the default arm";

/// The condition of `GET /v1/identity`.
pub const COND_IDENTITY: &str = "identity: answered only by lanternfish-server serve without \
     --visibility; every other server (the daemon included) answers the 404 refusal";

/// The condition of `/api/search`'s 404.
pub const COND_BACKEND: &str =
    "backend: a server started with --backend zoekt|rg answers this route with the 404";

/// The condition of `search_code`'s and `explain_query`'s `order: "rank"`.
pub const COND_RANK: &str = "rank: order \"rank\" is refused by a server with ranked order \
     off (lanternfish-server serve --rank-enabled false; the daemon's [serve.rank] enabled = \
     false); the argument is listed either way";

/// The extension that names the operator setting one argument depends
/// on, keyed by argument, on the operation: the request schema itself
/// stays the advertised `inputSchema`, byte for byte.
pub const CONDITIONAL_ARGUMENTS: &str = "x-lanternfish-conditional-arguments";

/// The condition of the challenge's `resource_metadata` parameter.
pub const COND_OIDC: &str = "oidc: with OIDC and auth.oidc.resource set (the daemon), the \
     challenge names the RFC 9728 document; otherwise it is plain Bearer";

/// The MCP specification the `/mcp` operation points at.
pub const MCP_SPEC_URL: &str = "https://modelcontextprotocol.io/specification";

/// The description of the HTTP API that `toolset` would serve, as one
/// OpenAPI 3.1 JSON document with every object's keys sorted, so the
/// printed bytes are stable across runs and builds.
pub fn describe(toolset: &Toolset) -> Value {
    describe_listener(toolset, None)
}

/// What one deployment's query listener also serves beside the described
/// API (both undescribed): read from its configuration by a printer that
/// has it (`lanternfish-daemon openapi`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listener {
    /// The browser UI's pages (`[serve.ui] enabled`).
    pub ui: bool,
    /// The RFC 9728 document (OIDC with `auth.oidc.resource`).
    pub resource_metadata: bool,
}

const UI_PATHS: &str = "the browser UI's pages (/, /search, /file, /repos, /tree, /symbol, \
     /find, /explain, /login, /logout, /assets, /auth/callback)";
const UI_AUTH: &str = "under their own session sign-in and not the bearer token";
const RFC9728_DOC: &str = "the RFC 9728 protected resource metadata document, served \
     unauthenticated (OPTIONS included)";
const OPS_LISTENER: &str = "the operator listener's /healthz, /readyz and /metrics (the \
     daemon's [ops] listen), a different listener with a different token";

/// The sentence on what the document leaves out: generic (`None`), or
/// for one deployment's listener.
fn not_described(l: Option<&Listener>) -> String {
    match l {
        None => format!(
            "Not described here: {UI_PATHS}, {UI_AUTH}, which share this listener when the UI \
             is on; \
             {RFC9728_DOC} by a daemon in OIDC mode with auth.oidc.resource set; and \
             {OPS_LISTENER}."
        ),
        Some(l) => {
            let mut parts = Vec::new();
            if l.ui {
                parts.push(format!("{UI_PATHS} on this listener, {UI_AUTH}"));
            }
            if l.resource_metadata {
                parts.push(format!("{RFC9728_DOC} on this listener"));
            }
            parts.push(OPS_LISTENER.to_string());
            format!(
                "On this deployment the browser UI is {} and the RFC 9728 document is {}. \
                 Not described here: {}.",
                if l.ui { "on" } else { "off" },
                if l.resource_metadata {
                    "served"
                } else {
                    "not served"
                },
                parts.join("; ")
            )
        }
    }
}

/// [`describe`], with the undescribed parts of one deployment's listener
/// named exactly (`Some`) instead of generically (`None`). Only
/// `info.description` and `info.x-lanternfish-surface` differ.
pub fn describe_listener(toolset: &Toolset, listener: Option<&Listener>) -> Value {
    let defs = toolset.definitions();
    // The tools navigation adds: what the same arm lists without it (and
    // without history, whose tools are marked on their own).
    let base = toolset
        .clone()
        .with_nav(false)
        .and_then(|t| t.with_history(false))
        .map(|t| t.names());
    let base = base.unwrap_or_default();

    let mut paths = Map::new();
    for d in &defs {
        let name = d["name"].as_str().unwrap_or_default();
        let mut op = tool_operation(d, toolset);
        if crate::history::TOOL_NAMES.contains(&name) {
            op[CONDITIONAL] = json!(COND_HISTORY);
        } else if !base.contains(&name) {
            op[CONDITIONAL] = json!(COND_NAV);
        }
        if d["inputSchema"]["properties"].get("order").is_some() {
            op[CONDITIONAL_ARGUMENTS] = json!({ "order": COND_RANK });
        }
        if d["inputSchema"]["properties"].get("history").is_some() {
            op[CONDITIONAL_ARGUMENTS]["history"] = json!(COND_HISTORY);
            for (key, _) in crate::history::search::FILTER_DESCRIPTIONS {
                op[CONDITIONAL_ARGUMENTS][key] = json!(COND_HISTORY);
            }
        }
        paths.insert(format!("/v1/tools/{name}"), json!({ "post": op }));
    }
    paths.insert("/v1/identity".into(), identity_path());
    paths.insert("/healthz".into(), healthz_path());
    paths.insert(crate::zoekt_api::PATH.into(), api_search_path());
    paths.insert("/mcp".into(), mcp_path());

    let arm = toolset.arm().as_str();
    let mut surface = json!({"arm": arm, "nav": toolset.has_nav()});
    // Only when on: every document without history stays byte-identical.
    if toolset.has_history() {
        surface["history"] = json!(true);
    }
    if let Some(l) = listener {
        surface["ui"] = json!(l.ui);
        surface["resource_metadata"] = json!(l.resource_metadata);
    }
    let doc = json!({
        "openapi": OPENAPI_VERSION,
        "info": {
            "title": "lanternfish",
            "version": env!("CARGO_PKG_VERSION"),
            "description": format!(
                "The HTTP API of a lanternfish query server: arm `{arm}`, navigation {}. \
                 Generated from the server's toolset: each /v1/tools path is one tool \
                 tools/list advertises on this configuration, and its request body is that \
                 tool's inputSchema. Every operation described here but /healthz needs \
                 `Authorization: Bearer <token>`, checked before any body is read; a \
                 missing, malformed or unknown token gets the one 401. A present Origin \
                 header must be on the server's allowlist (403 otherwise). {}",
                if toolset.has_nav() { "on" } else { "off" },
                not_described(listener)
            ),
            "x-lanternfish-surface": surface,
        },
        "security": [{"bearer": []}],
        "tags": [
            {"name": "tools", "description": "The tools, one path each (the same tools and \
                arguments as MCP tools/list)."},
            {"name": "server", "description": "Identity and health."},
            {"name": "zoekt", "description": "The Zoekt-shaped search endpoint."},
            {"name": "mcp", "description": "MCP Streamable HTTP."},
        ],
        "paths": paths,
        "components": components(toolset),
    });
    canonical(&doc)
}

/// [`describe`] as the CLI prints it: pretty JSON and one newline.
pub fn describe_text(toolset: &Toolset) -> String {
    describe_listener_text(toolset, None)
}

/// [`describe_listener`] as a printer prints it.
pub fn describe_listener_text(toolset: &Toolset, listener: Option<&Listener>) -> String {
    let mut s =
        serde_json::to_string_pretty(&describe_listener(toolset, listener)).unwrap_or_default();
    s.push('\n');
    s
}

/// `v` with every object's keys sorted (recursively), whatever the
/// `serde_json` map type is.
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

/// Every [`ErrorCode`] a tool of `toolset` can answer, by the HTTP status
/// [`tools::http_status`] gives it, in [`ErrorCode::ALL`] order within a
/// status. `incomplete` (R92) only where the arm offers `on_incomplete`,
/// so the evaluation arms' documents stay as they were.
pub fn codes_by_status(toolset: &Toolset) -> BTreeMap<u16, Vec<&'static str>> {
    codes_where(|c| c != ErrorCode::Incomplete || toolset.arm().offers_on_incomplete())
}

fn codes_where(keep: impl Fn(ErrorCode) -> bool) -> BTreeMap<u16, Vec<&'static str>> {
    let mut m: BTreeMap<u16, Vec<&'static str>> = BTreeMap::new();
    for c in ErrorCode::ALL.into_iter().filter(|c| keep(*c)) {
        m.entry(tools::http_status(c)).or_default().push(c.as_str());
    }
    m
}

/// Whether the tool error object of `toolset`'s document has the
/// `incomplete` fields (R92).
fn has_incomplete(toolset: &Toolset) -> bool {
    toolset.arm().offers_on_incomplete()
}

/// The fields of the tool error object, as [`ToolError`] serializes them
/// with every field set; without `incomplete`'s four and `query_note` (R92)
/// when `!incomplete`: only an arm that offers `on_incomplete` sends them.
fn tool_error_fields(incomplete: bool) -> Vec<String> {
    let full = ToolError {
        code: ErrorCode::Internal,
        detail: Some(String::new()),
        hint: Some(String::new()),
        tool: Some(""),
        depends_on: Some(""),
        reason: Some(""),
        retry_after_ms: Some(0),
        incomplete: Some(Box::new(crate::error::IncompleteBlock {
            complete: false,
            truncation: Value::Null,
            skipped: Value::Array(Vec::new()),
            index_lag_s: Some(0),
        })),
        query_note: true,
        rev_term: false,
    };
    let only_incomplete = [
        "complete",
        "truncation",
        "skipped",
        "index_lag_s",
        "query_note",
    ];
    match serde_json::to_value(&full) {
        Ok(Value::Object(o)) => o
            .keys()
            .filter(|k| incomplete || !only_incomplete.contains(&k.as_str()))
            .cloned()
            .collect(),
        _ => vec!["code".into()],
    }
}

fn ref_schema(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

fn ref_response(name: &str) -> Value {
    json!({ "$ref": format!("#/components/responses/{name}") })
}

fn json_content(schema: Value) -> Value {
    json!({ "application/json": { "schema": schema } })
}

fn retry_after_header() -> Value {
    json!({ "Retry-After": {
        "description": "whole seconds to wait before retrying",
        "schema": {"type": "integer", "minimum": 0},
    }})
}

/// The description of one mapped status.
fn status_note(status: u16) -> &'static str {
    match status {
        400 => "The arguments or the request are refused.",
        404 => {
            "No tool of that name on this server (answered at /v1/tools/<name> for a name \
                tools/list does not list)."
        }
        409 => "The snapshot token is expired, evicted, unknown or foreign; retry without it.",
        422 => {
            "The answer would be incomplete and the call (or the server's default) asked for \
                on_incomplete \"error\"; the error names the skips, never a row."
        }
        429 => "The caller already has its cap of running calls of this class; nothing ran.",
        499 => "The call was cancelled; never sent to a client that has left.",
        500 => "A server-side failure; the body names nothing.",
        501 => "A tool or mode that is not real yet; never an empty result.",
        503 => "No servable index yet; the same for every caller, tool and argument.",
        _ => "A tool error.",
    }
}

/// One tool's `POST` operation.
fn tool_operation(d: &Value, toolset: &Toolset) -> Value {
    let name = d["name"].as_str().unwrap_or_default();
    let mut responses = Map::new();
    responses.insert(
        "200".into(),
        json!({
            "description": "The tool's answer: the same structured envelope MCP returns as \
                structuredContent.",
            "content": json_content(ref_schema("ToolAnswer")),
        }),
    );
    for status in codes_by_status(toolset).keys() {
        responses.insert(
            status.to_string(),
            ref_response(&format!("ToolError{status}")),
        );
    }
    responses.insert("401".into(), ref_response("Unauthorized"));
    responses.insert("403".into(), ref_response("ForbiddenOrigin"));
    responses.insert("413".into(), ref_response("PayloadTooLarge"));
    json!({
        "operationId": name,
        "summary": d["title"],
        "description": d["description"],
        "tags": ["tools"],
        "requestBody": {
            "required": false,
            "description": "The tool's arguments, a JSON object (an empty body is {}).",
            "content": json_content(d["inputSchema"].clone()),
        },
        "responses": responses,
    })
}

fn identity_path() -> Value {
    json!({ "get": {
        "operationId": "identity",
        "summary": "Corpus and engine identity",
        "description": "The corpus and engine identity as hashes, for evaluation harnesses: \
            no repo or ref names.",
        "tags": ["server"],
        CONDITIONAL: COND_IDENTITY,
        "responses": {
            "200": {
                "description": "The identity record.",
                "content": json_content(json!({
                    "type": "object",
                    "properties": {
                        "backend": {"type": "string"},
                        "manifest_sha256": {"type": ["string", "null"]},
                        "catalog_refs_digest": {"type": "string"},
                        "catalog_refs": {"type": "integer"},
                        "engine_refs_digest": {"type": "string"},
                        "engine_refs_missing": {"type": "integer"},
                        "build": {"type": "object"},
                        "backend_config": {"type": "object"},
                    },
                })),
            },
            "404": {
                "description": "The fixed refusal (code identity_unavailable).",
                "content": json_content(ref_schema("RouteError")),
            },
            "401": ref_response("Unauthorized"),
            "403": ref_response("ForbiddenOrigin"),
            "500": {
                "description": "A server-side failure.",
                "content": json_content(ref_schema("RouteError")),
            },
            "503": {
                "description": "No servable index yet (not_ready).",
                "content": json_content(ref_schema("RouteError")),
            },
        },
    }})
}

fn healthz_path() -> Value {
    let text = |desc: &str, words: &[&str]| {
        json!({ "description": desc, "content": {
            "text/plain": {"schema": {"type": "string", "enum": words}},
        }})
    };
    json!({ "get": {
        "operationId": "healthz",
        "summary": "Liveness",
        "description": "Unauthenticated. Answers ok, or why the server is not healthy; \
            nothing else.",
        "tags": ["server"],
        "security": [],
        "responses": {
            "200": text("Serving.", &["ok"]),
            "503": text(
                "refresh_failing: refreshing the index keeps failing (answers still come \
                 from the last good generation); not_ready: no servable index yet.",
                &["refresh_failing", "not_ready"],
            ),
        },
    }})
}

fn api_search_path() -> Value {
    let err = |desc: String| json!({ "description": desc, "content": json_content(ref_schema("ApiSearchError")) });
    let mut responses = Map::new();
    responses.insert(
        "200".into(),
        json!({
            "description": "Every visible ref searched to the end; or, in disclose mode, \
                the results that exist with Lanternfish.complete and every skip named.",
            "content": json_content(ref_schema("ApiSearchReply")),
        }),
    );
    // `/api/search` never answers the tools' `incomplete` code: its own
    // 422 is the shortfall (D41).
    for (status, codes) in codes_where(|c| c != ErrorCode::Incomplete) {
        let mut r = err(format!(
            "{} Error is \"<code>: <detail> (<hint>)\"; codes: {}.",
            status_note(status),
            codes.join(", ")
        ));
        if status == 429 {
            r["headers"] = retry_after_header();
        }
        responses.insert(status.to_string(), r);
    }
    let mut r404 = responses.remove("404").unwrap_or_else(|| json!({}));
    r404["description"] = json!(format!(
        "{} Also, with --backend: {{\"error\": \"not served with --backend\"}}.",
        r404["description"].as_str().unwrap_or_default()
    ));
    r404["content"] = json_content(json!({"oneOf": [
        ref_schema("ApiSearchError"),
        {"type": "object", "required": ["error"], "additionalProperties": false,
         "properties": {"error": {"type": "string"}}},
    ]}));
    r404[CONDITIONAL] = json!(COND_BACKEND);
    responses.insert("404".into(), r404);
    // Before the first servable generation the route answers the
    // transport's own not_ready object, not the Zoekt shape.
    let mut r503 = responses.remove("503").unwrap_or_else(|| json!({}));
    r503["description"] = json!(format!(
        "{} Before the first servable index the body is the tool error object \
         {{\"error\": {{\"code\": \"not_ready\", …}}}}.",
        r503["description"].as_str().unwrap_or_default()
    ));
    r503["content"] = json_content(json!({"oneOf": [
        ref_schema("ApiSearchError"),
        ref_schema("RouteError"),
    ]}));
    responses.insert("503".into(), r503);
    responses.insert(
        "413".into(),
        err("The request body is over the server's limit (Error \"cap: …\").".into()),
    );
    responses.insert(
        "422".into(),
        json!({
            "description": "A shortfall: this endpoint never returns a short list. Error \
                says why; Lanternfish.skipped names each skip.",
            "content": json_content(ref_schema("ApiSearchError")),
        }),
    );
    responses.insert("401".into(), ref_response("Unauthorized"));
    responses.insert("403".into(), ref_response("ForbiddenOrigin"));
    json!({ "post": {
        "operationId": "api_search",
        "summary": "Zoekt-shaped search",
        "description": "Q is a query string in the Zoekt-compatible subset, run over every \
            visible ref. Lines are base64 of the line text plus a newline.",
        "tags": ["zoekt"],
        "parameters": [{
            "name": "partial",
            "in": "query",
            "required": false,
            "description": "error (any shortfall is a 422) or disclose (200 with the skips \
                named); a server may refuse disclose (400).",
            "schema": {"type": "string", "enum": ["error", "disclose"]},
        }],
        "requestBody": {
            "required": true,
            "content": json_content(ref_schema("ApiSearchRequest")),
        },
        "responses": responses,
    }})
}

fn mcp_path() -> Value {
    json!({ "post": {
        "operationId": "mcp",
        "summary": "MCP Streamable HTTP",
        "description": format!(
            "The Model Context Protocol over Streamable HTTP, stateless (no sessions; JSON \
             responses; GET and DELETE answer 405): the same tools as /v1/tools, through \
             tools/list and tools/call. The JSON-RPC messages are defined by the MCP \
             specification, not here: {MCP_SPEC_URL}. The Host header must be an allowed \
             host."
        ),
        "tags": ["mcp"],
        "externalDocs": {"description": "MCP specification", "url": MCP_SPEC_URL},
        "requestBody": {
            "required": true,
            "content": {"application/json": {"schema": {
                "description": "A JSON-RPC message (MCP specification)."}}},
        },
        "responses": {
            "200": {
                "description": "A JSON-RPC response (MCP specification).",
                "content": {"application/json": {"schema": {
                    "description": "A JSON-RPC response (MCP specification)."}}},
            },
            "202": {
                "description": "A notification or response was accepted; no body (MCP \
                    specification, Streamable HTTP).",
            },
            "401": ref_response("Unauthorized"),
            "403": {
                "description": "An Origin header not on the allowlist (the body is \
                    ForbiddenOrigin's, from the bearer layer), or a Host or Origin the MCP \
                    SDK refuses (the SDK's own body, not described here).",
            },
            "default": {
                "description": "Transport-level answers defined by the MCP specification \
                    and the SDK, with the SDK's own bodies: 400 (a malformed message), 404, \
                    405 (GET and DELETE: no sessions), 406 (an Accept header without \
                    application/json and text/event-stream), 413 (over the body limit), \
                    415 (not application/json).",
            },
        },
    }})
}

fn components(toolset: &Toolset) -> Value {
    let fields = tool_error_fields(has_incomplete(toolset));
    let mut props = Map::new();
    for f in &fields {
        let schema = match f.as_str() {
            "code" => json!({
                "type": "string",
                "enum": ErrorCode::ALL
                    .iter()
                    .filter(|c| **c != ErrorCode::Incomplete || has_incomplete(toolset))
                    .map(|c| c.as_str())
                    .collect::<Vec<_>>(),
                "description": "stable; additive only",
            }),
            "detail" => json!({"type": "string",
                "description": "human-readable; only caller-supplied strings or visible names"}),
            "hint" => json!({"type": "string", "description": "a concrete next step"}),
            "tool" => json!({"type": "string", "description": "on not_implemented"}),
            "depends_on" => json!({"type": "string",
                "description": "on not_implemented: what the tool or mode waits for"}),
            "reason" => json!({"type": "string", "description": "on not_text: why"}),
            "retry_after_ms" => json!({"type": "integer", "minimum": 0,
                "description": "on overloaded: how long to wait before retrying"}),
            "complete" => json!({"type": "boolean",
                "description": "on incomplete: always false (the answer was short)"}),
            "truncation" => json!({"type": ["string", "null"],
                "description": "on incomplete: the refused answer's truncation_reason.kind"}),
            "skipped" => json!({"type": "array", "items": {"type": "object"},
                "description": "on incomplete: the refused answer's own skipped[] (post-ACL)"}),
            "index_lag_s" => json!({"type": "integer", "minimum": 0,
                "description": "on incomplete, where the index is tracked: the refused answer's index_lag_s"}),
            "query_note" => json!({"type": "string",
                "description": "on a refused answer: its query_note (the query holds U+FFFD)"}),
            _ => json!({}),
        };
        props.insert(f.clone(), schema);
    }
    let route_error = |code: Value| {
        json!({
            "type": "object",
            "required": ["error"],
            "additionalProperties": false,
            "properties": {"error": {
                "type": "object",
                "required": ["code"],
                "additionalProperties": false,
                "properties": {"code": code, "detail": {"type": "string"},
                               "hint": {"type": "string"}},
            }},
        })
    };
    let api_line = json!({
        "type": "object",
        "required": ["Line", "LineNumber", "FileName"],
        "additionalProperties": false,
        "properties": {
            "Line": {"type": "string", "contentEncoding": "base64",
                     "description": "base64 of the line text and a newline"},
            "LineNumber": {"type": "integer", "minimum": 1},
            "Before": {"type": "string", "contentEncoding": "base64",
                       "description": "NumContextLines > 0 only: the lines before"},
            "After": {"type": "string", "contentEncoding": "base64",
                      "description": "NumContextLines > 0 only: the lines after"},
            "FileName": {"type": "boolean"},
        },
    });
    let api_file = json!({
        "type": "object",
        "required": ["FileName", "Repository", "Branches", "Version", "LineMatches"],
        "additionalProperties": false,
        "properties": {
            "FileName": {"type": "string"},
            "Repository": {"type": "string"},
            "Branches": {"type": "array", "items": {"type": "string"},
                         "minItems": 1, "maxItems": 1},
            "Version": {"type": "string", "description": "the commit id"},
            "LineMatches": {"type": "array", "items": api_line},
        },
    });
    let counter = json!({"type": "integer", "minimum": 0});
    let mut responses = json!({
        "Unauthorized": {
            "description": "The one 401: the same body and challenge for a missing, \
                malformed or unknown token, on every authenticated route.",
            "headers": {"WWW-Authenticate": {
                "description": "Bearer; with OIDC, Bearer with resource_metadata.",
                "schema": {"type": "string"},
                CONDITIONAL: COND_OIDC,
            }},
            "content": json_content(route_error(json!({"const": "unauthorized"}))),
        },
        "ForbiddenOrigin": {
            "description": "An Origin header that is not on the server's allowlist.",
            "content": json_content(route_error(json!({"const": "forbidden_origin"}))),
        },
        "PayloadTooLarge": {
            "description": "The request body is over the server's limit.",
            "content": json_content(route_error(json!({"const": "cap"}))),
        },
    });
    // One response per status the tool errors map to, with that status's
    // codes (tools::http_status over ErrorCode::ALL).
    for (status, codes) in codes_by_status(toolset) {
        let mut r = json!({
            "description": format!("{} Codes: {}.", status_note(status), codes.join(", ")),
            "content": json_content(json!({
                "type": "object",
                "required": ["error"],
                "additionalProperties": false,
                "properties": {"error": {"allOf": [
                    ref_schema("ToolError"),
                    {"properties": {"code": {"enum": codes}}},
                ]}},
            })),
        });
        if status == 429 {
            r["headers"] = retry_after_header();
        }
        responses[format!("ToolError{status}")] = r;
    }
    let mut doc = json!({
        "securitySchemes": {"bearer": {
            "type": "http",
            "scheme": "bearer",
            "description": "A static token (its BLAKE3 hash in the token file) or, on a \
                daemon in OIDC mode, an access token from the configured issuer.",
        }},
        "responses": responses,
        "schemas": {
            "ToolAnswer": {
                "type": "object",
                "description": "The envelope every tool answers in (meta.rs `Envelope`), the \
                    same value MCP returns as structuredContent. `results` is the tool's own \
                    and has no declared schema: the tools send no outputSchema, on purpose; \
                    each tool's description says what it returns. complete, \
                    truncation_reason and skipped[] say whether anything is missing.",
                "required": ["complete", "truncation_reason", "exact_topk", "order",
                             "generation", "snapshot", "index_lag_s", "perm_as_of",
                             "perm_staleness_s", "perm_source", "skipped", "results"],
                "properties": {
                    "complete": {"type": "boolean", "description": "no shortfall of any kind"},
                    "truncation_reason": {
                        "type": ["object", "null"],
                        "description": "why not complete (null when complete)",
                        "required": ["kind"],
                        "properties": {
                            "kind": {"type": "string"},
                            "hint": {"type": "string"},
                            "also": {"type": "array", "items": {"type": "string"}},
                        },
                    },
                    "exact_topk": {"type": "boolean"},
                    "order": {"type": "string", "enum": toolset.orders()},
                    "rank": {"type": "object", "description": "ranked answers only"},
                    "generation": {"type": "string", "description": "the view generation"},
                    "snapshot": {"type": "string",
                                 "description": "the snapshot token; pass it to stay on this state"},
                    "index_lag_s": {"type": ["integer", "null"], "minimum": 0},
                    "perm_as_of": {"type": "string"},
                    "perm_staleness_s": {"type": "integer", "minimum": 0},
                    "perm_source": {"type": "string", "enum": ["static", "synced"]},
                    "skipped": {"type": "array", "items": {
                        "type": "object",
                        "required": ["reason", "suggested"],
                        "properties": {
                            "reason": {"type": "string"},
                            "scope": {"type": "object", "properties": {
                                "repo": {"type": "string"}, "ref": {"type": "string"}}},
                            "count": {"type": "integer", "minimum": 0},
                            "suggested": {"type": "object", "required": ["param", "hint"],
                                "properties": {"param": {"type": "string"},
                                               "hint": {"type": "string"}}},
                        },
                    }},
                    "skipped_hint": {"type": "string"},
                    "before": {"type": "integer", "minimum": 0,
                               "description": "search_code pages reached with a cursor"},
                    "cursor": {"type": "string",
                               "description": "search_code: pass as cursor for the next page"},
                    "results": {"description": "the tool's results (no declared schema)"},
                },
            },
            "ToolError": {
                "type": "object",
                "description": "The stable tool error, inside {\"error\": …}.",
                "required": ["code"],
                "additionalProperties": false,
                "properties": props,
            },
            "RouteError": route_error(json!({"type": "string"})),
            "ApiSearchRequest": {
                "type": "object",
                "required": ["Q"],
                "properties": {
                    "Q": {"type": "string", "description": "the query string"},
                    "Opts": {
                        "type": "object",
                        "description": "The honored part of Zoekt's SearchOptions; other \
                            fields are accepted and ignored.",
                        "additionalProperties": true,
                        "properties": {
                            "MaxDocDisplayCount": {"type": "integer", "minimum": 0,
                                "description": "0 or absent: exhaustive; n: n files"},
                            "MaxWallTime": {"type": "integer", "minimum": 0,
                                "description": "nanoseconds, on verification only; 0: none"},
                            "ChunkMatches": {"type": "boolean",
                                "description": "true is refused"},
                            "NumContextLines": {"type": "integer", "minimum": 0,
                                "maximum": crate::search_code::MAX_CONTEXT},
                            "Lanternfish": {
                                "type": "object",
                                "properties": {"Partial": {"type": "string",
                                    "enum": ["error", "disclose"]}},
                            },
                        },
                    },
                },
            },
            "ApiSearchReply": {
                "type": "object",
                "required": ["Result"],
                "additionalProperties": false,
                "properties": {
                    "Result": {
                        "type": "object",
                        "required": ["Files", "FileCount", "MatchCount", "FilesSkipped",
                                     "ShardsSkipped", "FilesSkippedDueToCancellation"],
                        "additionalProperties": false,
                        "properties": {
                            "Files": {"type": "array", "items": api_file},
                            "FileCount": counter,
                            "MatchCount": counter,
                            "FilesSkipped": counter,
                            "ShardsSkipped": counter,
                            "FilesSkippedDueToCancellation": counter,
                        },
                    },
                    "Lanternfish": ref_schema("ApiSearchDisclosure"),
                },
            },
            "ApiSearchDisclosure": {
                "type": "object",
                "description": "Disclose mode (200) and every shortfall (422): complete, \
                    truncation, skipped[] and, where the view tracks the index, index_lag_s.",
                "properties": {
                    "complete": {"type": "boolean"},
                    "truncation": {},
                    "skipped": {"type": "array", "items": {"type": "object"}},
                    "index_lag_s": {"type": "integer", "minimum": 0},
                },
            },
            "ApiSearchError": {
                "type": "object",
                "required": ["Error"],
                "additionalProperties": false,
                "properties": {
                    "Error": {"type": "string"},
                    "Lanternfish": ref_schema("ApiSearchDisclosure"),
                },
            },
        },
    });
    // What the lean arm's agents alone are sent (`/v1/tools/` is one).
    if toolset.arm().is_lean() {
        let answer = &mut doc["schemas"]["ToolAnswer"]["properties"];
        answer["scope_repos"] = json!({
            "type": "integer",
            "minimum": 0,
            "description": "search_code and glob, with response_format grouped: how many \
                repositories you can see the call was over",
        });
        answer["before"]["description"] = json!("search_code and glob pages reached with a cursor");
        answer["cursor"]["description"] =
            json!("search_code and glob: pass as cursor for the next page");
    }
    // A frozen arm's document never changes (D44 item 2).
    if !toolset.arm().is_frozen() {
        doc["schemas"]["ToolAnswer"]["properties"]["query_note"] = json!({
            "type": "string",
            "description": "a note on the query as written: it holds U+FFFD, the character \
                shown in place of a byte that is not valid UTF-8",
        });
    }
    doc
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every order the server emits is in [`crate::meta::ORDERS`] (R67),
    /// and no emitter writes an order but through those constants; each
    /// arm's `ToolAnswer` enum is its share of them ([`Toolset::orders`],
    /// checked per arm in `tests/openapi.rs`). The nav tools' `nav_role`
    /// was missing from the enum before.
    #[test]
    fn every_order_the_server_emits_is_a_constant() {
        let doc = describe(
            &Toolset::default()
                .with_nav(true)
                .unwrap()
                .with_history(true)
                .unwrap(),
        );
        let listed: Vec<&str> =
            doc["components"]["schemas"]["ToolAnswer"]["properties"]["order"]["enum"]
                .as_array()
                .expect("an order enum")
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
        assert_eq!(listed, crate::meta::ORDERS);
        // The web view reads every order the server emits, and nothing else.
        for o in crate::meta::ORDERS {
            let v: crate::web::view::OrderV =
                serde_json::from_value(serde_json::json!(o)).unwrap_or_else(|e| panic!("{o}: {e}"));
            assert_eq!(v.as_str(), o);
        }
        // Every emitter goes through the constants: no order literal is
        // assigned to an envelope or returned for one in non-test code.
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut bad = Vec::new();
        let mut stack = vec![src];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                if p.extension().is_none_or(|x| x != "rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&p).unwrap();
                let body = text.split("#[cfg(test)]\nmod tests").next().unwrap();
                for (n, line) in body.lines().enumerate() {
                    let t = line.trim();
                    if t.starts_with("//") {
                        continue;
                    }
                    // Any string literal assigned to an envelope's
                    // `order` (`.order = "…"`, `order: "…"`), known value
                    // or not, and a known value returned from a match arm.
                    let assigned = [".order =", "order:"].iter().any(|pat| {
                        t.match_indices(pat).any(|(i, _)| {
                            // `order:` as a whole field name (not `border:`).
                            let word = pat.starts_with('.')
                                || !t[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_');
                            let rest = t[i + pat.len()..].trim_start();
                            word && (rest.starts_with('"') || rest.starts_with("r#\""))
                        })
                    });
                    let returned = crate::meta::ORDERS
                        .iter()
                        .any(|o| t.contains(&format!("=> \"{o}\",")));
                    if assigned || returned {
                        bad.push(format!("{}:{}: {t}", p.display(), n + 1));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "order literals outside meta.rs: {bad:#?}");
    }

    /// One list of every variant, from which both an exhaustive `match`
    /// (no wildcard) and [`LISTED`] are generated. A new code fails to
    /// compile until it is added here, and is then in [`LISTED`], which
    /// the test below requires to be in [`ErrorCode::ALL`] (the list the
    /// document iterates).
    macro_rules! variants {
        ($($v:ident),* $(,)?) => {
            #[allow(dead_code)]
            fn exhaustive(c: ErrorCode) {
                match c {
                    $(ErrorCode::$v)|* => {}
                }
            }
            const LISTED: &[ErrorCode] = &[$(ErrorCode::$v),*];
        };
    }

    variants!(
        InvalidRepo,
        InvalidRef,
        InvalidCommit,
        InvalidPath,
        InvalidGlob,
        InvalidQuery,
        UnknownRepo,
        UnknownRef,
        AmbiguousRef,
        UnknownCommit,
        SnapshotExpired,
        NotImplemented,
        RegexTooComplex,
        UnsupportedRegex,
        UnsupportedQuery,
        UseBatch,
        Cancelled,
        InvalidArgument,
        UnknownPath,
        NotText,
        NotAFile,
        NotADirectory,
        UnknownTool,
        Internal,
        NotReady,
        RefNotIndexed,
        Overloaded,
        Incomplete,
    );

    #[test]
    fn every_error_code_is_documented_under_its_status() {
        for v in LISTED {
            assert!(
                ErrorCode::ALL.contains(v),
                "{} is not in ErrorCode::ALL",
                v.as_str()
            );
        }
        let n = LISTED.len();
        assert_eq!(ErrorCode::ALL.len(), n);
        let doc = describe(&Toolset::default());
        let op = &doc["paths"]["/v1/tools/search_code"]["post"]["responses"];
        let all = &doc["components"]["schemas"]["ToolError"]["properties"]["code"]["enum"];
        for c in LISTED.iter().copied() {
            let status = tools::http_status(c).to_string();
            assert_eq!(
                op[&status]["$ref"],
                json!(format!("#/components/responses/ToolError{status}"))
            );
            let listed = &doc["components"]["responses"][format!("ToolError{status}")]["content"]["application/json"]
                ["schema"]["properties"]["error"]["allOf"][1]["properties"]["code"]["enum"];
            assert!(
                listed.as_array().unwrap().contains(&json!(c.as_str())),
                "{} under {status}",
                c.as_str()
            );
            assert!(all.as_array().unwrap().contains(&json!(c.as_str())));
            assert!(
                doc["paths"]["/api/search"]["post"]["responses"]
                    .get(&status)
                    .is_some(),
                "{status}"
            );
        }
        assert_eq!(all.as_array().unwrap().len(), n);
    }

    #[test]
    fn the_error_object_lists_exactly_the_serialized_fields() {
        let doc = describe(&Toolset::default());
        let p = doc["components"]["schemas"]["ToolError"]["properties"]
            .as_object()
            .unwrap();
        let mut want = tool_error_fields(true);
        want.sort();
        assert_eq!(p.keys().cloned().collect::<Vec<_>>(), want);
        assert!(
            p.values().all(|v| v != &json!({})),
            "a field without a schema"
        );
    }

    #[test]
    fn a_listener_names_exactly_what_it_serves_undescribed() {
        let t = Toolset::default();
        let generic = describe(&t);
        for (ui, rm) in [(false, false), (true, false), (false, true), (true, true)] {
            let l = Listener {
                ui,
                resource_metadata: rm,
            };
            let doc = describe_listener(&t, Some(&l));
            let d = doc["info"]["description"].as_str().unwrap();
            assert_eq!(d.contains("/auth/callback"), ui, "{d}");
            assert_eq!(d.contains("protected resource metadata"), rm, "{d}");
            assert!(d.contains("/readyz"), "{d}");
            assert_eq!(doc["info"]["x-lanternfish-surface"]["ui"], json!(ui));
            let strip = |mut v: Value| {
                v.as_object_mut().unwrap().remove("info");
                v
            };
            assert_eq!(strip(doc), strip(generic.clone()));
        }
    }

    #[test]
    fn nav_tools_are_marked_conditional_and_nothing_else_is() {
        for history in [false, true] {
            let t = Toolset::default()
                .with_nav(true)
                .unwrap()
                .with_history(history)
                .unwrap();
            let doc = describe(&t);
            for name in t.names() {
                let op = &doc["paths"][format!("/v1/tools/{name}")]["post"];
                let nav = crate::nav::NAV_TOOL_NAMES.contains(&name) || name == crate::nav::OUTLINE;
                let hist = crate::history::TOOL_NAMES.contains(&name);
                let want = if nav {
                    Some(COND_NAV)
                } else if hist {
                    Some(COND_HISTORY)
                } else {
                    None
                };
                assert_eq!(op.get(CONDITIONAL).and_then(Value::as_str), want, "{name}");
            }
            assert_eq!(
                doc["info"]["x-lanternfish-surface"]
                    .get("history")
                    .is_some(),
                history
            );
        }
        // History alone: its tools are marked history, not navigation.
        let t = Toolset::default().with_history(true).unwrap();
        let doc = describe(&t);
        for name in crate::history::TOOL_NAMES {
            let op = &doc["paths"][format!("/v1/tools/{name}")]["post"];
            assert_eq!(op[CONDITIONAL], json!(COND_HISTORY), "{name}");
        }
    }
}
