//! Query specification (strategy §3, decisions D1 and D3).
//!
//! Matching semantics, shared by every oracle and engine:
//! - content is split into lines on `\n` only (see [`crate::hit::split_lines`]);
//!   the pattern is matched against each line **without** its `\n`
//!   terminator, so a `\r` before the `\n` stays part of the line;
//! - one hit per matching line, however many matches the line holds;
//! - the pattern is a byte regex with Unicode **off**: the effective pattern
//!   is `(?-u)` + body, or `(?i-u)` + body when `case_sensitive` is false
//!   (D3: ASCII-only case folding, so `k` never matches U+212A KELVIN SIGN);
//! - a literal query (`is_regex: false`) is the escaped literal;
//! - patterns must not contain a literal newline, must not match the empty
//!   string, and must not carry their own inline flags.
//!
//! Queries are exchanged as JSON Lines, one [`Query`] per line.

use std::fmt;
use std::str::FromStr;

use regex_syntax::ast::{self, Ast};
use regex_syntax::hir::{Hir, HirKind};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Query class (strategy §3). C11–C14 are reserved for later phases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum QueryClass {
    /// Rare identifier (df 1–10).
    C1,
    /// Medium literal (df 10²–10⁴).
    C2,
    /// Common or short.
    C3,
    /// Punctuation snippet.
    C4,
    /// Case-insensitive literal.
    C5,
    /// Anchored regex.
    C6,
    /// No usable literal.
    C7,
    /// Zero-hit.
    C8,
    /// Identifier alternation.
    C9,
    /// Filtered (repo filter in this phase).
    C10,
    /// Path only (reserved).
    C11,
    /// Exhaustive (reserved).
    C12,
    /// Cross-ref (reserved).
    C13,
    /// ACL-scoped (reserved).
    C14,
}

impl QueryClass {
    /// All classes, in order.
    pub const ALL: [QueryClass; 14] = [
        QueryClass::C1,
        QueryClass::C2,
        QueryClass::C3,
        QueryClass::C4,
        QueryClass::C5,
        QueryClass::C6,
        QueryClass::C7,
        QueryClass::C8,
        QueryClass::C9,
        QueryClass::C10,
        QueryClass::C11,
        QueryClass::C12,
        QueryClass::C13,
        QueryClass::C14,
    ];

    /// Classes in scope for P0-lite / P1.
    pub const ACTIVE: [QueryClass; 10] = [
        QueryClass::C1,
        QueryClass::C2,
        QueryClass::C3,
        QueryClass::C4,
        QueryClass::C5,
        QueryClass::C6,
        QueryClass::C7,
        QueryClass::C8,
        QueryClass::C9,
        QueryClass::C10,
    ];

    /// `"C1"` … `"C14"`.
    pub fn as_str(self) -> &'static str {
        const NAMES: [&str; 14] = [
            "C1", "C2", "C3", "C4", "C5", "C6", "C7", "C8", "C9", "C10", "C11", "C12", "C13", "C14",
        ];
        NAMES[self as usize]
    }
}

impl fmt::Display for QueryClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for QueryClass {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        QueryClass::ALL
            .into_iter()
            .find(|c| c.as_str().eq_ignore_ascii_case(s.trim()))
            .ok_or_else(|| Error::Invalid(format!("unknown query class {s:?}")))
    }
}

/// Occurrence filters. All present filters must hold (AND).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filters {
    /// Restrict to these repos (exact `repo_id` match, any of). `None` means
    /// all repos; `Some(vec![])` matches nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<Vec<String>>,
}

impl Filters {
    /// Whether an occurrence in `repo_id` passes the repo filter.
    pub fn matches_repo(&self, repo_id: &str) -> bool {
        self.repo
            .as_ref()
            .is_none_or(|rs| rs.iter().any(|r| r == repo_id))
    }
}

/// One benchmark query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    /// Stable id, unique within a query set, e.g. `C4-dev-000123`.
    pub id: String,
    /// Query class.
    pub class: QueryClass,
    /// The literal or regex text, without inline flags.
    pub pattern: String,
    /// `true`: `pattern` is a regex (RE2 ∩ Rust dialect); `false`: a literal.
    pub is_regex: bool,
    /// `false`: ASCII-only case-insensitive (`(?i-u)`).
    pub case_sensitive: bool,
    /// Filters.
    #[serde(default)]
    pub filters: Filters,
    /// Top-k in (repo, ref, path) groups; `None` means exhaustive.
    #[serde(default)]
    pub k: Option<usize>,
}

