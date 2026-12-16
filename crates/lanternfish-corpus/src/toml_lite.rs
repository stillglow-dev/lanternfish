//! A strict parser for the small TOML subset that tier files use.
//!
//! The workspace has no `toml` dependency (see the lane's contract change
//! request), so tier files are restricted to this subset and anything outside
//! it is a hard error rather than a silent misparse:
//!
//! - `# comments` and blank lines;
//! - `[table]` headers and `[[array.of.tables]]` headers with bare keys;
//! - `key = value` pairs with bare keys (`A-Za-z0-9_-`);
//! - values: basic strings `"..."` (escapes `\" \\ \n \t \r \uXXXX`),
//!   integers (optional sign, `_` separators), booleans, and single-line
//!   arrays of those values (a trailing comma is allowed).
//!
//! Multi-line strings, literal strings, dotted keys, inline tables, floats
//! and dates are rejected.
// TODO: replace with the `toml` crate once it is added to
// `[workspace.dependencies]` (contract change request).

use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow, bail};

/// A parsed value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// A basic string.
    Str(String),
    /// An integer.
    Int(i64),
    /// A boolean.
    Bool(bool),
    /// A single-line array.
    Array(Vec<Value>),
}

impl Value {
    fn type_name(&self) -> &'static str {
        match self {
            Value::Str(_) => "string",
            Value::Int(_) => "integer",
            Value::Bool(_) => "boolean",
            Value::Array(_) => "array",
        }
    }
}

/// One table: key → value, in key order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Table {
    entries: BTreeMap<String, Value>,
    /// 1-based line of the table header (0 for the root table).
    pub line: usize,
}

impl Table {
    /// Iterate over the keys.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    /// A raw value.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.entries.get(key)
    }

    /// A string value, or an error if present with another type.
    pub fn str(&self, key: &str) -> Result<Option<&str>> {
        match self.entries.get(key) {
            None => Ok(None),
            Some(Value::Str(s)) => Ok(Some(s)),
            Some(v) => bail!(
                "line {}: `{key}` must be a string, not {}",
                self.line,
                v.type_name()
            ),
        }
    }

    /// An integer value.
    pub fn int(&self, key: &str) -> Result<Option<i64>> {
        match self.entries.get(key) {
            None => Ok(None),
            Some(Value::Int(i)) => Ok(Some(*i)),
            Some(v) => bail!(
                "line {}: `{key}` must be an integer, not {}",
                self.line,
                v.type_name()
            ),
        }
    }

    /// A non-negative integer value.
    pub fn uint(&self, key: &str) -> Result<Option<u64>> {
        match self.int(key)? {
            None => Ok(None),
            Some(i) => u64::try_from(i)
                .map(Some)
                .map_err(|_| anyhow!("line {}: `{key}` must not be negative", self.line)),
        }
    }

    /// A boolean value.
    pub fn bool(&self, key: &str) -> Result<Option<bool>> {
        match self.entries.get(key) {
            None => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(v) => bail!(
                "line {}: `{key}` must be a boolean, not {}",
                self.line,
                v.type_name()
            ),
        }
    }

    /// An array of strings.
    pub fn str_array(&self, key: &str) -> Result<Option<Vec<String>>> {
        match self.entries.get(key) {
            None => Ok(None),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| match v {
                    Value::Str(s) => Ok(s.clone()),
                    other => bail!(
                        "line {}: `{key}` must hold strings, not {}",
                        self.line,
                        other.type_name()
                    ),
                })
                .collect::<Result<Vec<_>>>()
                .map(Some),
            Some(v) => bail!(
                "line {}: `{key}` must be an array, not {}",
                self.line,
                v.type_name()
            ),
        }
    }
}

/// A parsed document: the root table, named tables, and arrays of tables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Document {
    /// Keys before the first header.
    pub root: Table,
    /// `[name]` tables.
    pub tables: BTreeMap<String, Table>,
    /// `[[name]]` arrays of tables, in file order.
    pub arrays: BTreeMap<String, Vec<Table>>,
}

enum Target {
    Root,
    Table(String),
    Array(String),
}

