//! `lfrg mcp`: a stdio MCP server that forwards every JSON-RPC message
//! to the server's `/mcp` (design `docs/design/lfrg-mcp.md` §5).
//!
//! The agent's config holds only `lfrg mcp`: no token, no certificate.
//! lfrg's own server, pin and token sources apply. One message is one
//! POST; nothing from an answer is kept but protocol state (the
//! negotiated `MCP-Protocol-Version` and a session id), so a revoked
//! token fails at the next message. Stdout carries JSON-RPC only.

use std::io::BufRead;
use std::time::Duration;

use clap::Parser;
use serde_json::{Value, json};

use crate::auth::{self, Config, Source};
use crate::escape::Escaper;
use crate::transport::Transport;
use crate::{EXIT_ERROR, Sys, say};

/// Most bytes of one message from the agent [T].
pub const MAX_LINE: usize = 16 << 20;
/// Retries of a 429, as searches do.
const MAX_RETRIES: u32 = 3;

/// With the value `text`, asks the server for an answer's text without its
/// `structuredContent`, where the text says everything. The server's tools
/// declare no `outputSchema`, so MCP allows a result without it, and
/// tools/list is relayed as it is.
const ANSWER_HEADER: &str = "lanternfish-answer";

/// JSON-RPC error codes the bridge makes itself.
pub mod code {
    /// Not JSON.
    pub const PARSE: i64 = -32700;
    /// Too large.
    pub const INVALID_REQUEST: i64 = -32600;
    /// The server's 200 is not JSON.
    pub const INTERNAL: i64 = -32603;
    /// Cannot reach the server (connection, TLS, pin).
    pub const UNREACHABLE: i64 = -32000;
    /// The token was refused (401 after one re-resolve).
    pub const UNAUTHORIZED: i64 = -32001;
    /// The server is not ready (503).
    pub const NOT_READY: i64 = -32002;
    /// Any other HTTP status without a JSON-RPC body.
    pub const HTTP: i64 = -32003;
}

enum Line {
    Eof,
    TooLong,
    Got(Vec<u8>),
}

/// One line of at most `cap` bytes; a longer one is drained to its
/// newline.
fn read_line(r: &mut dyn BufRead, cap: usize) -> std::io::Result<Line> {
    let mut buf = Vec::new();
    let mut long = false;
    let mut any = false;
    loop {
        let avail = match r.fill_buf() {
            Ok(a) => a,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if avail.is_empty() {
            return Ok(match (any, long) {
                (false, _) => Line::Eof,
                (true, true) => Line::TooLong,
                (true, false) => Line::Got(buf),
            });
        }
        any = true;
        let (take, end) = match avail.iter().position(|&b| b == b'\n') {
            Some(i) => (i, Some(i + 1)),
            None => (avail.len(), None),
        };
        if !long {
            if buf.len() + take > cap {
                long = true;
                buf = Vec::new();
            } else {
                buf.extend_from_slice(&avail[..take]);
            }
        }
        r.consume(end.unwrap_or(take));
        if end.is_some() {
            return Ok(if long { Line::TooLong } else { Line::Got(buf) });
        }
    }
}

/// The ids of the requests in `msg` (an object or a batch): the ones a
/// synthesized error must answer. Notifications and responses have none.
fn request_ids(msg: &Value) -> Vec<Value> {
    let one = |m: &Value| match (m.get("method"), m.get("id")) {
        (Some(_), Some(id)) => Some(id.clone()),
        _ => None,
    };
    match msg {
        Value::Array(a) => a.iter().filter_map(one).collect(),
        m => one(m).into_iter().collect(),
    }
}

fn is_jsonrpc(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.contains_key("jsonrpc"),
        Value::Array(a) => !a.is_empty() && a.iter().all(|m| m.get("jsonrpc").is_some()),
        _ => false,
    }
}

/// A header value we may echo: short visible ASCII.
fn header_safe(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|c| (0x21..0x7f).contains(&c))
}

