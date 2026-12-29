//! `lfrg mcp --text-only` (and `text_only = true` in client.toml): every
//! request to `/mcp` asks for the text of an answer alone, with
//! `Lanternfish-Answer: text`. The server decides per answer, and the
//! bridge passes on what it sends. Without the flag no such header is sent.

mod support;

use std::sync::{Arc, Mutex, OnceLock};

use lanternfish_client::transport::{Reply, Transport, TransportError};
use serde_json::{Value, json};
use support::*;

const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const LIST: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
const CALL: &str = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search_code","arguments":{"query":"Needle"}}}"#;

type Headers = Vec<(String, String)>;

/// A `/mcp` that answers every request, records the headers, and answers
/// 429 once first when `busy` is set.
#[derive(Debug, Default)]
struct Stand {
    seen: Mutex<Vec<Headers>>,
    busy: Mutex<bool>,
}

impl Transport for Stand {
    fn request(
        &self,
        _method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
    ) -> Result<Reply, TransportError> {
        assert_eq!(url, "https://h.example.test/mcp");
        self.seen.lock().unwrap().push(
            headers
                .iter()
                .map(|(n, v)| (n.to_string(), v.clone()))
                .collect(),
        );
        let reply = |status, body: String| Reply {
            status,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.into_bytes(),
        };
        if std::mem::take(&mut *self.busy.lock().unwrap()) {
            return Ok(reply(429, String::new()));
        }
        let v: Value = serde_json::from_slice(body.unwrap()).unwrap();
        Ok(match v.get("id") {
            None => reply(202, String::new()),
            Some(id) => reply(
                200,
                json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2025-06-18"}})
                    .to_string(),
            ),
        })
    }
}

/// The headers of each request that `lfrg ARGS` sends for the four
/// messages; the first message is answered 429 once. `toml` is a line of
/// client.toml.
fn sent(args: &[&str], toml: &str) -> Vec<Headers> {
    let dir = tmp();
    let home = config_home(dir.path());
    std::fs::create_dir_all(home.join("lanternfish")).unwrap();
    std::fs::write(
        home.join("lanternfish/client.toml"),
        format!("server = \"https://h.example.test\"\n{toml}\n"),
    )
    .unwrap();
    let stand = Arc::new(Stand::default());
    *stand.busy.lock().unwrap() = true;
    let mut sys = Mem {
        fake: Some(stand.clone()),
        input: std::io::Cursor::new(format!("{INIT}\n{INITIALIZED}\n{LIST}\n{CALL}\n").into()),
        ..Mem::default()
    };
    sys.env
        .insert("XDG_CONFIG_HOME".into(), home.display().to_string());
    sys.env.insert("LANTERNFISH_TOKEN".into(), "t".into());
    let r = lfrg_with(&mut sys, args);
    assert_eq!(r.code, 0, "{}", r.err());
    assert_eq!(r.out().lines().count(), 3, "{}", r.out());
    let seen = stand.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 5, "four messages and one retry");
    seen
}

/// The headers a bridge without the flag sends, in order.
fn plain() -> Vec<Headers> {
    let mut h: Headers = [
        ("authorization", "Bearer t"),
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
    ]
    .map(|(n, v)| (n.to_string(), v.to_string()))
    .into();
    let first = h.clone();
    h.push(("mcp-protocol-version".into(), "2025-06-18".into()));
    vec![first.clone(), first, h.clone(), h.clone(), h]
}

fn with_header() -> Vec<Headers> {
    let mut all = plain();
    for h in &mut all {
        h.push(("lanternfish-answer".into(), "text".into()));
    }
    all
}

#[test]
fn the_flag_sends_the_header_on_every_request() {
    assert_eq!(sent(&["mcp", "--text-only"], ""), with_header());
}

#[test]
fn client_toml_sends_the_header_on_every_request() {
    assert_eq!(sent(&["mcp"], "text_only = true"), with_header());
    // The flag wins over the file, as the other flags do.
    assert_eq!(
        sent(&["mcp", "--text-only"], "text_only = false"),
        with_header()
    );
}

#[test]
fn without_the_flag_the_headers_are_as_before() {
    assert_eq!(sent(&["mcp"], ""), plain());
    assert_eq!(sent(&["mcp"], "text_only = false"), plain());
}

// ------------------------------------------------------ a real server