/// Parse a document in the supported subset.
pub fn parse(src: &str) -> Result<Document> {
    let mut doc = Document::default();
    let mut target = Target::Root;
    for (idx, raw) in src.lines().enumerate() {
        let lineno = idx + 1;
        let line = strip_comment(raw).with_context(|| format!("line {lineno}"))?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("[[") {
            let name = rest
                .strip_suffix("]]")
                .ok_or_else(|| anyhow!("line {lineno}: malformed array-of-tables header"))?;
            let name = header_name(name, lineno)?;
            if doc.tables.contains_key(&name) {
                bail!("line {lineno}: `{name}` is already a table");
            }
            doc.arrays.entry(name.clone()).or_default().push(Table {
                entries: BTreeMap::new(),
                line: lineno,
            });
            target = Target::Array(name);
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let name = rest
                .strip_suffix(']')
                .ok_or_else(|| anyhow!("line {lineno}: malformed table header"))?;
            let name = header_name(name, lineno)?;
            if doc.tables.contains_key(&name) || doc.arrays.contains_key(&name) {
                bail!("line {lineno}: duplicate table `{name}`");
            }
            doc.tables.insert(
                name.clone(),
                Table {
                    entries: BTreeMap::new(),
                    line: lineno,
                },
            );
            target = Target::Table(name);
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| anyhow!("line {lineno}: expected `key = value`"))?;
        let key = key.trim();
        if !is_bare_key(key) {
            bail!("line {lineno}: unsupported key {key:?} (bare keys only)");
        }
        let mut p = ValueParser {
            s: value.trim().as_bytes(),
            pos: 0,
        };
        let v = p
            .value()
            .with_context(|| format!("line {lineno}: value of `{key}`"))?;
        p.skip_ws();
        if p.pos != p.s.len() {
            bail!("line {lineno}: trailing characters after value of `{key}`");
        }
        let table = match &target {
            Target::Root => &mut doc.root,
            Target::Table(n) => doc.tables.get_mut(n).expect("table was inserted"),
            Target::Array(n) => doc
                .arrays
                .get_mut(n)
                .and_then(|v| v.last_mut())
                .expect("array table was inserted"),
        };
        if table.entries.insert(key.to_string(), v).is_some() {
            bail!("line {lineno}: duplicate key `{key}`");
        }
    }
    Ok(doc)
}

fn header_name(name: &str, lineno: usize) -> Result<String> {
    let name = name.trim();
    if name.split('.').all(is_bare_key) {
        Ok(name.to_string())
    } else {
        bail!("line {lineno}: unsupported table name {name:?}")
    }
}

fn is_bare_key(k: &str) -> bool {
    !k.is_empty()
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Remove a `#` comment that is outside any string.
fn strip_comment(line: &str) -> Result<&str> {
    let bytes = line.as_bytes();
    let mut in_str = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_str => i += 1,
            b'"' => in_str = !in_str,
            b'#' if !in_str => return Ok(&line[..i]),
            _ => {}
        }
        i += 1;
    }
    if in_str {
        bail!("unterminated string");
    }
    Ok(line)
}

struct ValueParser<'a> {
    s: &'a [u8],
    pos: usize,
}