/// The JSON values in an SSE body's `data` fields.
fn sse_messages(body: &[u8]) -> Option<Vec<Value>> {
    let text = std::str::from_utf8(body).ok()?;
    let mut out = Vec::new();
    let mut data: Vec<&str> = Vec::new();
    for line in text.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if !data.is_empty() {
                out.push(serde_json::from_str(&data.join("\n")).ok()?);
                data.clear();
            }
        } else if let Some(d) = line.strip_prefix("data:") {
            data.push(d.strip_prefix(' ').unwrap_or(d));
        }
    }
    Some(out)
}

/// What a re-resolve after a 401 found.
enum Re {
    /// A different token: send again.
    Retry,
    /// Nothing new.
    Same,
    /// client.toml now names another server, pin or token file: this
    /// bridge must not use it (review M1).
    Restart,
}

const RESTART: &str = "lanternfish: client.toml changed since this agent started (lfrg setup ran again); restart your agent to use the new server or certificate";

struct Bridge<'a> {
    t: Box<dyn Transport>,
    server: String,
    url: String,
    cfg: Config,
    token_file: Option<String>,
    token: String,
    source: Source,
    protocol: Option<String>,
    session: Option<String>,
    /// Send [`ANSWER_HEADER`] with every message (`--text-only`).
    text_only: bool,
    esc: &'a Escaper,
    /// Stdout went away: stop quietly.
    gone: bool,
}