impl Query {
    /// The pattern body as a regex: the pattern itself, or the escaped
    /// literal. A raw NUL byte (which `regex_syntax::escape` leaves as is)
    /// is written as the equivalent escape `\x00`, so the body can always
    /// be passed as a process argument (rg, Zoekt).
    pub fn regex_body(&self) -> String {
        let body = if self.is_regex {
            self.pattern.clone()
        } else {
            regex_syntax::escape(&self.pattern)
        };
        escape_nul(&body)
    }

    /// The effective Rust regex for `regex::bytes::Regex::new`:
    /// `(?-u)<body>` or `(?i-u)<body>`. Every Rust-regex consumer uses this
    /// string verbatim; non-Rust oracles translate it themselves.
    pub fn effective_regex(&self) -> String {
        let flags = if self.case_sensitive { "-u" } else { "i-u" };
        format!("(?{flags}){}", self.regex_body())
    }

    /// Parse the effective regex into HIR exactly as `regex::bytes` would.
    pub fn hir(&self) -> Result<Hir> {
        regex_syntax::ParserBuilder::new()
            .utf8(false)
            .build()
            .parse(&self.effective_regex())
            .map_err(|e| Error::Invalid(format!("query {}: {e}", self.id)))
    }

    /// Check the core semantic contract (see the module docs). The queries
    /// lane's dialect validator (RE2 ∩ Rust) is stricter and runs on top.
    pub fn validate(&self) -> Result<()> {
        let bad = |why: &str| Err(Error::Invalid(format!("query {}: {why}", self.id)));
        if self.id.is_empty() {
            return bad("empty id");
        }
        if self.pattern.is_empty() {
            return bad("empty pattern");
        }
        if self.pattern.contains('\n') {
            return bad("pattern contains a newline");
        }
        if self.is_regex {
            let ast = ast::parse::Parser::new()
                .parse(&self.pattern)
                .map_err(|e| Error::Invalid(format!("query {}: {e}", self.id)))?;
            if ast_has_flags(&ast) {
                return bad("inline flags are not allowed; use case_sensitive");
            }
        }
        let hir = self.hir()?;
        if hir.properties().minimum_len() == Some(0) {
            return bad("pattern can match the empty string");
        }
        if hir_has_newline_literal(&hir) {
            return bad("pattern requires a newline");
        }
        Ok(())
    }
}

/// Replace every raw NUL that is not itself escaped (preceded by an odd run
/// of backslashes, which the regex parser rejects anyway) with `\x00`.
fn escape_nul(body: &str) -> String {
    if !body.contains('\0') {
        return body.to_owned();
    }
    let mut out = String::with_capacity(body.len() + 8);
    let mut backslashes = 0usize;
    for c in body.chars() {
        if c == '\0' && backslashes % 2 == 0 {
            out.push_str("\\x00");
        } else {
            out.push(c);
        }
        backslashes = if c == '\\' { backslashes + 1 } else { 0 };
    }
    out
}

fn ast_has_flags(ast: &Ast) -> bool {
    match ast {
        Ast::Flags(_) => true,
        Ast::Group(g) => {
            let own = matches!(&g.kind, ast::GroupKind::NonCapturing(f) if !f.items.is_empty());
            own || ast_has_flags(&g.ast)
        }
        Ast::Repetition(r) => ast_has_flags(&r.ast),
        Ast::Alternation(a) => a.asts.iter().any(ast_has_flags),
        Ast::Concat(c) => c.asts.iter().any(ast_has_flags),
        _ => false,
    }
}

fn hir_has_newline_literal(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Literal(lit) => lit.0.contains(&b'\n'),
        HirKind::Repetition(r) => hir_has_newline_literal(&r.sub),
        HirKind::Capture(c) => hir_has_newline_literal(&c.sub),
        HirKind::Concat(hs) | HirKind::Alternation(hs) => hs.iter().any(hir_has_newline_literal),
        HirKind::Empty | HirKind::Class(_) | HirKind::Look(_) => false,
    }
}

/// Result grouping (D1). Only [`Collapse::None`] is used in this phase.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Collapse {
    /// One group per (repo, ref, path); the head-to-head mode.
    #[default]
    None,
    /// Collapse duplicates within a repo (reserved).
    Repo,
}

/// Per-call search options.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchOpts {
    /// Overrides [`Query::k`] when set.
    #[serde(default)]
    pub k: Option<usize>,
    /// Forces exhaustive search regardless of any k.
    #[serde(default)]
    pub exhaustive: bool,
    /// Grouping mode.
    #[serde(default)]
    pub collapse: Collapse,
    /// Wall-clock budget. On expiry the engine returns what it has with
    /// `complete: false` and [`crate::engine::TruncationReason::Budget`].
    #[serde(default)]
    pub budget: Option<std::time::Duration>,
    /// Fill [`crate::hit::Hit::line_text`].
    #[serde(default)]
    pub include_line_text: bool,
}

