//! Sourcebot's own validation of the configuration (design §3.4).
//!
//! Sourcebot v5.1.16 reads the file with `JSON.parse(stripJsonComments(..))`
//! and validates it with ajv 8 (`validateFormats: false`, every other
//! option at its default) against its v3 schema; a file that fails is
//! rejected whole and nothing is indexed. The importer does the same: a
//! file the schema rejects is refused whole (exit 1) with the first
//! failing location, so a constraint the source enforces can never be
//! dropped quietly from a translated connection.
//!
//! The constraints are the table in `schema_table.rs`, generated from the
//! v3 schema files of release 6.1.3 (kept as a test fixture with their
//! licence) and checked against them by `tests/sb_import_schema.rs`. The
//! nine regular expressions the schema uses are hand-coded below with the
//! semantics of a JavaScript `u`-flag regular expression (ajv's default):
//! `\w` is ASCII `[A-Za-z0-9_]`, `\s` is JavaScript's white-space set, `.`
//! is any code point but a line terminator, and `$` is the end of input.

use serde_json::Value;

use super::schema_table::{ROOT, T};
use super::walk::key_seg;

/// A JSON type keyword.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ty {
    Str,
    Num,
    Int,
    Bool,
    Obj,
    Arr,
}

/// A regular expression of the schema, hand-coded (see the module doc).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Re {
    /// `^https?:\/\/[^\s/$.?#].[^\s]*$`
    HttpUrl,
    /// `^(https?:\/\/[^\s/$.?#].[^\s]*|file:\/\/\/[^\s]+)$`
    HttpOrFileUrl,
    /// `^[\w.-]+$`
    Word,
    /// `^[\w.-]+\/[\w.-]+$`
    WordSlashWord,
    /// `^[\w.-]+\/[\w. -]+$`
    WordSlashWords,
    /// `^[\w.-]+\/[\w. -]+\/[\w. -]+$`
    WordSlashWords2,
    /// `^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$`
    Uuid,
    /// `^[a-zA-Z0-9_-]+$`
    Key,
    /// ``^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$``
    HeaderName,
}

/// One schema object: the keywords ajv checks, by index into [`T`].
#[derive(Debug)]
pub struct S {
    /// `file#json-pointer` of the schema object in the fixture.
    pub at: &'static str,
    pub ty: Option<Ty>,
    pub props: &'static [(&'static str, u16)],
    pub required: &'static [&'static str],
    /// `additionalProperties: false`.
    pub closed: bool,
    pub pprops: &'static [(Re, u16)],
    pub items: Option<u16>,
    pub min_items: Option<u64>,
    pub minimum: Option<f64>,
    pub enumv: &'static [&'static str],
    pub konst: Option<&'static str>,
    pub one_of: &'static [u16],
    pub any_of: &'static [u16],
    pub not: Option<u16>,
    pub if_: Option<u16>,
    pub then: Option<u16>,
    pub else_: Option<u16>,
    pub pattern: Option<Re>,
    pub refto: Option<u16>,
}

