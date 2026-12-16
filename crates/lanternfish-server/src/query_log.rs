//! The opt-in query log (design §17.6, as built §21): one JSON line per
//! call, for re-weighting the query classes (strategy P5, the dogfood
//! log). It is not an audit trail.
//!
//! - **Off by default.** `serve --query-log FILE --query-log-key FILE`.
//!   Both files must have no group or other permission bits; the log is
//!   created 0600 and appended to. Neither may be a symlink.
//! - **Key.** 32 bytes, as the raw file content or as 64 hex characters
//!   (one trailing newline allowed). Anything else is refused.
//! - **Principal.** The first 16 bytes of `BLAKE3-keyed(key, principal id)`,
//!   hex. A plain hash of `bob@example.test` would reverse with a
//!   dictionary; a keyed one does not without the key.
//! - **Fields.** `ts` (whole seconds), `principal`, `transport` (`http`,
//!   `mcp`, `api_search`, `ui` for the web UI's tool calls), `tool`, `class`, `args` (with every `snapshot`
//!   and `cursor` value replaced by `true` and every `snippet` by its
//!   byte length), `complete`, `truncation`, `rows`, `error`, `elapsed_ms`
//!   (labelled non-gating).
//! - **Never** tokens, result rows, result paths, content, or
//!   `generation`. Query strings and argument paths are the caller's own
//!   input and are logged; that is why the log is opt-in.
//! - **Bounded.** Past `max_bytes` the log writes one `log_full` line and
//!   stops. It does not rotate. It never fails a request: write errors are
//!   counted and dropped.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::{Map, Value, json};

use crate::clock::Clock;
use crate::error::{ErrorCode, ToolError};
use crate::meta::rfc3339;
use crate::principal::Principal;
use crate::tools::ToolOutput;

/// Default size limit [T].
pub const DEFAULT_MAX_BYTES: u64 = 256 << 20;

/// What a call's outcome contributes to its log line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogOutcome {
    /// The envelope's `complete`.
    pub complete: Option<bool>,
    /// The truncation kind (or the first skip reason on `/api/search`).
    pub truncation: Option<String>,
    /// Result rows.
    pub rows: Option<u64>,
    /// The error code.
    pub error: Option<&'static str>,
}

impl LogOutcome {
    /// An error outcome.
    pub fn error(code: ErrorCode) -> Self {
        LogOutcome {
            error: Some(code.as_str()),
            ..Default::default()
        }
    }

    /// The outcome of a tool call.
    pub fn of(r: &Result<ToolOutput, ToolError>) -> Self {
        match r {
            Err(e) => Self::error(e.code),
            Ok(o) => {
                let s = &o.structured;
                LogOutcome {
                    complete: s.get("complete").and_then(Value::as_bool),
                    truncation: s
                        .pointer("/truncation_reason/kind")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    rows: s.get("results").and_then(rows),
                    error: None,
                }
            }
        }
    }
}

fn rows(v: &Value) -> Option<u64> {
    match v {
        Value::Array(a) => Some(a.len() as u64),
        Value::Object(o) => {
            let n: Vec<u64> = o
                .values()
                .filter_map(|v| v.as_array().map(|a| a.len() as u64))
                .collect();
            (!n.is_empty()).then(|| n.iter().sum())
        }
        _ => None,
    }
}

/// The admission class a tool call runs in, for the log.
pub fn class_of(tool: &str, args: &Value) -> &'static str {
    let exhaustive = matches!(args.get("k"), Some(Value::Null))
        || args.get("mode").and_then(Value::as_str) == Some("repo_counts");
    match tool {
        "search_code" | "explain_query" if exhaustive => "batch",
        _ => "interactive",
    }
}

/// `args` with every `snapshot` and `cursor` value (at any depth) replaced
/// by `true` and every `snippet` string by its byte length.
pub fn redact_args(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut out = Map::with_capacity(o.len());
            for (k, v) in o {
                let r = match k.as_str() {
                    "snapshot" | "cursor" if !v.is_null() => Value::Bool(true),
                    "snippet" => match v {
                        Value::String(s) => json!({ "bytes": s.len() }),
                        Value::Null => Value::Null,
                        _ => Value::Bool(true),
                    },
                    _ => redact_args(v),
                };
                out.insert(k.clone(), r);
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(redact_args).collect()),
        v => v.clone(),
    }
}

/// One log line's inputs.
#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    /// The caller.
    pub principal: &'a Principal,
    /// `http`, `mcp` or `api_search`.
    pub transport: &'static str,
    /// The tool (`search` for `/api/search`).
    pub tool: &'a str,
    /// `interactive` or `batch`: [`class_of`], except that a call refused
    /// as `overloaded` logs the class the in-flight cap used
    /// ([`crate::admission::call_class`]), so the line names the cap hit.
    pub class: &'static str,
    /// The arguments as received (redacted here).
    pub args: &'a Value,
    /// The outcome.
    pub outcome: &'a LogOutcome,
    /// Wall time (non-gating).
    pub elapsed: Duration,
}

struct Inner {
    file: File,
    written: u64,
    full: bool,
}

/// The query log.
pub struct QueryLog {
    key: [u8; 32],
    max_bytes: u64,
    clock: Arc<dyn Clock>,
    inner: Mutex<Inner>,
    dropped: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for QueryLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueryLog")
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

fn check_private(path: &Path, what: &str) -> anyhow::Result<()> {
    let md =
        std::fs::symlink_metadata(path).with_context(|| format!("{what} {}", path.display()))?;
    if !md.file_type().is_file() {
        bail!("{what} {} is not a regular file", path.display());
    }
    let mode = md.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        bail!(
            "{what} {} is accessible by group or others (mode {mode:o}); chmod 600 it",
            path.display()
        );
    }
    Ok(())
}