impl SearchOpts {
    /// Exhaustive search with line text: the oracle-comparison mode.
    pub fn exhaustive() -> Self {
        SearchOpts {
            exhaustive: true,
            include_line_text: true,
            ..Default::default()
        }
    }

    /// The k in force for `query`: `None` means exhaustive.
    pub fn effective_k(&self, query: &Query) -> Option<usize> {
        if self.exhaustive {
            None
        } else {
            self.k.or(query.k)
        }
    }
}

/// The key under which two query ids collide: Unicode lowercase. Truth,
/// answers and reports are keyed by id, and on a case-insensitive file
/// system (APFS) ids differing only in case also share files, so such ids
/// count as duplicates. Folding more than ASCII only rejects more.
pub fn id_collision_key(id: &str) -> String {
    id.to_lowercase()
}

/// Reject a query set whose ids repeat, exactly or ignoring case (see
/// [`id_collision_key`]). A duplicate would let one query's truth stand in
/// for another's and mask false negatives. The error names both entries by
/// 0-based index.
pub fn check_unique_ids(queries: &[Query]) -> Result<()> {
    let mut seen: std::collections::HashMap<String, usize> =
        std::collections::HashMap::with_capacity(queries.len());
    for (i, q) in queries.iter().enumerate() {
        let key = id_collision_key(&q.id);
        if let Some(&j) = seen.get(&key) {
            return Err(Error::Invalid(format!(
                "duplicate query id: query #{i} {:?} is the same as query #{j} {:?}, ignoring case",
                q.id, queries[j].id
            )));
        }
        seen.insert(key, i);
    }
    Ok(())
}

/// Read a JSONL query file (blank lines ignored). Each query is validated,
/// and ids must be unique, ignoring case (see [`check_unique_ids`]); the
/// error names both lines.
pub fn read_queries_jsonl(path: impl AsRef<std::path::Path>) -> Result<Vec<Query>> {
    let path = path.as_ref();
    let text = std::fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    let mut out = Vec::new();
    // collision key -> (1-based line, id as written)
    let mut seen: std::collections::HashMap<String, (usize, String)> =
        std::collections::HashMap::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let q: Query = serde_json::from_str(line)
            .map_err(|e| Error::Invalid(format!("{}:{}: {e}", path.display(), i + 1)))?;
        q.validate()?;
        let key = id_collision_key(&q.id);
        if let Some((first, first_id)) = seen.get(&key) {
            return Err(Error::Invalid(format!(
                "{}:{}: duplicate query id {:?}: same as line {first} ({first_id:?}), ignoring case",
                path.display(),
                i + 1,
                q.id
            )));
        }
        seen.insert(key, (i + 1, q.id.clone()));
        out.push(q);
    }
    Ok(out)
}

