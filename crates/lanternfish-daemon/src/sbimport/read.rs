//! Reading the input (design `sb-import.md` §3): size and shape bounds, a
//! comment-stripping pre-scan with depth, duplicate-key and length checks,
//! the parse to `serde_json::Value`, and the version gate.
//!
//! Every error is fixed text plus a sanitised pointer or a line and
//! column: never an input value (§8.4).

use std::collections::HashSet;

use serde_json::Value;

use super::walk::{Node, key_seg};
use super::{ErrorKind, ImportError};

/// Input size cap **[T]**.
pub const MAX_INPUT: usize = 4 << 20;
/// Nesting depth cap **[T]** (the schema's deepest path is 7).
pub const MAX_DEPTH: usize = 24;
/// String length cap, in raw bytes between the quotes **[T]**.
pub const MAX_STRING: usize = 8 << 10;
/// Elements per array **[T]**.
pub const MAX_ARRAY: usize = 10_000;
/// Keys per object **[T]**.
pub const MAX_KEYS: usize = 10_000;
/// Connections per file **[T]**.
pub const MAX_CONNECTIONS: usize = 1_000;

/// The schema family this build reads (§3.3).
pub const TARGET: &str = "v3 as of release 6.1.3";

/// The v3 top-level keys (S2).
pub const TOP_LEVEL: &[&str] = &[
    "$schema",
    "settings",
    "contexts",
    "environmentOverrides",
    "connections",
    "models",
    "apps",
    "identityProviders",
];

enum Frame {
    Obj {
        keys: HashSet<String>,
        /// The pointer segment of the current key (sanitised).
        cur: Option<String>,
        nkeys: usize,
        want_key: bool,
    },
    Arr {
        idx: usize,
    },
}

fn pointer(stack: &[Frame]) -> String {
    let mut p = String::new();
    for f in stack {
        match f {
            Frame::Obj { cur: Some(c), .. } => {
                p.push('/');
                p.push_str(c);
            }
            Frame::Obj { cur: None, .. } => {}
            Frame::Arr { idx } => {
                p.push('/');
                p.push_str(&idx.to_string());
            }
        }
    }
    p
}

/// Line and column (1-based, bytes) of an offset.
fn line_col(input: &[u8], at: usize) -> (usize, usize) {
    let at = at.min(input.len());
    let line = 1 + input[..at].iter().filter(|&&b| b == b'\n').count();
    let col = 1 + at
        - input[..at]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |p| p + 1);
    (line, col)
}

fn syntax(input: &[u8], at: usize, what: &str) -> ImportError {
    let (l, c) = line_col(input, at);
    ImportError::new(ErrorKind::Syntax, format!("{what} at line {l} column {c}"))
}

fn bound(ptr: &str, what: &str) -> ImportError {
    let at = if ptr.is_empty() { "/" } else { ptr };
    ImportError::new(ErrorKind::Bound, format!("{what} at {at}"))
}

fn hex4(b: &[u8]) -> Option<u32> {
    if b.len() < 4 {
        return None;
    }
    let s = std::str::from_utf8(&b[..4]).ok()?;
    u32::from_str_radix(s, 16).ok()
}

/// Decode a JSON string body (without the quotes). `None` on an invalid
/// escape, a lone surrogate or bytes that are not UTF-8.
pub fn decode(raw: &[u8]) -> Option<String> {
    let mut out: Vec<u8> = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b != b'\\' {
            out.push(b);
            i += 1;
            continue;
        }
        let e = *raw.get(i + 1)?;
        i += 2;
        let c = match e {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let hi = hex4(&raw[i..])?;
                i += 4;
                if (0xD800..0xDC00).contains(&hi) {
                    if raw.get(i..i + 2)? != b"\\u" {
                        return None;
                    }
                    let lo = hex4(&raw[i + 2..])?;
                    if !(0xDC00..0xE000).contains(&lo) {
                        return None;
                    }
                    i += 6;
                    char::from_u32(0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00))?
                } else {
                    char::from_u32(hi)?
                }
            }
            _ => return None,
        };
        let mut buf = [0u8; 4];
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }
    String::from_utf8(out).ok()
}