impl ValueParser<'_> {
    fn skip_ws(&mut self) {
        while self.pos < self.s.len() && matches!(self.s[self.pos], b' ' | b'\t') {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    fn value(&mut self) -> Result<Value> {
        self.skip_ws();
        match self.peek() {
            None => bail!("missing value"),
            Some(b'"') => self.string().map(Value::Str),
            Some(b'[') => self.array(),
            Some(b't' | b'f') => self.boolean(),
            Some(b'\'') => bail!("literal strings are not supported"),
            Some(b'{') => bail!("inline tables are not supported"),
            Some(_) => self.integer(),
        }
    }

    fn string(&mut self) -> Result<String> {
        if self.s[self.pos..].starts_with(b"\"\"\"") {
            bail!("multi-line strings are not supported");
        }
        self.pos += 1;
        let mut out = Vec::new();
        loop {
            let Some(b) = self.peek() else {
                bail!("unterminated string");
            };
            self.pos += 1;
            match b {
                b'"' => break,
                b'\\' => {
                    let Some(e) = self.peek() else {
                        bail!("unterminated escape");
                    };
                    self.pos += 1;
                    match e {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'r' => out.push(b'\r'),
                        b'u' => {
                            let hex = self
                                .s
                                .get(self.pos..self.pos + 4)
                                .ok_or_else(|| anyhow!("short \\u escape"))?;
                            let hex = std::str::from_utf8(hex)?;
                            let cp = u32::from_str_radix(hex, 16)
                                .map_err(|_| anyhow!("bad \\u escape {hex:?}"))?;
                            let c = char::from_u32(cp)
                                .ok_or_else(|| anyhow!("bad code point {cp:#x}"))?;
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                            self.pos += 4;
                        }
                        other => bail!("unsupported escape \\{}", other as char),
                    }
                }
                b if b < 0x20 && b != b'\t' => bail!("control character in string"),
                b => out.push(b),
            }
        }
        String::from_utf8(out).map_err(|_| anyhow!("string is not UTF-8"))
    }

    fn array(&mut self) -> Result<Value> {
        self.pos += 1;
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => bail!("unterminated array (arrays must be on one line)"),
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => {}
            }
            items.push(self.value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {}
                _ => bail!("expected `,` or `]` in array"),
            }
        }
    }

    fn boolean(&mut self) -> Result<Value> {
        for (word, v) in [(&b"true"[..], true), (&b"false"[..], false)] {
            if self.s[self.pos..].starts_with(word) {
                self.pos += word.len();
                return Ok(Value::Bool(v));
            }
        }
        bail!("unsupported value")
    }

    fn integer(&mut self) -> Result<Value> {
        let start = self.pos;
        while self.pos < self.s.len()
            && (self.s[self.pos].is_ascii_alphanumeric() || b"+-_.:".contains(&self.s[self.pos]))
        {
            self.pos += 1;
        }
        let tok = std::str::from_utf8(&self.s[start..self.pos])?;
        let digits = tok.strip_prefix(['+', '-']).unwrap_or(tok);
        let ok = !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit() || b == b'_')
            && !digits.starts_with('_')
            && !digits.ends_with('_')
            && !digits.contains("__");
        if !ok {
            bail!(
                "unsupported value {tok:?} (strings must be quoted; floats and dates are not supported)"
            );
        }
        tok.replace('_', "")
            .parse::<i64>()
            .map(Value::Int)
            .map_err(|e| anyhow!("bad integer {tok:?}: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tables_and_arrays() {
        let doc = parse(
            r#"
# header comment
top = 1
[tier]
name = "T0"   # trailing comment
max = 6_000_000_000
flag = true
[[repo]]
url = "https://example.com/a#b.git"
tags = ["x", "y",]
[[repo]]
url = "https://example.com/\"q\"é"
neg = -3
"#,
        )
        .unwrap();
        assert_eq!(doc.root.int("top").unwrap(), Some(1));
        let tier = &doc.tables["tier"];
        assert_eq!(tier.str("name").unwrap(), Some("T0"));
        assert_eq!(tier.uint("max").unwrap(), Some(6_000_000_000));
        assert_eq!(tier.bool("flag").unwrap(), Some(true));
        let repos = &doc.arrays["repo"];
        assert_eq!(repos.len(), 2);
        assert_eq!(
            repos[0].str("url").unwrap(),
            Some("https://example.com/a#b.git")
        );
        assert_eq!(
            repos[0].str_array("tags").unwrap(),
            Some(vec!["x".to_string(), "y".to_string()])
        );
        assert_eq!(
            repos[1].str("url").unwrap(),
            Some("https://example.com/\"q\"é")
        );
        assert_eq!(repos[1].int("neg").unwrap(), Some(-3));
        assert!(repos[1].uint("neg").is_err());
        assert!(repos[1].str("neg").is_err());
    }

    #[test]
    fn rejects_unsupported_syntax() {
        for bad in [
            "a = 'lit'",
            "a = \"\"\"multi\"\"\"",
            "a = {x = 1}",
            "a.b = 1",
            "a = 1.5",
            "a = bare",
            "a = [1, 2",
            "a = \"open",
            "a = 1\na = 2",
            "[t]\n[t]",
            "[[t]]\n[t]",
            "novalue",
            "a = 1 2",
            "a = 1__0",
        ] {
            assert!(parse(bad).is_err(), "accepted {bad:?}");
        }
    }
}