/// Parse a key file's content: 32 raw bytes, or 64 hex characters with
/// at most one trailing newline.
pub fn parse_key(bytes: &[u8]) -> anyhow::Result<[u8; 32]> {
    let t = bytes
        .strip_suffix(b"\n")
        .map(|b| b.strip_suffix(b"\r").unwrap_or(b))
        .unwrap_or(bytes);
    if t.len() == 64 && t.iter().all(u8::is_ascii_hexdigit) {
        let mut k = [0u8; 32];
        for (i, pair) in t.chunks(2).enumerate() {
            let s = std::str::from_utf8(pair).unwrap_or("00");
            k[i] = u8::from_str_radix(s, 16).unwrap_or(0);
        }
        return Ok(k);
    }
    if bytes.len() == 32 {
        let mut k = [0u8; 32];
        k.copy_from_slice(bytes);
        return Ok(k);
    }
    bail!("the query-log key must be 32 raw bytes or 64 hex characters")
}

impl QueryLog {
    /// Open `log` for appending (creating it 0600) with the key in
    /// `key_file`.
    pub fn open(
        log: &Path,
        key_file: &Path,
        max_bytes: u64,
        clock: Arc<dyn Clock>,
    ) -> anyhow::Result<Self> {
        check_private(key_file, "query-log key")?;
        let mut raw = Vec::new();
        File::open(key_file)
            .and_then(|f| f.take(4096).read_to_end(&mut raw))
            .with_context(|| format!("query-log key {}", key_file.display()))?;
        let key = parse_key(&raw)?;
        if std::fs::symlink_metadata(log).is_ok() {
            check_private(log, "query log")?;
        }
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(log)
            .with_context(|| format!("query log {}", log.display()))?;
        // Re-check what was opened (a race could have swapped the path).
        let md = file.metadata()?;
        if !md.is_file() || md.permissions().mode() & 0o077 != 0 {
            bail!("query log {} is not a private regular file", log.display());
        }
        Ok(QueryLog {
            key,
            max_bytes,
            clock,
            inner: Mutex::new(Inner {
                file,
                written: md.len(),
                full: false,
            }),
            dropped: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// The logged form of a principal id.
    pub fn principal_hash(&self, p: &Principal) -> String {
        let h = blake3::keyed_hash(&self.key, p.id.as_str().as_bytes());
        h.as_bytes()[..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Lines that could not be written.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Append one line. Never fails.
    pub fn record(&self, e: &Entry<'_>) {
        let ts = rfc3339(self.clock.now());
        let line = json!({
            "ts": ts,
            "principal": self.principal_hash(e.principal),
            "transport": e.transport,
            "tool": e.tool,
            "class": e.class,
            "args": redact_args(e.args),
            "complete": e.outcome.complete,
            "truncation": e.outcome.truncation,
            "rows": e.outcome.rows,
            "error": e.outcome.error,
            "elapsed_ms": u64::try_from(e.elapsed.as_millis()).unwrap_or(u64::MAX),
            "elapsed_note": "non-gating",
        });
        let mut bytes = serde_json::to_vec(&line).unwrap_or_default();
        bytes.push(b'\n');
        let Ok(mut inner) = self.inner.lock() else {
            self.dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return;
        };
        if inner.full {
            return;
        }
        if inner.written.saturating_add(bytes.len() as u64) > self.max_bytes {
            inner.full = true;
            let mut full =
                serde_json::to_vec(&json!({"ts": ts, "log_full": true})).unwrap_or_default();
            full.push(b'\n');
            if inner.file.write_all(&full).is_err() {
                self.dropped
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            return;
        }
        match inner.file.write_all(&bytes) {
            Ok(()) => inner.written += bytes.len() as u64,
            Err(_) => {
                self.dropped
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_parse_raw_or_hex_only() {
        let hex = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
        let k = parse_key(hex.as_bytes()).unwrap();
        assert_eq!(k[1], 0x11);
        assert_eq!(parse_key(format!("{hex}\n").as_bytes()).unwrap(), k);
        assert_eq!(parse_key(&[7u8; 32]).unwrap(), [7u8; 32]);
        for bad in [
            &b""[..],
            b"short",
            &[1u8; 31],
            &[1u8; 33],
            &hex.as_bytes()[..62],
        ] {
            assert!(parse_key(bad).is_err());
        }
    }

    #[test]
    fn redaction_replaces_tokens_and_snippets_at_any_depth() {
        let a = json!({
            "query": "x", "snapshot": "lfs1.secret", "cursor": null,
            "target": {"snippet": "fn main() {}", "cursor": "lfc1.abc"},
            "list": [{"snapshot": "s"}],
        });
        let r = redact_args(&a);
        assert_eq!(
            r,
            json!({
                "query": "x", "snapshot": true, "cursor": null,
                "target": {"snippet": {"bytes": 12}, "cursor": true},
                "list": [{"snapshot": true}],
            })
        );
    }

    #[test]
    fn classes() {
        assert_eq!(class_of("search_code", &json!({"k": null})), "batch");
        assert_eq!(
            class_of("search_code", &json!({"mode": "repo_counts"})),
            "batch"
        );
        assert_eq!(class_of("search_code", &json!({"k": 5})), "interactive");
        assert_eq!(class_of("read_file", &json!({"k": null})), "interactive");
    }
}