impl Bridge<'_> {
    fn emit(&mut self, sys: &mut dyn Sys, v: &Value) {
        if self.gone {
            return;
        }
        let line = serde_json::to_string(v).expect("a value serializes");
        let out = sys.out();
        if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
            self.gone = true;
        }
    }

    /// A synthesized error: one per request id; stderr always.
    fn fail(&mut self, sys: &mut dyn Sys, ids: &[Value], code: i64, msg: &str) {
        let _ = writeln!(sys.err(), "lfrg mcp: {}", self.esc.text(msg));
        for id in ids {
            let v = json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}});
            self.emit(sys, &v);
        }
    }

    /// After a 401: a saved login refreshes once. Any other source is
    /// read again (a re-run `lfrg setup` after `rotate`), but only while
    /// client.toml still names this bridge's server, pin and token file;
    /// otherwise the new token belongs to another server (review M1).
    fn reresolve(&mut self, sys: &mut dyn Sys) -> Re {
        match &self.source {
            Source::Saved(s) => match auth::refresh_saved(sys, self.t.as_ref(), &self.server, s) {
                Some((n, warn)) => {
                    if let Some(w) = warn {
                        let _ = writeln!(sys.err(), "lfrg mcp: {}", self.esc.text(&w));
                    }
                    self.token = n.access_token.clone();
                    self.source = Source::Saved(n);
                    Re::Retry
                }
                None => Re::Same,
            },
            Source::Static => {
                let now = match auth::load_config(sys) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = writeln!(sys.err(), "lfrg mcp: {}", self.esc.text(&e));
                        return Re::Same;
                    }
                };
                let c = &self.cfg;
                if now.server != c.server
                    || now.pin != c.pin
                    || now.pin_chain != c.pin_chain
                    || now.ca_file != c.ca_file
                    || now.token_file != c.token_file
                    || now.token_command != c.token_command
                {
                    return Re::Restart;
                }
                match auth::token(sys, &now, self.token_file.as_deref(), &self.server) {
                    Ok((t, src)) if t != self.token => {
                        self.token = t;
                        self.source = src;
                        Re::Retry
                    }
                    Ok(_) => Re::Same,
                    Err(e) => {
                        let _ = writeln!(sys.err(), "lfrg mcp: {}", self.esc.text(&e));
                        Re::Same
                    }
                }
            }
        }
    }

    fn handle(&mut self, sys: &mut dyn Sys, raw: &[u8]) {
        let msg: Value = match serde_json::from_slice(raw) {
            Ok(v @ (Value::Object(_) | Value::Array(_))) => v,
            _ => {
                self.fail(sys, &[Value::Null], code::PARSE, "Parse error");
                return;
            }
        };
        let ids = request_ids(&msg);
        let initialize = msg.get("method").and_then(Value::as_str) == Some("initialize");
        let mut reresolved = false;
        let mut retries = 0;
        let r = loop {
            let mut h = vec![
                ("authorization", format!("Bearer {}", self.token)),
                ("content-type", "application/json".to_string()),
                ("accept", "application/json, text/event-stream".to_string()),
            ];
            if let Some(p) = &self.protocol {
                h.push(("mcp-protocol-version", p.clone()));
            }
            if let Some(s) = &self.session {
                h.push(("mcp-session-id", s.clone()));
            }
            if self.text_only {
                h.push((ANSWER_HEADER, "text".to_string()));
            }
            let r = match self.t.request("POST", &self.url, &h, Some(raw)) {
                Ok(r) => r,
                // Reached, but its answer's end cannot be told, or it was cut.
                Err(e @ crate::transport::TransportError::Answer(_)) => {
                    let m = format!("lanternfish: {e}");
                    self.fail(sys, &ids, code::INTERNAL, &m);
                    return;
                }
                Err(e) => {
                    let m = format!("lanternfish: cannot reach the server: {e}");
                    self.fail(sys, &ids, code::UNREACHABLE, &m);
                    return;
                }
            };
            match r.status {
                401 if !reresolved => {
                    reresolved = true;
                    match self.reresolve(sys) {
                        Re::Retry => continue,
                        Re::Same => break r,
                        Re::Restart => {
                            self.fail(sys, &ids, code::UNAUTHORIZED, RESTART);
                            return;
                        }
                    }
                }
                429 if retries < MAX_RETRIES => {
                    retries += 1;
                    let wait = r
                        .header("retry-after")
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .map(Duration::from_secs)
                        .unwrap_or(Duration::from_secs(1))
                        .min(Duration::from_secs(30));
                    sys.sleep(wait);
                    continue;
                }
                _ => break r,
            }
        };
        if let Some(s) = r.header("mcp-session-id") {
            if header_safe(s, 256) {
                self.session = Some(s.to_string());
            }
        }
        let ctype = r.header("content-type").unwrap_or("").to_ascii_lowercase();
        if r.status == 200 {
            let values = if ctype.starts_with("text/event-stream") {
                sse_messages(&r.body)
            } else {
                serde_json::from_slice::<Value>(&r.body)
                    .ok()
                    .map(|v| vec![v])
            };
            let Some(values) = values else {
                self.fail(
                    sys,
                    &ids,
                    code::INTERNAL,
                    "lanternfish: the server's answer is not JSON",
                );
                return;
            };
            // Review L1: each response must be JSON-RPC and answer a request
            // this message carried; the server's own requests and
            // notifications (with a method) pass. A request left without
            // an answer gets -32003.
            let mut pending = ids.clone();
            let mut answers = Vec::new();
            let mut dropped = false;
            for v in values {
                let msgs = match v {
                    Value::Array(a) => a,
                    v => vec![v],
                };
                for m in msgs {
                    if !m.is_object() || m.get("jsonrpc").is_none() {
                        dropped = true;
                    } else if m.get("method").is_some() {
                        self.emit(sys, &m);
                    } else if let Some(i) = m
                        .get("id")
                        .and_then(|id| pending.iter().position(|p| p == id))
                    {
                        pending.remove(i);
                        if initialize {
                            if let Some(p) = m["result"]["protocolVersion"].as_str() {
                                if header_safe(p, 32) {
                                    self.protocol = Some(p.to_string());
                                }
                            }
                        }
                        answers.push(m);
                    } else {
                        dropped = true;
                    }
                }
            }
            if dropped {
                let _ = writeln!(
                    sys.err(),
                    "lfrg mcp: dropped part of the server's answer: not a JSON-RPC response to this request"
                );
            }
            if msg.is_array() && !answers.is_empty() {
                self.emit(sys, &Value::Array(answers));
            } else {
                for a in answers {
                    self.emit(sys, &a);
                }
            }
            if !pending.is_empty() {
                self.fail(
                    sys,
                    &pending,
                    code::HTTP,
                    "lanternfish: the server's answer does not answer this request",
                );
            }
            return;
        }
        if r.status == 202 {
            return;
        }
        if let Ok(v) = serde_json::from_slice::<Value>(&r.body) {
            if is_jsonrpc(&v) {
                self.emit(sys, &v);
                return;
            }
        }
        match r.status {
            401 => {
                let m = format!(
                    "lanternfish: {}",
                    auth::refused_message(401, &self.token, &self.source)
                );
                self.fail(sys, &ids, code::UNAUTHORIZED, &m);
            }
            503 => self.fail(
                sys,
                &ids,
                code::NOT_READY,
                "lanternfish: the server is not ready (503); try again shortly",
            ),
            s => {
                let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
                let mut m = format!("lanternfish: HTTP {s} from the server");
                if let Some(c) = v["error"]["code"].as_str() {
                    m.push_str(": ");
                    m.push_str(c);
                }
                self.fail(sys, &ids, code::HTTP, &m);
            }
        }
    }
}

