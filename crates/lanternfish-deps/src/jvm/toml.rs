//! A bounded TOML-subset reader, enough for Gradle version catalogs
//! (`gradle/*.versions.toml`): `[table]` headers, bare / quoted / dotted
//! keys, basic and literal strings (single- and multi-line), inline tables,
//! arrays, and scalar values kept as text. Nothing here panics.

/// A TOML value. Scalars other than strings keep their source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Value {
    Str(String),
    Table(Vec<(String, Value)>),
    Array(Vec<Value>),
    Other(String),
}

impl Value {
    /// The value at a dotted path inside nested tables.
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Table(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
}

/// One `key = value` line of a table: the (possibly dotted) key, the value
/// and the 1-based line of the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub key: Vec<String>,
    pub value: Value,
    pub line: u32,
}

/// A document as `(table header, entries)` in source order. Entries before
/// any header are under `""`.
pub(crate) type Document = Vec<(String, Vec<Entry>)>;

/// Why a document was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TomlError {
    pub line: u32,
    pub message: String,
    pub depth_cap: bool,
}

/// Most keys in one inline table (dotted-key inserts scan the table).
const MAX_INLINE_ENTRIES: usize = 1024;

struct P<'a> {
    s: &'a str,
    i: usize,
    line: u32,
    max_nesting: usize,
}