fn real_server() -> String {
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| {
        let dir = tmp();
        let files = vec![("src/a.go", b"func Needle() {}\n".to_vec())];
        let spec: Vec<RepoSpec> = vec![("h/acme/alpha", "main", vec![("main", files)])];
        let m = make_corpus(&dir.path().join("a"), &spec);
        let snap = build_index(&m, &dir.path().join("idx"));
        let vis = visibility(json!({"principals": {"alice": ["h/acme/*"], "bob": []}}));
        let url = serve(core(&snap, vis), Default::default());
        till_exit(dir);
        url
    })
    .clone()
}

/// The answer to `method` with `params`, through `lfrg ARGS`.
fn answer(args: &[&str], method: &str, params: Value) -> Value {
    let ask = json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params});
    let mut sys = Mem {
        input: std::io::Cursor::new(format!("{INIT}\n{INITIALIZED}\n{ask}\n").into()),
        ..Mem::default()
    };
    sys.env.insert("LANTERNFISH_SERVER".into(), real_server());
    sys.env.insert("LANTERNFISH_TOKEN".into(), ALICE.into());
    let r = lfrg_with(&mut sys, args);
    assert_eq!((r.code, r.err()), (0, String::new()));
    let l: Vec<Value> = r
        .out()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(l.len(), 2, "{}", r.out());
    assert_eq!(l[1]["id"], 2);
    l[1].clone()
}

fn search(args: &[&str], arguments: Value) -> Value {
    let v = answer(
        args,
        "tools/call",
        json!({"name": "search_code", "arguments": arguments}),
    );
    v["result"].clone()
}

#[test]
fn a_search_answers_with_the_text_alone() {
    let both = search(&["mcp"], json!({"query": "Needle"}));
    let text = search(&["mcp", "--text-only"], json!({"query": "Needle"}));
    assert!(both["structuredContent"].is_object(), "{both}");
    assert!(
        both["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("func Needle"),
        "{both}"
    );
    // The key is absent, not null or empty, and all else is equal.
    let mut want = both;
    want.as_object_mut().unwrap().remove("structuredContent");
    assert_eq!(text, want);
}

#[test]
fn an_answer_the_server_keeps_in_both_forms_arrives_in_both() {
    let args = json!({"query": "Needle", "response_format": "detailed"});
    let text = search(&["mcp", "--text-only"], args.clone());
    assert!(text["structuredContent"].is_object(), "{text}");
    assert!(text["content"][0]["text"].is_string(), "{text}");
    assert_eq!(text, search(&["mcp"], args));
}

/// A tool error and a protocol error are the same with the flag.
#[test]
fn errors_are_the_same_with_the_flag() {
    let bad = json!({"query": "Needle", "no_such_argument": 1});
    let e = search(&["mcp", "--text-only"], bad.clone());
    assert_eq!(e["isError"], true, "{e}");
    assert!(e["structuredContent"]["error"].is_object(), "{e}");
    assert_eq!(e, search(&["mcp"], bad));

    let ask = |args: &[&str]| answer(args, "tools/call", json!({"name": "no_such_tool"}));
    let e = ask(&["mcp", "--text-only"]);
    assert_eq!(e["error"]["code"], -32602, "{e}");
    assert_eq!(e, ask(&["mcp"]));
}

/// MCP: a tool that declares an `outputSchema` must answer with
/// `structuredContent`. The server declares none, so the bridge relays
/// tools/list as it is and a strict client takes the text alone.
#[test]
fn tools_list_is_the_same_and_declares_no_output_schema() {
    let l = answer(&["mcp", "--text-only"], "tools/list", json!({}));
    let tools = l["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "search_code"), "{l}");
    for t in tools {
        assert!(t.get("inputSchema").is_some(), "{t}");
        assert!(t.get("outputSchema").is_none(), "{t}");
    }
    assert_eq!(l, answer(&["mcp"], "tools/list", json!({})));
}

#[test]
fn the_help_names_the_flag() {
    let r = lfrg_with(&mut Mem::default(), &["mcp", "--help"]);
    assert_eq!(r.code, 0);
    let help = format!("{}{}", r.out(), r.err());
    assert!(help.contains("--text-only"), "{help}");
    assert!(help.contains("Lanternfish-Answer: text"), "{help}");
}