/// Write queries as JSONL, one per line, in the given order.
pub fn write_queries_jsonl(path: impl AsRef<std::path::Path>, queries: &[Query]) -> Result<()> {
    let path = path.as_ref();
    let mut s = String::new();
    for q in queries {
        s.push_str(&serde_json::to_string(q)?);
        s.push('\n');
    }
    std::fs::write(path, s).map_err(|e| Error::io(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(pattern: &str, is_regex: bool, case_sensitive: bool) -> Query {
        Query {
            id: "t".into(),
            class: QueryClass::C4,
            pattern: pattern.into(),
            is_regex,
            case_sensitive,
            filters: Filters::default(),
            k: None,
        }
    }

    fn rx(query: &Query) -> regex::bytes::Regex {
        regex::bytes::Regex::new(&query.effective_regex()).unwrap()
    }

    #[test]
    fn literal_is_escaped() {
        let query = q("!= nil {", false, true);
        assert_eq!(query.effective_regex(), r"(?-u)!= nil \{");
        assert!(rx(&query).is_match(b"if err != nil {"));
        assert!(rx(&q("::new(", false, true)).is_match(b"Foo::new()"));
    }

    #[test]
    fn nul_is_escaped_for_process_arguments() {
        assert_eq!(q("x\0L", false, true).regex_body(), "x\\x00L");
        assert_eq!(q("a.\0", false, true).regex_body(), "a\\.\\x00");
        // An escaped backslash before the NUL: still a raw NUL to escape.
        assert_eq!(q("\\\0", false, true).regex_body(), "\\\\\\x00");
        assert_eq!(q("[\0-a]", true, true).regex_body(), "[\\x00-a]");
        let lit = q("x\0L", false, true);
        lit.validate().unwrap();
        assert!(!lit.effective_regex().contains('\0'));
        let re = rx(&lit);
        assert!(re.is_match(b"xx\0Lz"));
        assert!(!re.is_match(b"xxLz"));
    }

    #[test]
    fn ascii_only_case_folding() {
        let query = q("kelvin", false, false);
        let re = rx(&query);
        assert!(re.is_match(b"KELVIN"));
        assert!(
            !re.is_match("\u{212A}elvin".as_bytes()),
            "Kelvin sign must not fold"
        );
        let s = rx(&q("s", false, false));
        assert!(!s.is_match("\u{017F}".as_bytes()), "long s must not fold");
        assert!(rx(&q("caf\u{e9}", false, true)).is_match("caf\u{e9}".as_bytes()));
    }

    #[test]
    fn validation() {
        assert!(q("foo", false, true).validate().is_ok());
        assert!(q("[A-Z]{3}[0-9]+", true, true).validate().is_ok());
        assert!(q("", false, true).validate().is_err());
        assert!(q("a*", true, true).validate().is_err());
        assert!(q(r"a\nb", true, true).validate().is_err());
        assert!(q("(?i)foo", true, true).validate().is_err());
        assert!(q("(?u:foo)", true, true).validate().is_err());
        assert!(q("(?:foo|bar)", true, true).validate().is_ok());
        assert!(q(r"\(?x", true, true).validate().is_ok());
        assert!(q("(", true, true).validate().is_err());
    }

    #[test]
    fn filters_and_k() {
        let mut query = q("x", false, true);
        assert!(query.filters.matches_repo("any"));
        query.filters.repo = Some(vec!["a".into()]);
        assert!(query.filters.matches_repo("a") && !query.filters.matches_repo("b"));
        query.k = Some(20);
        assert_eq!(SearchOpts::default().effective_k(&query), Some(20));
        assert_eq!(SearchOpts::exhaustive().effective_k(&query), None);
    }

    #[test]
    fn json_shape() {
        let query = q("x", false, true);
        let j = serde_json::to_string(&query).unwrap();
        assert_eq!(
            j,
            r#"{"id":"t","class":"C4","pattern":"x","is_regex":false,"case_sensitive":true,"filters":{},"k":null}"#
        );
        let min: Query = serde_json::from_str(
            r#"{"id":"a","class":"C10","pattern":"x","is_regex":true,"case_sensitive":false}"#,
        )
        .unwrap();
        assert_eq!(min.k, None);
        assert_eq!("c10".parse::<QueryClass>().unwrap(), QueryClass::C10);
    }

    fn with_id(id: &str) -> Query {
        Query {
            id: id.into(),
            ..q("foo", false, true)
        }
    }

    fn read_ids(ids: &[&str]) -> Result<Vec<Query>> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("q.jsonl");
        let qs: Vec<Query> = ids.iter().map(|id| with_id(id)).collect();
        write_queries_jsonl(&p, &qs).unwrap();
        // A blank line must not shift the reported line numbers.
        let text = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, format!("\n{text}")).unwrap();
        read_queries_jsonl(&p)
    }

    #[test]
    fn distinct_ids_load() {
        let qs = read_ids(&["C1-dev-000001", "C1-dev-000002", "C2-dev-000001"]).unwrap();
        assert_eq!(qs.len(), 3);
        check_unique_ids(&qs).unwrap();
    }

    #[test]
    fn exact_duplicate_id_is_rejected_naming_both_lines() {
        let err = read_ids(&["a", "b", "a"]).unwrap_err().to_string();
        assert!(err.contains(":4: duplicate query id \"a\""), "{err}");
        assert!(err.contains("same as line 2 (\"a\")"), "{err}");
        let qs = vec![with_id("a"), with_id("b"), with_id("a")];
        let err = check_unique_ids(&qs).unwrap_err().to_string();
        assert!(err.contains("#2") && err.contains("#0"), "{err}");
    }

    #[test]
    fn case_insensitive_duplicate_id_is_rejected() {
        let err = read_ids(&["C7-dev-000097", "x", "c7-DEV-000097"])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(":4: duplicate query id \"c7-DEV-000097\""),
            "{err}"
        );
        assert!(err.contains("same as line 2 (\"C7-dev-000097\")"), "{err}");
        // Beyond ASCII too: APFS folds Unicode case.
        assert!(read_ids(&["\u{c9}t\u{e9}", "\u{e9}t\u{c9}"]).is_err());
        assert!(check_unique_ids(&[with_id("Ab"), with_id("aB")]).is_err());
    }
}