/// JavaScript's `\s`: WhiteSpace and LineTerminator of ECMA-262.
pub fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// JavaScript's `.` without the `s` flag: not a line terminator.
fn js_dot(c: char) -> bool {
    !matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// `\w` with the `u` flag and no `i`: ASCII only.
fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `[^\s/$.?#].[^\s]*` after the scheme.
fn url_rest(r: &str) -> bool {
    let mut it = r.chars();
    match (it.next(), it.next()) {
        (Some(a), Some(b)) => {
            !js_space(a)
                && !matches!(a, '/' | '$' | '.' | '?' | '#')
                && js_dot(b)
                && it.all(|c| !js_space(c))
        }
        _ => false,
    }
}

fn http_url(s: &str) -> bool {
    s.strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .is_some_and(url_rest)
}

/// One or more characters of a class.
fn plus(s: &str, ok: impl Fn(char) -> bool) -> bool {
    !s.is_empty() && s.chars().all(ok)
}

impl Re {
    /// The schema's text of the expression (checked against the fixture).
    pub fn source(self) -> &'static str {
        match self {
            Re::HttpUrl => r"^https?:\/\/[^\s/$.?#].[^\s]*$",
            Re::HttpOrFileUrl => r"^(https?:\/\/[^\s/$.?#].[^\s]*|file:\/\/\/[^\s]+)$",
            Re::Word => r"^[\w.-]+$",
            Re::WordSlashWord => r"^[\w.-]+\/[\w.-]+$",
            Re::WordSlashWords => r"^[\w.-]+\/[\w. -]+$",
            Re::WordSlashWords2 => r"^[\w.-]+\/[\w. -]+\/[\w. -]+$",
            Re::Uuid => {
                r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$"
            }
            Re::Key => r"^[a-zA-Z0-9_-]+$",
            Re::HeaderName => r"^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$",
        }
    }

    pub fn test(self, s: &str) -> bool {
        let w = |c: char| word(c) || c == '.' || c == '-';
        let ws = |c: char| word(c) || matches!(c, '.' | ' ' | '-');
        match self {
            Re::HttpUrl => http_url(s),
            Re::HttpOrFileUrl => {
                http_url(s)
                    || s.strip_prefix("file:///")
                        .is_some_and(|r| plus(r, |c| !js_space(c)))
            }
            Re::Word => plus(s, w),
            Re::WordSlashWord => s
                .split_once('/')
                .is_some_and(|(a, b)| plus(a, w) && plus(b, w)),
            Re::WordSlashWords => s
                .split_once('/')
                .is_some_and(|(a, b)| plus(a, w) && plus(b, ws)),
            Re::WordSlashWords2 => {
                let p: Vec<&str> = s.split('/').collect();
                p.len() == 3 && plus(p[0], w) && plus(p[1], ws) && plus(p[2], ws)
            }
            Re::Uuid => {
                let p: Vec<&str> = s.split('-').collect();
                p.len() == 5
                    && p.iter()
                        .zip([8, 4, 4, 4, 12])
                        .all(|(x, n)| x.len() == n && x.bytes().all(|b| b.is_ascii_hexdigit()))
            }
            Re::Key => plus(s, |c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            Re::HeaderName => plus(s, |c| {
                c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
            }),
        }
    }
}

fn type_ok(t: Ty, v: &Value) -> bool {
    match t {
        Ty::Str => v.is_string(),
        Ty::Num => v.is_number(),
        // JSON.parse gives 1 for 1.0, which ajv's integer accepts.
        Ty::Int => v
            .as_f64()
            .is_some_and(|f| f.is_finite() && f.fract() == 0.0),
        Ty::Bool => v.is_boolean(),
        Ty::Obj => v.is_object(),
        Ty::Arr => v.is_array(),
    }
}

/// The constant of a schema's `type` property (following one `$ref`).
fn kind_const(i: u16) -> Option<&'static str> {
    let s = &T[i as usize];
    let s = s.refto.map_or(s, |r| &T[r as usize]);
    let (_, j) = s.props.iter().find(|(n, _)| *n == "type")?;
    T[*j as usize].konst
}

/// Validate `v` against schema `i`; on failure the JSON pointer of the
/// first failing value (ajv's `allErrors: false`), keys sanitised (§8.4).
fn check(i: u16, v: &Value, ptr: &str) -> Result<(), String> {
    let s = &T[i as usize];
    let fail = || Err(ptr.to_string());
    if let Some(r) = s.refto {
        check(r, v, ptr)?;
    }
    if let Some(t) = s.ty {
        if !type_ok(t, v) {
            return fail();
        }
    }
    if let Some(c) = s.konst {
        if v.as_str() != Some(c) {
            return fail();
        }
    }
    if !s.enumv.is_empty() && !v.as_str().is_some_and(|x| s.enumv.contains(&x)) {
        return fail();
    }
    if let (Some(re), Some(x)) = (s.pattern, v.as_str()) {
        if !re.test(x) {
            return fail();
        }
    }
    if let (Some(m), Some(x)) = (s.minimum, v.as_f64()) {
        if x < m {
            return fail();
        }
    }
    if let Some(a) = v.as_array() {
        if let Some(m) = s.min_items {
            if (a.len() as u64) < m {
                return fail();
            }
        }
        if let Some(it) = s.items {
            for (k, e) in a.iter().enumerate() {
                check(it, e, &format!("{ptr}/{k}"))?;
            }
        }
    }
    if let Some(o) = v.as_object() {
        for r in s.required {
            if !o.contains_key(*r) {
                return fail();
            }
        }
        for (n, (k, e)) in o.iter().enumerate() {
            let p = format!("{ptr}/{}", key_seg(k, n));
            let mut known = false;
            if let Some((_, j)) = s.props.iter().find(|(n, _)| n == k) {
                known = true;
                check(*j, e, &p)?;
            }
            for (re, j) in s.pprops {
                if re.test(k) {
                    known = true;
                    check(*j, e, &p)?;
                }
            }
            if s.closed && !known {
                return Err(p);
            }
        }
    }
    for (list, one) in [(s.one_of, true), (s.any_of, false)] {
        if list.is_empty() {
            continue;
        }
        let rs: Vec<Result<(), String>> = list.iter().map(|j| check(*j, v, ptr)).collect();
        let ok = rs.iter().filter(|r| r.is_ok()).count();
        if ok == 0 {
            // Name the failure of the branch whose `type` constant is the
            // value's own (a connection's kind), else the deepest one.
            let own = list
                .iter()
                .position(|j| kind_const(*j) == v.get("type").and_then(Value::as_str));
            let errs: Vec<String> = rs.into_iter().filter_map(Result::err).collect();
            return Err(match own {
                Some(k) if kind_const(list[k]).is_some() => errs[k].clone(),
                _ => errs.into_iter().max_by_key(String::len).unwrap_or_default(),
            });
        }
        if one && ok > 1 {
            return fail();
        }
    }
    if let Some(n) = s.not {
        if check(n, v, ptr).is_ok() {
            return fail();
        }
    }
    if let Some(c) = s.if_ {
        let branch = if check(c, v, ptr).is_ok() {
            s.then
        } else {
            s.else_
        };
        if let Some(b) = branch {
            check(b, v, ptr)?;
        }
    }
    Ok(())
}