impl P<'_> {
    fn peek(&self) -> Option<char> {
        self.s.get(self.i..).and_then(|r| r.chars().next())
    }

    fn rest(&self) -> &str {
        self.s.get(self.i..).unwrap_or("")
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.i += c.len_utf8();
        if c == '\n' {
            self.line = self.line.saturating_add(1);
        }
        Some(c)
    }

    fn err(&self, m: impl Into<String>) -> TomlError {
        TomlError {
            line: self.line,
            message: m.into(),
            depth_cap: false,
        }
    }

    /// Spaces and tabs only.
    fn skip_inline_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\r')) {
            self.bump();
        }
    }

    fn skip_comment(&mut self) {
        if self.peek() == Some('#') {
            while self.peek().is_some_and(|c| c != '\n') {
                self.bump();
            }
        }
    }

    /// Whitespace, newlines and comments.
    fn skip_all_ws(&mut self) {
        loop {
            self.skip_inline_ws();
            match self.peek() {
                Some('#') => self.skip_comment(),
                Some('\n') => {
                    self.bump();
                }
                _ => break,
            }
        }
    }

    fn key_part(&mut self) -> Result<String, TomlError> {
        self.skip_inline_ws();
        match self.peek() {
            Some('"') | Some('\'') => match self.string()? {
                Value::Str(s) => Ok(s),
                _ => Err(self.err("bad quoted key")),
            },
            _ => {
                let start = self.i;
                while self
                    .peek()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                {
                    self.bump();
                }
                if self.i == start {
                    return Err(self.err("expected a key"));
                }
                Ok(self.s.get(start..self.i).unwrap_or("").to_string())
            }
        }
    }

    fn key(&mut self) -> Result<Vec<String>, TomlError> {
        let mut parts = vec![self.key_part()?];
        loop {
            self.skip_inline_ws();
            if self.peek() == Some('.') {
                self.bump();
                parts.push(self.key_part()?);
                if parts.len() > self.max_nesting {
                    return Err(TomlError {
                        line: self.line,
                        message: "dotted key too deep".into(),
                        depth_cap: true,
                    });
                }
            } else {
                return Ok(parts);
            }
        }
    }

    fn string(&mut self) -> Result<Value, TomlError> {
        let quote = self.bump().ok_or_else(|| self.err("expected a string"))?;
        let triple: String = std::iter::repeat_n(quote, 2).collect();
        let multi = self.rest().starts_with(&triple);
        if multi {
            self.bump();
            self.bump();
            // A newline right after the opening delimiter is trimmed.
            if self.peek() == Some('\n') {
                self.bump();
            }
        }
        let mut out = String::new();
        loop {
            let Some(c) = self.bump() else {
                return Err(self.err("unterminated string"));
            };
            if c == quote {
                if !multi {
                    return Ok(Value::Str(out));
                }
                if self.rest().starts_with(&triple) {
                    self.bump();
                    self.bump();
                    return Ok(Value::Str(out));
                }
                out.push(c);
                continue;
            }
            if c == '\n' && !multi {
                return Err(self.err("newline in string"));
            }
            if c == '\\' && quote == '"' {
                match self.bump() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(u @ ('u' | 'U')) => {
                        let n = if u == 'u' { 4 } else { 8 };
                        let hex: String = (0..n).filter_map(|_| self.bump()).collect();
                        match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                            Some(ch) => out.push(ch),
                            None => return Err(self.err("bad unicode escape")),
                        }
                    }
                    Some('\n') if multi => {
                        // Line-ending backslash: trim following whitespace.
                        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
                            self.bump();
                        }
                    }
                    _ => return Err(self.err("bad escape")),
                }
                continue;
            }
            out.push(c);
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, TomlError> {
        if depth > self.max_nesting {
            return Err(TomlError {
                line: self.line,
                message: format!("nesting deeper than {}", self.max_nesting),
                depth_cap: true,
            });
        }
        self.skip_inline_ws();
        match self.peek() {
            Some('"') | Some('\'') => self.string(),
            Some('{') => {
                self.bump();
                let mut kv: Vec<(String, Value)> = Vec::new();
                loop {
                    self.skip_inline_ws();
                    if self.peek() == Some('}') {
                        self.bump();
                        return Ok(Value::Table(kv));
                    }
                    let key = self.key()?;
                    self.skip_inline_ws();
                    if self.bump() != Some('=') {
                        return Err(self.err("expected '=' in inline table"));
                    }
                    let v = self.value(depth + 1)?;
                    if kv.len() >= MAX_INLINE_ENTRIES {
                        return Err(TomlError {
                            line: self.line,
                            message: format!(
                                "inline table with more than {MAX_INLINE_ENTRIES} keys"
                            ),
                            depth_cap: true,
                        });
                    }
                    insert(&mut kv, &key, v);
                    self.skip_inline_ws();
                    match self.bump() {
                        Some(',') => {}
                        Some('}') => return Ok(Value::Table(kv)),
                        _ => return Err(self.err("expected ',' or '}' in inline table")),
                    }
                }
            }
            Some('[') => {
                self.bump();
                let mut items = Vec::new();
                loop {
                    self.skip_all_ws();
                    if self.peek() == Some(']') {
                        self.bump();
                        return Ok(Value::Array(items));
                    }
                    items.push(self.value(depth + 1)?);
                    self.skip_all_ws();
                    match self.bump() {
                        Some(',') => {}
                        Some(']') => return Ok(Value::Array(items)),
                        _ => return Err(self.err("expected ',' or ']' in array")),
                    }
                }
            }
            Some(_) => {
                let start = self.i;
                while self
                    .peek()
                    .is_some_and(|c| !matches!(c, ',' | ']' | '}' | '\n' | '#' | '\r'))
                {
                    self.bump();
                }
                let t = self.s.get(start..self.i).unwrap_or("").trim();
                if t.is_empty() {
                    return Err(self.err("expected a value"));
                }
                Ok(Value::Other(t.to_string()))
            }
            None => Err(self.err("expected a value")),
        }
    }
}

/// Insert `v` at a dotted `key` path, creating intermediate tables.
fn insert(kv: &mut Vec<(String, Value)>, key: &[String], v: Value) {
    let Some((first, rest)) = key.split_first() else {
        return;
    };
    if rest.is_empty() {
        kv.push((first.clone(), v));
        return;
    }
    if let Some((_, Value::Table(inner))) = kv.iter_mut().find(|(k, _)| k == first) {
        insert(inner, rest, v);
        return;
    }
    let mut inner = Vec::new();
    insert(&mut inner, rest, v);
    kv.push((first.clone(), Value::Table(inner)));
}