/// `lfrg mcp …`.
pub fn run(argv: Vec<String>, sys: &mut dyn Sys, esc: &Escaper) -> i32 {
    let mut a = argv;
    a.remove(1);
    a[0] = "lfrg mcp".into();
    let cli = match crate::cli::McpCli::try_parse_from(&a) {
        Ok(c) => c,
        Err(e) => {
            let code = if e.use_stderr() { EXIT_ERROR } else { 0 };
            let _ = write!(sys.err(), "{}", e.render());
            return code;
        }
    };
    let start = (|| {
        let cfg = auth::load_config(sys)?;
        let server = crate::server_url(sys, cli.server.as_deref(), &cfg)?;
        let ca = crate::read_ca(cli.ca_file.as_deref().or(cfg.ca_file.as_deref()))?;
        let tls = crate::tls_for(&cfg, ca)?;
        let (token, source) = auth::token(sys, &cfg, cli.token_file.as_deref(), &server)?;
        let t = sys.transport(&tls).map_err(|e| e.to_string())?;
        Ok::<_, String>((cfg, server, token, source, t))
    })();
    let (cfg, server, token, source, t) = match start {
        Ok(x) => x,
        Err(e) => {
            say(sys, &esc.text(&format!("mcp: {e}")));
            return EXIT_ERROR;
        }
    };
    let mut b = Bridge {
        t,
        url: format!("{server}/mcp"),
        server,
        text_only: cli.text_only || cfg.text_only == Some(true),
        cfg,
        token_file: cli.token_file,
        token,
        source,
        protocol: None,
        session: None,
        esc,
        gone: false,
    };
    loop {
        if b.gone {
            return 0;
        }
        let line = match read_line(sys.input(), MAX_LINE) {
            Ok(l) => l,
            Err(e) => {
                say(sys, &esc.text(&format!("mcp: standard input: {e}")));
                return EXIT_ERROR;
            }
        };
        match line {
            Line::Eof => return 0,
            Line::TooLong => b.fail(
                sys,
                &[Value::Null],
                code::INVALID_REQUEST,
                "lanternfish: message too large",
            ),
            Line::Got(mut l) => {
                if l.last() == Some(&b'\r') {
                    l.pop();
                }
                if l.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                b.handle(sys, &l);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_bounded_and_drained() {
        let mut r = std::io::Cursor::new(b"abc\n0123456789\nxy\nlast".to_vec());
        let mut got = Vec::new();
        loop {
            match read_line(&mut r, 5).unwrap() {
                Line::Eof => break,
                Line::TooLong => got.push("<long>".to_string()),
                Line::Got(b) => got.push(String::from_utf8(b).unwrap()),
            }
        }
        assert_eq!(got, ["abc", "<long>", "xy", "last"]);
    }

    #[test]
    fn ids_of_requests_only() {
        assert_eq!(
            request_ids(&json!({"jsonrpc":"2.0","id":7,"method":"x"})),
            vec![json!(7)]
        );
        assert!(request_ids(&json!({"jsonrpc":"2.0","method":"n"})).is_empty());
        assert!(request_ids(&json!({"jsonrpc":"2.0","id":1,"result":{}})).is_empty());
        assert_eq!(
            request_ids(&json!([{"id":"a","method":"x"},{"method":"n"}])),
            vec![json!("a")]
        );
    }

    #[test]
    fn sse_bodies_give_each_data_message() {
        let v = sse_messages(b"event: message\ndata: {\"a\":1}\n\ndata: {\"b\":\ndata: 2}\n\n")
            .unwrap();
        assert_eq!(v, vec![json!({"a":1}), json!({"b":2})]);
    }
}