/// The table and its root (for the fixture check in tests).
pub fn table() -> (&'static [S], u16) {
    (T, ROOT)
}

/// The whole configuration against the schema: `Err` holds the JSON
/// pointer (`""` for the root) of the first value the schema rejects.
pub fn validate(v: &Value) -> Result<(), String> {
    check(ROOT, v, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_on_edge_characters() {
        for (re, s, want) in [
            (Re::HttpUrl, "https://g.example.test", true),
            (Re::HttpUrl, "http://g", false),
            (Re::HttpUrl, "http://gx", true),
            (Re::HttpUrl, "http://.x", false),
            (Re::HttpUrl, "http:// x", false),
            (Re::HttpUrl, "http://a b", true),
            (Re::HttpUrl, "http://a\nb", false),
            (Re::HttpUrl, "http://a\u{2028}b", false),
            (Re::HttpUrl, "http://ab c", false),
            (Re::HttpUrl, "http://ab\u{a0}", false),
            (Re::HttpUrl, "http://ab\u{feff}", false),
            (Re::HttpUrl, "http://ab\u{3000}", false),
            (Re::HttpUrl, "http://ab\u{200b}", true),
            (Re::HttpUrl, "http://ab\n", false),
            (Re::HttpUrl, "HTTP://ab", false),
            (Re::HttpUrl, "ftp://ab", false),
            (Re::HttpOrFileUrl, "file:///x", true),
            (Re::HttpOrFileUrl, "file:///", false),
            (Re::HttpOrFileUrl, "file://x", false),
            (Re::HttpOrFileUrl, "file:///a b", false),
            (Re::Word, "a.b-c_D9", true),
            (Re::Word, "", false),
            (Re::Word, "é", false),
            (Re::Word, "a b", false),
            (Re::Word, "a\n", false),
            (Re::WordSlashWord, "a/b", true),
            (Re::WordSlashWord, "a/b/c", false),
            (Re::WordSlashWord, "a/", false),
            (Re::WordSlashWord, "a/b c", false),
            (Re::WordSlashWords, "a/b c", true),
            (Re::WordSlashWords, "a b/c", false),
            (Re::WordSlashWords, "a/b\tc", false),
            (Re::WordSlashWords2, "a/b c/d e", true),
            (Re::WordSlashWords2, "a/b", false),
            (Re::WordSlashWords2, "a/b/c/d", false),
            (Re::Uuid, "0123abcd-0123-4567-89ab-0123456789AB", true),
            (Re::Uuid, "0123abcd-0123-4567-89ab-0123456789A", false),
            (Re::Uuid, "0123abcg-0123-4567-89ab-0123456789ab", false),
            (Re::Key, "a-b_C9", true),
            (Re::Key, "a.b", false),
            (Re::Key, "", false),
            (Re::HeaderName, "X-Api-Key", true),
            (Re::HeaderName, "a b", false),
            (Re::HeaderName, "a:b", false),
        ] {
            assert_eq!(re.test(s), want, "{re:?} {s:?}");
        }
    }
}