/// Parse a document. `max_nesting` bounds inline-table / array depth and
/// dotted-key length; `max_entries` bounds the number of entries.
pub(crate) fn parse(
    src: &str,
    max_nesting: usize,
    max_entries: usize,
) -> Result<Document, TomlError> {
    let mut p = P {
        s: src,
        i: 0,
        line: 1,
        max_nesting,
    };
    let mut doc: Document = vec![(String::new(), Vec::new())];
    let mut n = 0usize;
    loop {
        p.skip_all_ws();
        let Some(c) = p.peek() else {
            break;
        };
        if c == '[' {
            p.bump();
            let array_table = p.peek() == Some('[');
            if array_table {
                p.bump();
            }
            let key = p.key()?;
            p.skip_inline_ws();
            if p.bump() != Some(']') || (array_table && p.bump() != Some(']')) {
                return Err(p.err("malformed table header"));
            }
            doc.push((key.join("."), Vec::new()));
        } else {
            let line = p.line;
            let key = p.key()?;
            p.skip_inline_ws();
            if p.bump() != Some('=') {
                return Err(p.err("expected '='"));
            }
            let value = p.value(0)?;
            n += 1;
            if n > max_entries {
                return Err(TomlError {
                    line,
                    message: format!("more than {max_entries} entries"),
                    depth_cap: true,
                });
            }
            if let Some((_, entries)) = doc.last_mut() {
                entries.push(Entry { key, value, line });
            }
        }
        p.skip_inline_ws();
        p.skip_comment();
        match p.peek() {
            None | Some('\n') => {}
            Some(_) => return Err(p.err("trailing characters after value")),
        }
    }
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_catalog_shapes() {
        let src = r#"
# comment
[versions]
kotlin = "2.0" # trailing
"quoted.key" = 'lit'
rich = { strictly = "[1,2[", prefer = "1.5" }

[libraries]
a = "g:a:1"
b = { module = "g:b", version.ref = "kotlin" }
c = { group = "g", name = "c", version = { require = "3" } }

[bundles]
both = [
  "a", # one
  "b",
]
[plugins]
p = { id = "x.y", version = "1" }
flag = true
ml = """
multi"""
"#;
        let doc = parse(src, 8, 100).unwrap();
        let get = |t: &str| &doc.iter().find(|(h, _)| h == t).unwrap().1;
        let v = get("versions");
        assert_eq!(v[0].key, ["kotlin"]);
        assert_eq!(v[0].line, 4);
        assert_eq!(v[1].key, ["quoted.key"]);
        assert_eq!(
            v[2].value.get("strictly").and_then(Value::as_str),
            Some("[1,2[")
        );
        let l = get("libraries");
        assert_eq!(
            l[1].value
                .get("version")
                .and_then(|v| v.get("ref"))
                .and_then(Value::as_str),
            Some("kotlin")
        );
        assert_eq!(
            l[2].value
                .get("version")
                .and_then(|v| v.get("require"))
                .and_then(Value::as_str),
            Some("3")
        );
        assert_eq!(
            get("bundles")[0].value,
            Value::Array(vec![Value::Str("a".into()), Value::Str("b".into())])
        );
        let p = get("plugins");
        assert_eq!(p[1].value, Value::Other("true".into()));
        assert_eq!(p[2].value, Value::Str("multi".into()));
    }

    #[test]
    fn rejects_bad_and_deep_input() {
        assert!(parse("a = ", 8, 100).is_err());
        assert!(parse("a = \"x", 8, 100).is_err());
        assert!(parse("[x", 8, 100).is_err());
        assert!(parse("a = \"x\" b", 8, 100).is_err());
        let deep = format!("a = {}1{}", "[".repeat(20), "]".repeat(20));
        assert!(parse(&deep, 8, 100).unwrap_err().depth_cap);
        let many = "a = 1\n".repeat(20);
        assert!(parse(&many, 8, 10).unwrap_err().depth_cap);
    }

    #[test]
    fn never_panics_on_truncations() {
        let src = "[v]\nk = { a.b = \"é\\u00e9\", c = ['x', \"\"\"y\"\"\"] }\n";
        for i in 0..=src.len() {
            if let Some(s) = src.get(..i) {
                let _ = parse(s, 8, 100);
            }
        }
    }
}