/// The pre-scan (§3.2): blank `//` and `/* */` comments outside strings
/// (newlines kept, so lines and columns stay true), and refuse excess
/// depth, long strings, long arrays, many keys, duplicate keys (compared
/// after unescaping), trailing commas and unterminated comments or
/// strings. One linear pass, no recursion.
pub fn strip(input: &[u8]) -> Result<Vec<u8>, ImportError> {
    if input.len() > MAX_INPUT {
        return Err(ImportError::new(
            ErrorKind::TooLarge,
            format!("the input is larger than {MAX_INPUT} bytes"),
        ));
    }
    // A leading UTF-8 byte-order mark is refused (§3.4): Sourcebot reads
    // the file with readFile(.., 'utf-8'), which keeps U+FEFF, and
    // strip-json-comments (5.0.2 read; 5.0.1 unverified) does not remove
    // it, so JSON.parse rejects the file. Anywhere else U+FEFF stays and is
    // refused where it would matter.
    if input.starts_with(b"\xef\xbb\xbf") {
        return Err(ImportError::new(
            ErrorKind::Syntax,
            "the file starts with a byte-order mark (U+FEFF), which Sourcebot's JSON reader \
             rejects; save the file as UTF-8 without a byte-order mark"
                .into(),
        ));
    }
    let mut out = input.to_vec();
    let mut stack: Vec<Frame> = Vec::new();
    let mut after_comma = false;
    let mut i = 0;
    while i < out.len() {
        let b = out[i];
        match b {
            b'/' if out.get(i + 1) == Some(&b'/') => {
                while i < out.len() && out[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
                continue;
            }
            b'/' if out.get(i + 1) == Some(&b'*') => {
                let start = i;
                let end = out[i + 2..]
                    .windows(2)
                    .position(|w| w == b"*/")
                    .map(|p| i + 2 + p + 2)
                    .ok_or_else(|| syntax(input, start, "unterminated comment"))?;
                for b in &mut out[start..end] {
                    if *b != b'\n' {
                        *b = b' ';
                    }
                }
                i = end;
                continue;
            }
            b'"' => {
                let start = i;
                i += 1;
                while i < out.len() && out[i] != b'"' {
                    i += if out[i] == b'\\' { 2 } else { 1 };
                }
                if i >= out.len() {
                    return Err(syntax(input, start, "unterminated string"));
                }
                let raw = &out[start + 1..i];
                if raw.len() > MAX_STRING {
                    return Err(bound(
                        &pointer(&stack),
                        &format!("a string longer than {MAX_STRING} bytes"),
                    ));
                }
                // The pointer of the enclosing object (its own key is held by
                // the frame below it).
                let parent = pointer(&stack[..stack.len().saturating_sub(1)]);
                if let Some(Frame::Obj {
                    keys,
                    cur,
                    nkeys,
                    want_key,
                }) = stack.last_mut()
                    && *want_key
                {
                    let key = decode(raw).ok_or_else(|| {
                        syntax(input, start, "invalid escape or encoding in an object key")
                    })?;
                    *nkeys += 1;
                    if *nkeys > MAX_KEYS {
                        return Err(bound(
                            &parent,
                            &format!("an object with more than {MAX_KEYS} keys"),
                        ));
                    }
                    let seg = key_seg(&key, *nkeys);
                    if !keys.insert(key) {
                        return Err(ImportError::new(
                            ErrorKind::Duplicate,
                            format!("duplicate key at {parent}/{seg}"),
                        ));
                    }
                    *cur = Some(seg);
                    *want_key = false;
                }
                after_comma = false;
            }
            b'{' | b'[' => {
                stack.push(if b == b'{' {
                    Frame::Obj {
                        keys: HashSet::new(),
                        cur: None,
                        nkeys: 0,
                        want_key: true,
                    }
                } else {
                    Frame::Arr { idx: 0 }
                });
                if stack.len() > MAX_DEPTH {
                    return Err(bound(
                        &pointer(&stack[..stack.len() - 1]),
                        &format!("nesting deeper than {MAX_DEPTH}"),
                    ));
                }
                after_comma = false;
            }
            b'}' | b']' => {
                if after_comma {
                    return Err(syntax(input, i, "trailing comma"));
                }
                stack.pop();
                after_comma = false;
            }
            b',' => {
                match stack.last_mut() {
                    Some(Frame::Obj { want_key, .. }) => *want_key = true,
                    Some(Frame::Arr { idx }) => {
                        *idx += 1;
                        if *idx + 1 > MAX_ARRAY {
                            stack.pop();
                            return Err(bound(
                                &pointer(&stack),
                                &format!("an array longer than {MAX_ARRAY} elements"),
                            ));
                        }
                    }
                    None => {}
                }
                after_comma = true;
            }
            b' ' | b'\t' | b'\n' | b'\r' => {}
            _ => after_comma = false,
        }
        i += 1;
    }
    Ok(out)
}

/// Parse the stripped bytes. A syntax error is its category, line and
/// column only (never the error's `Display`, which may quote input).
pub fn parse(stripped: &[u8]) -> Result<Value, ImportError> {
    serde_json::from_slice::<Value>(stripped).map_err(|e| {
        let what = match e.classify() {
            serde_json::error::Category::Eof => "unexpected end of input",
            serde_json::error::Category::Syntax => "syntax error",
            serde_json::error::Category::Data => "invalid data",
            serde_json::error::Category::Io => "read error",
        };
        ImportError::new(
            ErrorKind::Syntax,
            format!("{what} at line {} column {}", e.line(), e.column()),
        )
    })
}

fn version_seg(schema: &str) -> Option<&str> {
    let rest = schema.strip_suffix("/index.json")?;
    Some(rest.rsplit('/').next().unwrap_or(""))
}

fn is_vn(s: &str) -> bool {
    s.len() >= 2 && s.len() <= 4 && s.starts_with('v') && s[1..].bytes().all(|b| b.is_ascii_digit())
}

/// The version gate (§3.3, OD13): a v3-shaped top-level object, with
/// `$schema` absent or naming `v3`.
pub fn gate(v: &Value) -> Result<(), ImportError> {
    let root = Node::root(v);
    let Some(top) = root.obj() else {
        return Err(ImportError::new(
            ErrorKind::Shape,
            "the file is not a JSON object".into(),
        ));
    };
    let v2 = || {
        ImportError::new(
            ErrorKind::Version,
            "this is the v2 (or v1) configuration format; convert it to the v3 format first".into(),
        )
    };
    if top.contains_key("repos") {
        return Err(v2());
    }
    if let Some(s) = top.get("$schema") {
        let unsupported = |what: String| {
            ImportError::new(
                ErrorKind::Version,
                format!("{what} is not supported; this build reads {TARGET}"),
            )
        };
        let Some(s) = s.as_str() else {
            return Err(unsupported("a $schema that is not a string".into()));
        };
        match version_seg(s) {
            Some("v3") => {}
            Some("v1" | "v2") => return Err(v2()),
            Some(seg) if is_vn(seg) => return Err(unsupported(format!("schema version {seg}"))),
            _ => return Err(unsupported("this schema version".into())),
        }
    }
    if let Some(p) = root.unknown_keys(TOP_LEVEL).first() {
        return Err(ImportError::new(
            ErrorKind::Shape,
            format!(
                "unknown top-level key at {p}: a key this build does not know could narrow the \
                 whole file, so the file is refused"
            ),
        ));
    }
    if let Some(c) = top.get("connections") {
        let Some(m) = c.as_object() else {
            return Err(ImportError::new(
                ErrorKind::Shape,
                "/connections is not an object".into(),
            ));
        };
        if m.len() > MAX_CONNECTIONS {
            return Err(bound(
                "/connections",
                &format!("more than {MAX_CONNECTIONS} connections"),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(b: &str) -> String {
        String::from_utf8(strip(b.as_bytes()).unwrap()).unwrap()
    }

    #[test]
    fn decode_keys() {
        assert_eq!(decode(br"a\u0062").as_deref(), Some("ab"));
        assert_eq!(decode(br"\ud83d\ude00").as_deref(), Some("\u{1F600}"));
        assert_eq!(decode(br"\ud83d"), None, "lone high surrogate");
        assert_eq!(decode(br"\ude00"), None, "lone low surrogate");
        assert_eq!(decode(br"\x"), None);
        assert_eq!(decode(br"\u12"), None);
    }

    #[test]
    fn comments_blank_outside_strings() {
        assert_eq!(s("{\"a\":1}// c\n"), "{\"a\":1}    \n");
        assert_eq!(s("{/* x\ny */}"), "{    \n    }");
        assert_eq!(s(r#"{"u":"https://x/*y*/"}"#), r#"{"u":"https://x/*y*/"}"#);
        assert_eq!(s(r#"{"u":"a\"//b"}"#), r#"{"u":"a\"//b"}"#);
    }
}
