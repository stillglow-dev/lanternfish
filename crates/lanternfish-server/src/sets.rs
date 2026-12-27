//! `search_sets` (design `docs/design/agent-tools.md` §3): set questions
//! over repos in one call ("which repos have A but not B"), with exhaustive
//! three-valued membership, the first evidence line per term, and every
//! row that could not be settled listed, never dropped.
//!
//! **Terms** are named: a content term is `search_code`-shaped (compiled by
//! [`compile`], so the regex limits and D8 rules apply unchanged), a path
//! term is a glob over the tree listing (path-only files count as
//! existing), and a dep term is a `depends_on` claim checked per ref by
//! `verify_claims`' own logic ([`Call::depends_on_ref`]). `expr` combines
//! them with `AND`, `OR`, `NOT` and parentheses (AND binds tighter than OR;
//! juxtaposition is AND, as in D8).
//!
//! **Membership is Kleene logic over {true, false, unknown}** per (repo,
//! ref) of the universe U (the visible refs the scope selects):
//!
//! - a content term is true when a file matches; **false** only when the
//!   exhaustive run verified every candidate of that ref (not in
//!   `inexact`) **and** no file in the term's filters is path-only in a way
//!   that could hide text (too large, LFS, unclassified, or a path that is
//!   not UTF-8); else unknown (`budget` / `path_only_in_scope`). The
//!   path-only check lists the ref's tree only when the row's answer
//!   depends on it: Kleene logic is monotone, so a row whose value is
//!   definite with every unchecked false read as unknown needs no listing;
//! - a path term is true when a listed path matches, false when the
//!   complete listing has none, unknown when the listing budget ran out or a
//!   non-UTF-8 path could match;
//! - a dep term is true on `supported`, false on `contradicted` (a complete
//!   negative), unknown otherwise, with the claim's reason code (under a
//!   `perm_stale` disclosure a graph negative is `perm_stale`, unknown).
//!
//! `within: ref` evaluates per (repo, ref); `within: repo` first lifts each
//! term to the repo (true on some in-scope ref, false on all, else
//! unknown; with `refs` given and a `perm_stale` disclosure, never false:
//! a hidden ref may match) and then evaluates; `within: file` merges every content term
//! into one per-file [`Program`] formula and runs it once. Rows whose
//! value is true are `matched`; unknown rows are `unknown`, each also a
//! `skipped[]` entry. Rows are in canonical `(repo, ref)` order.
//!
//! **Leaks (§3.5).** Everything is read through one [`Ctx`]: the universe
//! from [`Ctx::scope_where`] (a hidden `scope.repos` entry is the same
//! `unknown_ref` skip as an absent one), content from [`Ctx::run`], paths
//! from [`Ctx::tree`], deps through `verify_claims`' post-ACL graph view.
//! Counts, totals and buckets are over visible refs only; nothing is
//! ranked.
//!
//! **Cost (§1.3).** Terms run in name order and share one verification
//! budget with the dep checks (the batch cap, as `verify_claims`): once
//! the summed post-ACL verified bytes reach it, every later content term
//! is unknown (`budget`) on every ref. Tree listings are charged in entries
//! against `listing_entries`, each ref once per call. A cut is never a
//! false: it is an unknown row, `complete: false`, `truncation_reason:
//! budget`. Pages of `limit` rows (and the response caps) continue with a
//! lease-bound `cursor` that re-runs the terms on the pinned snapshot.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::admission::{CancelToken, Class};
use crate::canon::{self, PathGlob};
use crate::claims::{Call, check_dep_coordinate, path_only_counts};
use crate::core::{Core, Ctx, Scope};
use crate::deps::DepsDb;
use crate::error::{ErrorCode, ToolError};
use crate::meta::starts::{AT_UNKNOWN, AT_WITHIN};
use crate::meta::{Envelope, SkipScope, Skipped, Truncation, TruncationReason};
use crate::principal::Principal;
use crate::program::{CNode, Filter, FilterGroup, Program};
use crate::search_code::{
    Format, ScopeArg, SearchCodeArgs, Syntax, check_lists, compile_unscoped as compile, cut_cite,
};
use crate::trees::TreeListing;
use crate::visibility::RefHandle;

/// The tool name.
pub const NAME: &str = "search_sets";
/// Most terms per call [T].
pub const MAX_TERMS: usize = 8;
/// Rows per page when `limit` is absent.
pub const DEFAULT_LIMIT: usize = 100;
/// Largest `limit`.
pub const MAX_LIMIT: usize = 1000;
/// Most bytes of `expr`.
pub const MAX_EXPR_BYTES: usize = 1024;
/// Deepest `expr` nesting.
pub const MAX_EXPR_DEPTH: usize = 32;
/// Most bytes of a `first` evidence line's text.
pub const MAX_FIRST_TEXT: usize = 160;
/// Most ref names a `within: repo` row lists; the rest are counted in
/// `refs_more` (a repo with thousands of in-scope tags would otherwise make
/// one row larger than the response cap).
pub const MAX_ROW_REFS: usize = 16;
/// Most bytes of the concise text body of one page.
pub const MAX_CONCISE_BYTES: usize = 32 << 10;
/// Most bytes of one page's structured results.
pub const MAX_STRUCTURED_BYTES: usize = 96 << 10;

/// The instructions bullet of the deps arms.
pub const INSTRUCTIONS: &str = "\n- search_sets answers set questions over repos in one \
exhaustive call (\"which repos have A but not B\"): name terms (search_code-shaped content, \
path globs, dep coordinates) and combine them in expr with AND, OR, NOT. Rows are matched or \
unknown; an unknown row could not be settled (budget, unsearchable files, no graph) and is \
neither in nor out. Each matched term carries its first evidence line, so you can cite it \
without read_file.";

const RULE_REF: &str = "one row per (repo, ref) in scope; each term is evaluated on that ref";
const RULE_REPO: &str = "a term holds for a repo when it holds on some in-scope ref, fails when \
it fails on every one, else is unknown; expr is evaluated on those repo-level values";
const RULE_FILE: &str = "the terms form one formula evaluated per file; a (repo, ref) matches \
when some file satisfies it";

// ---------------------------------------------------------------------------
// Definition
// ---------------------------------------------------------------------------

/// The `tools/list` entry.
pub fn definition() -> Value {
    let s = |d: &str| json!({"type": "string", "description": d});
    json!({
        "name": NAME,
        "title": "Set queries over repos",
        "description": "Answer a set question over repos in one exhaustive call instead of \
    paging search_code: name up to 8 terms and combine them in expr. Membership per row is \
    true, false or unknown; unknown rows (budget ran out, a file that could hold the text is not \
    content-searchable, no dependency graph for the ref) are listed under unknown and in \
    skipped[], never dropped and never counted as matched. Each matched row gives the first \
    evidence line per term that holds.\n\
    Terms: {\"query\": ..., \"syntax\"?, \"regex\"?, \"case_sensitive\"?, \"scope\"?: {\"path\"}} \
    (content, like search_code); {\"path\": \"<glob>\"} (a path exists); {\"dep\": \
    \"eco:name[@range]\", \"via\"?: \"direct\"|\"any\", \"scope\"?: \"runtime\"|\"all\"} \
    (depends_on; with via any a transitive absence is unknown, never false).\n\
    within: repo (default; a term holds for a repo when it holds on some in-scope ref), ref \
    (per ref), file (one per-file formula; content terms without their own filters).\n\
    Examples:\n\
    {\"terms\": {\"A\": {\"query\": \"RetryPolicy\"}, \"B\": {\"query\": \"CircuitBreaker\"}}, \
    \"expr\": \"A AND NOT B\"}\n\
    {\"terms\": {\"G\": {\"path\": \"**/build.gradle.kts\"}, \"L\": {\"dep\": \
    \"maven:org.slf4j:slf4j-api\", \"via\": \"direct\"}}, \"expr\": \"G AND NOT L\"}\n\
    {\"terms\": {\"A\": {\"query\": \"@Deprecated\"}, \"B\": {\"query\": \"removeAfter\"}}, \
    \"expr\": \"A AND NOT B\", \"within\": \"file\", \"scope\": {\"path\": \"src/**\"}}\n\
    {\"terms\": {\"A\": {\"query\": \"TODO\"}}, \"expr\": \"A\", \"refs\": \
    [\"refs/heads/release/*\"], \"within\": \"ref\", \"output\": \"repos\"}",
        "annotations": {"title": "Set queries over repos", "readOnlyHint": true,
                        "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
        "inputSchema": {
            "type": "object",
            "properties": {
                "terms": {
                    "type": "object",
                    "description": "1..=8 named terms; names [A-Za-z][A-Za-z0-9_]{0,15}, not AND/OR/NOT",
                    "additionalProperties": {"type": "object"},
                },
                "expr": s("terms combined with AND, OR, NOT and parentheses (AND binds tighter)"),
                "within": {"type": "string", "enum": ["repo", "ref", "file"], "default": "repo"},
                "scope": {
                    "type": "object",
                    "properties": {
                        "repos": {"type": "array", "items": {"type": "string"}},
                        "path": s("path glob: narrows every content and path term"),
                    },
                    "additionalProperties": false,
                },
                "refs": {"type": "array", "items": {"type": "string"},
                         "description": "as search_code; default: each repo's default branch"},
                "counts": {"type": "boolean", "default": false,
                           "description": "per-term file and line counts"},
                "output": {"type": "string", "enum": ["rows", "repos"], "default": "rows"},
                "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT},
                "cursor": s("from the previous page"),
                "snapshot": s("snapshot token from an earlier response"),
                "response_format": {"type": "string", "enum": ["concise", "detailed"], "default": "concise"},
            },
            "required": ["terms", "expr"],
            "additionalProperties": false,
        },
    })
}

// ---------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Within {
    #[default]
    Repo,
    Ref,
    File,
}

impl Within {
    fn as_str(self) -> &'static str {
        match self {
            Within::Repo => "repo",
            Within::Ref => "ref",
            Within::File => "file",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OutputKind {
    #[default]
    Rows,
    Repos,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    /// A `BTreeMap`, so terms are in name order whatever the JSON map
    /// keeps.
    terms: BTreeMap<String, Value>,
    expr: String,
    #[serde(default)]
    within: Within,
    #[serde(default)]
    scope: Option<ScopeArg>,
    #[serde(default)]
    refs: Option<Vec<String>>,
    #[serde(default)]
    counts: bool,
    #[serde(default)]
    output: OutputKind,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    snapshot: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    response_format: Option<Format>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TermPath {
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentTerm {
    query: String,
    #[serde(default)]
    syntax: Syntax,
    regex: Option<bool>,
    case_sensitive: Option<bool>,
    scope: Option<TermPath>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PathTerm {
    path: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DepTerm {
    dep: String,
    via: Option<String>,
    scope: Option<String>,
}

fn bad(d: impl Into<String>) -> ToolError {
    ToolError::new(ErrorCode::InvalidArgument).detail(d)
}

/// A compiled term.
enum Kind {
    /// The program (term filters and the call's `scope.path` included) and
    /// whether the term had filters of its own (`within: file` refuses
    /// those).
    Content { prog: Program, own_filters: bool },
    /// The term glob and the call's `scope.path`.
    Path {
        glob: PathGlob,
        scope: Option<PathGlob>,
    },
    /// The `depends_on` subject.
    Dep { subject: Value },
}

struct Term {
    name: String,
    kind: Kind,
    /// An earlier term with the identical definition: its cells are reused.
    same_as: Option<usize>,
}

fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty()
        && b.len() <= 16
        && b[0].is_ascii_alphabetic()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
        && !["and", "or", "not"].contains(&n.to_ascii_lowercase().as_str())
}

fn compile_term(name: &str, raw: &Value, call_path: Option<&str>) -> Result<Kind, ToolError> {
    let Some(obj) = raw.as_object() else {
        return Err(bad(format!("term {name}: not an object")));
    };
    let ctx = |e: ToolError| {
        let mut e = e;
        e.detail = Some(format!(
            "term {name}: {}",
            e.detail
                .clone()
                .unwrap_or_else(|| e.code.as_str().to_string())
        ));
        e
    };
    if obj.contains_key("query") {
        let t: ContentTerm =
            serde_json::from_value(raw.clone()).map_err(|e| bad(format!("term {name}: {e}")))?;
        let a = SearchCodeArgs {
            query: t.query,
            syntax: t.syntax,
            regex: t.regex,
            case_sensitive: t.case_sensitive,
            scope: Some(ScopeArg {
                repos: None,
                path: t.scope.and_then(|s| s.path),
            }),
            k: Some(None),
            ..Default::default()
        };
        let mut prog = compile(&a).map_err(ctx)?.program;
        let own_filters = prog.has_filters();
        if let Some(p) = call_path {
            prog = prog.and_filter(FilterGroup::one(Filter::Path(
                canon::path_glob(p).map_err(|e| ctx(e.into()))?,
            )));
        }
        Ok(Kind::Content { prog, own_filters })
    } else if obj.contains_key("dep") {
        let t: DepTerm =
            serde_json::from_value(raw.clone()).map_err(|e| bad(format!("term {name}: {e}")))?;
        let via = t.via.as_deref().unwrap_or("any");
        let scope = t.scope.as_deref().unwrap_or("runtime");
        if !matches!(via, "direct" | "any") || !matches!(scope, "runtime" | "all") {
            return Err(bad(format!(
                "term {name}: via must be direct or any, scope runtime or all"
            )));
        }
        check_dep_coordinate(&t.dep).map_err(|e| bad(format!("term {name}: {e}")))?;
        Ok(Kind::Dep {
            subject: json!({"coordinate": t.dep, "via": via, "scope": scope}),
        })
    } else if obj.contains_key("path") {
        let t: PathTerm =
            serde_json::from_value(raw.clone()).map_err(|e| bad(format!("term {name}: {e}")))?;
        Ok(Kind::Path {
            glob: canon::path_glob(&t.path).map_err(|e| ctx(e.into()))?,
            scope: call_path
                .map(canon::path_glob)
                .transpose()
                .map_err(|e| ctx(e.into()))?,
        })
    } else {
        Err(bad(format!(
            "term {name}: needs query (content), path (glob) or dep (coordinate)"
        )))
    }
}

// ---------------------------------------------------------------------------
// Expressions
// ---------------------------------------------------------------------------

/// Kleene truth values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum K {
    /// True.
    T,
    /// False.
    F,
    /// Unknown.
    U,
}

/// A parsed `expr` over term indices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    /// Term by index.
    Term(usize),
    /// Not.
    Not(Box<Expr>),
    /// All of.
    And(Vec<Expr>),
    /// Any of.
    Or(Vec<Expr>),
}

impl Expr {
    /// Kleene evaluation given each term's value.
    pub fn eval(&self, v: &dyn Fn(usize) -> K) -> K {
        match self {
            Expr::Term(i) => v(*i),
            Expr::Not(x) => match x.eval(v) {
                K::T => K::F,
                K::F => K::T,
                K::U => K::U,
            },
            Expr::And(xs) => {
                let mut u = false;
                for x in xs {
                    match x.eval(v) {
                        K::F => return K::F,
                        K::U => u = true,
                        K::T => {}
                    }
                }
                if u { K::U } else { K::T }
            }
            Expr::Or(xs) => {
                let mut u = false;
                for x in xs {
                    match x.eval(v) {
                        K::T => return K::T,
                        K::U => u = true,
                        K::F => {}
                    }
                }
                if u { K::U } else { K::F }
            }
        }
    }

    /// The per-file content formula: each term's own formula, atoms
    /// offset by `base[term]`.
    fn cnode(&self, forms: &[CNode], base: &[usize]) -> CNode {
        fn shift(n: &CNode, by: usize) -> CNode {
            match n {
                CNode::Atom(i) => CNode::Atom(i + by),
                CNode::Not(x) => CNode::Not(Box::new(shift(x, by))),
                CNode::And(xs) => CNode::And(xs.iter().map(|x| shift(x, by)).collect()),
                CNode::Or(xs) => CNode::Or(xs.iter().map(|x| shift(x, by)).collect()),
            }
        }
        match self {
            Expr::Term(i) => shift(&forms[*i], base[*i]),
            Expr::Not(x) => CNode::Not(Box::new(x.cnode(forms, base))),
            Expr::And(xs) => CNode::And(xs.iter().map(|x| x.cnode(forms, base)).collect()),
            Expr::Or(xs) => CNode::Or(xs.iter().map(|x| x.cnode(forms, base)).collect()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Name(String),
    And,
    Or,
    Not,
    L,
    R,
}

fn lex(s: &str) -> Result<Vec<Tok>, ToolError> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'(' {
            out.push(Tok::L);
            i += 1;
        } else if c == b')' {
            out.push(Tok::R);
            i += 1;
        } else if c.is_ascii_alphabetic() {
            let st = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let w = &s[st..i];
            out.push(match w.to_ascii_lowercase().as_str() {
                "and" => Tok::And,
                "or" => Tok::Or,
                "not" => Tok::Not,
                _ => Tok::Name(w.to_string()),
            });
        } else {
            return Err(bad(format!(
                "expr: unexpected character at byte {i}; use term names, AND, OR, NOT and \
                 parentheses"
            )));
        }
    }
    Ok(out)
}

struct Parser<'a> {
    toks: &'a [Tok],
    i: usize,
    names: &'a BTreeMap<&'a str, usize>,
    used: Vec<bool>,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.i)
    }

    fn deep(depth: usize) -> Result<(), ToolError> {
        if depth > MAX_EXPR_DEPTH {
            return Err(bad(format!("expr nests deeper than {MAX_EXPR_DEPTH}")));
        }
        Ok(())
    }

    fn or(&mut self, depth: usize) -> Result<Expr, ToolError> {
        Self::deep(depth)?;
        let mut xs = vec![self.and(depth + 1)?];
        while self.peek() == Some(&Tok::Or) {
            self.i += 1;
            xs.push(self.and(depth + 1)?);
        }
        Ok(if xs.len() == 1 {
            xs.remove(0)
        } else {
            Expr::Or(xs)
        })
    }

    fn and(&mut self, depth: usize) -> Result<Expr, ToolError> {
        Self::deep(depth)?;
        let mut xs = vec![self.unary(depth + 1)?];
        loop {
            match self.peek() {
                Some(Tok::And) => {
                    self.i += 1;
                    xs.push(self.unary(depth + 1)?);
                }
                // Juxtaposition is AND (D8).
                Some(Tok::Name(_) | Tok::Not | Tok::L) => xs.push(self.unary(depth + 1)?),
                _ => break,
            }
        }
        Ok(if xs.len() == 1 {
            xs.remove(0)
        } else {
            Expr::And(xs)
        })
    }

    fn unary(&mut self, depth: usize) -> Result<Expr, ToolError> {
        Self::deep(depth)?;
        match self.toks.get(self.i).cloned() {
            Some(Tok::Not) => {
                self.i += 1;
                Ok(Expr::Not(Box::new(self.unary(depth + 1)?)))
            }
            Some(Tok::L) => {
                self.i += 1;
                let e = self.or(depth + 1)?;
                if self.peek() != Some(&Tok::R) {
                    return Err(bad("expr: missing )"));
                }
                self.i += 1;
                Ok(e)
            }
            Some(Tok::Name(n)) => {
                self.i += 1;
                match self.names.get(n.as_str()) {
                    Some(&i) => {
                        self.used[i] = true;
                        Ok(Expr::Term(i))
                    }
                    None => Err(bad(format!("expr names {n:?}, which is not a term"))),
                }
            }
            Some(t) => Err(bad(format!("expr: unexpected {t:?}"))),
            None => Err(bad("expr ends early")),
        }
    }
}

/// Parse `expr` against the term names (index = position in `names`).
pub fn parse_expr(expr: &str, names: &[&str]) -> Result<Expr, ToolError> {
    if expr.len() > MAX_EXPR_BYTES {
        return Err(bad(format!("expr over {MAX_EXPR_BYTES} bytes")));
    }
    let toks = lex(expr)?;
    let map: BTreeMap<&str, usize> = names.iter().enumerate().map(|(i, n)| (*n, i)).collect();
    let mut p = Parser {
        toks: &toks,
        i: 0,
        names: &map,
        used: vec![false; names.len()],
    };
    let e = p.or(0)?;
    if p.i != toks.len() {
        return Err(bad("expr: unexpected trailing input"));
    }
    if let Some(i) = p.used.iter().position(|u| !u) {
        return Err(bad(format!("term {} is not used in expr", names[i])).hint("drop it or use it"));
    }
    Ok(e)
}

// ---------------------------------------------------------------------------
// Cells and rows
// ---------------------------------------------------------------------------

/// Evidence of a true cell.
#[derive(Debug, Clone, Default)]
struct Ev {
    files: u64,
    lines: u64,
    first: Option<String>,
    /// The text in `first` is not the file's own bytes.
    first_lossy: bool,
    /// The run was cut on this ref: `files` and `lines` are lower bounds
    /// (membership is still true).
    inexact: bool,
}

/// One term on one ref.
#[derive(Debug, Clone)]
enum Cell {
    T(Ev),
    /// No match, not yet checked for path-only files that could hold one.
    Fq,
    F,
    U(&'static str),
}

/// The cursor's resume point.
#[derive(Debug, Serialize, Deserialize)]
struct Resume {
    /// 0 = matched, 1 = unknown.
    b: u8,
    repo: String,
    #[serde(rename = "ref")]
    rf: String,
}

#[derive(Debug, Serialize)]
struct TermOut {
    holds: Value,
    /// `false` when `files`/`lines` are lower bounds (a budget cut).
    #[serde(skip_serializing_if = "Option::is_none")]
    exact: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    why: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lines: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first: Option<String>,
    /// The line's text in `first`, as shown, is not the file's own bytes
    /// ([`lanternfish_core::is_lossy`]); absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    text_lossy: bool,
}

#[derive(Debug, Serialize)]
struct RowOut {
    repo: String,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    ref_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refs: Option<Vec<String>>,
    /// In-scope refs of the repo past the first [`MAX_ROW_REFS`].
    #[serde(skip_serializing_if = "Option::is_none")]
    refs_more: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    terms: Option<BTreeMap<String, TermOut>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    holds: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exact: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    why: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lines: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first: Option<String>,
    /// The line's text in `first`, as shown, is not the file's own bytes
    /// ([`lanternfish_core::is_lossy`]); absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    text_lossy: bool,
}

/// A row of the answer: ref indices into U (one for `ref`/`file`, the
/// repo's in-scope refs for `repo`).
struct Row {
    repo: String,
    /// Full ref name (`ref`/`file`), empty for `repo`.
    rf: String,
    refs: Vec<usize>,
    value: K,
}

/// Per-call state.
struct Sets<'a> {
    ctx: &'a Ctx,
    call: Call<'a>,
    cancel: CancelToken,
    scope: Scope,
    /// U in canonical `(repo, ref)` order.
    u: Vec<RefHandle>,
    names: Vec<(String, String)>,
    /// Listings fetched (charged once each).
    trees: HashMap<usize, Option<Arc<TreeListing>>>,
    /// `cells[slot][ref]`.
    cells: Vec<Vec<Cell>>,
    /// The program of each content slot, for the path-only check.
    progs: Vec<Option<Program>>,
    /// `within: repo` over a caller-given `refs` under a `perm_stale`
    /// disclosure: a repo-level false is unknown (`perm_stale`).
    stale_repo: bool,
    /// Index-lag port A5, per ref of U: the served ref trails the store or
    /// its repo has a repo-level lag, so a false over it is unknown
    /// (`index_stale`).
    lag: Vec<bool>,
    /// `within: repo`: repos with a visible in-scope ref not indexed yet
    /// (a `ref_not_indexed` skip of the scope): "false on every in-scope
    /// ref" is then not a false for the repo.
    lag_repos: HashSet<String>,
    /// `within: repo` (R121): repos whose code host advertised refs that
    /// cannot be named and that the ref glob may select (a
    /// `refs_unnameable` skip of the scope, visible repos only): "false
    /// on every named in-scope ref" is then not a false for the repo.
    unnameable_repos: HashSet<String>,
}

impl Sets<'_> {
    /// May a false over these refs (one row) rest on stale content (A5)?
    fn lags(&self, refs: &[usize]) -> bool {
        refs.iter().any(|&i| {
            self.lag.get(i).copied().unwrap_or(false) || self.lag_repos.contains(&self.names[i].0)
        })
    }

    /// Is this `within: repo` row's repo one with unnameable refs in
    /// scope (R121)?
    fn unnameable(&self, refs: &[usize]) -> bool {
        refs.first()
            .is_some_and(|&i| self.unnameable_repos.contains(&self.names[i].0))
    }

    fn over_budget(&self) -> bool {
        self.call.spent >= self.ctx.budgets().verify_bytes(Class::Batch)
    }

    /// Run a content program over U into a new slot.
    fn content(&mut self, prog: &Program) -> Result<Vec<Cell>, ToolError> {
        let n = self.u.len();
        if self.over_budget() {
            return Ok(vec![Cell::U("budget"); n]);
        }
        let o = self
            .ctx
            .tally(prog, &self.scope, Class::Batch, self.cancel.clone())?;
        self.call.spent = self.call.spent.saturating_add(o.stats.verified_bytes);
        let idx: HashMap<RefHandle, usize> =
            self.u.iter().enumerate().map(|(i, h)| (*h, i)).collect();
        let inexact: HashSet<RefHandle> = o.inexact.iter().copied().collect();
        let mut cells: Vec<Cell> = self
            .u
            .iter()
            .map(|h| {
                if inexact.contains(h) {
                    Cell::U("budget")
                } else {
                    Cell::Fq
                }
            })
            .collect();
        for t in &o.tally {
            let Some(&i) = idx.get(&t.rf) else {
                return Err(ToolError::internal());
            };
            let (repo, rf) = &self.names[i];
            let (path, line, raw) = &t.first;
            let text = String::from_utf8_lossy(raw);
            let text = text.trim_end_matches(['\r', '\n']);
            let shown = cut(text, MAX_FIRST_TEXT);
            // Without the mark `cut` ends a shortened text with.
            let kept = match shown.strip_suffix('…') {
                Some(k) if text.len() > MAX_FIRST_TEXT => k,
                _ => &shown,
            };
            cells[i] = Cell::T(Ev {
                files: t.files,
                lines: t.lines,
                first_lossy: lanternfish_core::is_lossy(raw, kept),
                first: Some(format!(
                    "{}: {shown}",
                    cut_cite(cite(repo, rf, path, Some(*line)))
                )),
                inexact: inexact.contains(&t.rf),
            });
        }
        Ok(cells)
    }

    /// The listing of U's `i`-th ref, charged on first use; `None` past the
    /// listing budget, or for a tree too large to list.
    fn listing(&mut self, i: usize) -> Result<Option<Arc<TreeListing>>, ToolError> {
        if let Some(t) = self.trees.get(&i) {
            return Ok(t.clone());
        }
        if self.cancel.check().is_some() {
            return Err(ToolError::new(ErrorCode::Cancelled));
        }
        let Some(tree) = self.ctx.listing(&self.u[i])? else {
            self.trees.insert(i, None);
            return Ok(None);
        };
        self.call.listed = self.call.listed.saturating_add(tree.items.len() as u64);
        if self.call.listed > self.ctx.budgets().listing_entries {
            return Ok(None);
        }
        self.trees.insert(i, Some(tree.clone()));
        Ok(Some(tree))
    }

    fn path(&mut self, glob: &PathGlob, scope: Option<&PathGlob>) -> Result<Vec<Cell>, ToolError> {
        let mut cells = Vec::with_capacity(self.u.len());
        let ok = |p: &str| glob.matches(p) && scope.is_none_or(|s| s.matches(p));
        for i in 0..self.u.len() {
            let Some(tree) = self.listing(i)? else {
                cells.push(Cell::U("budget"));
                continue;
            };
            let mut ev = Ev::default();
            for it in &tree.items {
                if it.kind != crate::trees::ItemKind::Dir && ok(&it.path) {
                    if ev.first.is_none() {
                        let (repo, rf) = &self.names[i];
                        ev.first = Some(cut_cite(cite(repo, rf, &it.path, None)));
                    }
                    ev.files += 1;
                }
            }
            cells.push(if ev.files > 0 {
                Cell::T(ev)
            } else if tree
                .non_utf8
                .iter()
                .any(|raw| glob.may_match_raw(raw) && scope.is_none_or(|s| s.may_match_raw(raw)))
            {
                Cell::U("path_only_in_scope")
            } else {
                Cell::F
            });
        }
        Ok(cells)
    }

    fn dep(&mut self, subject: &Value) -> Result<Vec<Cell>, ToolError> {
        let mut cells = Vec::with_capacity(self.u.len());
        for i in 0..self.u.len() {
            if self.cancel.check().is_some() {
                return Err(ToolError::new(ErrorCode::Cancelled));
            }
            // Graph reads are charged to the call ([`Call::graph`]): once
            // spent, every later ref is unknown without reading anything.
            if self.call.graph_over_budget() {
                cells.push(Cell::U("budget"));
                continue;
            }
            let c = self.call.depends_on_ref(self.u[i], subject)?;
            cells.push(match c.verdict {
                "supported" => Cell::T(Ev {
                    first: c.evidence.first().cloned().map(cut_cite),
                    ..Ev::default()
                }),
                "contradicted" => Cell::F,
                _ => Cell::U(c.code),
            });
        }
        Ok(cells)
    }

    /// Settle a `Fq` cell: false, or unknown when a path-only file in the
    /// slot's filters could hold a match (or the listing budget is spent).
    fn resolve(&mut self, slot: usize, i: usize) -> Result<(), ToolError> {
        if !matches!(self.cells[slot][i], Cell::Fq) {
            return Ok(());
        }
        let cell = match self.listing(i)? {
            None => Cell::U("budget"),
            Some(tree) => {
                let Some(prog) = &self.progs[slot] else {
                    return Err(ToolError::internal());
                };
                let repo = self.names[i].0.as_str();
                let (block, _) = path_only_counts(&tree, &|p| prog.occ_passes(repo, p));
                if block > 0 {
                    Cell::U("path_only_in_scope")
                } else {
                    Cell::F
                }
            }
        };
        self.cells[slot][i] = cell;
        Ok(())
    }

    /// A slot's value over a row's refs; an unsettled `Fq` reads as `fq`.
    /// Three-valued (review item 5): a cell over a lagging ref is unknown
    /// whatever it read, true or false (the host may have added or removed
    /// the match since the served commit), so the unknown reaches every
    /// operator through Kleene evaluation, `not` included. A row of
    /// `within: repo` with an in-scope ref not indexed yet cannot be false
    /// (that ref's value is unknown), only true from a ref that is served
    /// and current. Nor can one of a repo with unnameable refs the glob
    /// may select (R121, `why: refs_unnameable`): they were never searched.
    fn lift(&self, slot: usize, refs: &[usize], fq: K) -> K {
        let mut u = false;
        for &i in refs {
            if self.lag.get(i).copied().unwrap_or(false) {
                u = true;
                continue;
            }
            match &self.cells[slot][i] {
                Cell::T(_) => return K::T,
                Cell::F => {}
                Cell::Fq => u |= fq == K::U,
                Cell::U(_) => u = true,
            }
        }
        let pending = refs.first().is_some_and(|&i| {
            self.lag_repos.contains(&self.names[i].0)
                || self.unnameable_repos.contains(&self.names[i].0)
        });
        if u || self.stale_repo || pending {
            K::U
        } else {
            K::F
        }
    }

    /// Settle every `Fq` of the row in the given slots.
    fn resolve_row(&mut self, slots: &[usize], refs: &[usize]) -> Result<(), ToolError> {
        for &s in slots {
            for &i in refs {
                self.resolve(s, i)?;
            }
        }
        Ok(())
    }

    /// The row's term output for `slot`.
    fn term_out(&self, slot: usize, refs: &[usize], counts: bool) -> TermOut {
        let v = self.lift(slot, refs, K::U);
        match v {
            K::T => {
                let mut files = 0;
                let mut lines = 0;
                let mut first = None;
                let mut text_lossy = false;
                let mut inexact = false;
                for &i in refs {
                    match &self.cells[slot][i] {
                        Cell::T(ev) => {
                            files += ev.files;
                            lines += ev.lines;
                            inexact |= ev.inexact;
                            if first.is_none() {
                                first.clone_from(&ev.first);
                                text_lossy = ev.first_lossy;
                            }
                        }
                        Cell::U("budget") => inexact = true,
                        _ => {}
                    }
                }
                let content = self.progs[slot].is_some();
                TermOut {
                    holds: json!(true),
                    exact: (counts && inexact).then_some(false),
                    why: None,
                    files: (counts && files > 0).then_some(files),
                    lines: (counts && content).then_some(lines),
                    first,
                    text_lossy,
                }
            }
            K::F => TermOut {
                holds: json!(false),
                exact: None,
                why: None,
                files: None,
                lines: None,
                first: None,
                text_lossy: false,
            },
            K::U => TermOut {
                holds: json!("unknown"),
                exact: None,
                why: Some(self.why(slot, refs)),
                files: None,
                lines: None,
                first: None,
                text_lossy: false,
            },
        }
    }

    fn why(&self, slot: usize, refs: &[usize]) -> &'static str {
        refs.iter()
            .find_map(|&i| match &self.cells[slot][i] {
                Cell::U(w) => Some(*w),
                _ => None,
            })
            .unwrap_or(if self.stale_repo {
                "perm_stale"
            } else if self.lags(refs) {
                "index_stale"
            } else if self.unnameable(refs) {
                "refs_unnameable"
            } else {
                "budget"
            })
    }
}

/// `repo@shortref:path[#Lline]`.
fn cite(repo: &str, rf: &str, path: &str, line: Option<u64>) -> String {
    let r = rf.strip_prefix("refs/heads/").unwrap_or(rf);
    match line {
        Some(l) => format!("{repo}@{r}:{path}#L{l}"),
        None => format!("{repo}@{r}:{path}"),
    }
}

/// `repo@shortref`.
fn short(repo: &str, rf: &str) -> String {
    format!("{repo}@{}", rf.strip_prefix("refs/heads/").unwrap_or(rf))
}

/// Cut `s` to `max` bytes on a char boundary (with `…`).
fn cut(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max.saturating_sub(3);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// The cursor's argument digest: everything that changes the row list or
/// a row. `limit`, `cursor`, `snapshot` and `response_format` may change
/// between pages.
fn args_digest(a: &Args) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish-search-sets-cursor-v1");
    let mut field = |b: &[u8]| {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    };
    for (n, t) in &a.terms {
        field(n.as_bytes());
        field(canonical_json(t).as_bytes());
    }
    field(b"|");
    field(a.expr.as_bytes());
    field(a.within.as_str().as_bytes());
    match &a.scope {
        None => field(b"-"),
        Some(s) => {
            match &s.repos {
                None => field(b"-"),
                Some(r) => {
                    field(&(r.len() as u64).to_le_bytes());
                    r.iter().for_each(|x| field(x.as_bytes()));
                }
            }
            field(s.path.as_deref().unwrap_or("\0-").as_bytes());
        }
    }
    match &a.refs {
        None => field(b"-"),
        Some(r) => {
            field(&(r.len() as u64).to_le_bytes());
            r.iter().for_each(|x| field(x.as_bytes()));
        }
    }
    field(&[u8::from(a.counts), u8::from(a.output == OutputKind::Repos)]);
    *h.finalize().as_bytes()
}

/// JSON with object keys sorted (whatever the map type keeps).
fn canonical_json(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let sorted: BTreeMap<&String, String> =
                m.iter().map(|(k, v)| (k, canonical_json(v))).collect();
            let parts: Vec<String> = sorted
                .iter()
                .map(|(k, v)| format!("{}:{v}", Value::String((*k).clone())))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical_json).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// The call
// ---------------------------------------------------------------------------

/// Run `search_sets` for `p`. `db` is the deps arm's graph (dep terms).
pub fn call(
    core: &Core,
    db: Option<&DepsDb>,
    p: &Principal,
    args: &Value,
    cancel: CancelToken,
) -> Result<Value, ToolError> {
    let a: Args = serde_json::from_value(match args {
        Value::Null => json!({}),
        v => v.clone(),
    })
    .map_err(|e| bad(e.to_string()).hint("see the tool's input schema"))?;
    // Everything that depends on the request alone is checked before any
    // snapshot or view is read.
    if a.terms.is_empty() || a.terms.len() > MAX_TERMS {
        return Err(bad(format!("terms must hold 1..={MAX_TERMS} terms"))
            .hint("split the question over several calls"));
    }
    if let Some(n) = a.terms.keys().find(|n| !valid_name(n)) {
        return Err(bad(format!(
            "term name {n:?}: use [A-Za-z][A-Za-z0-9_]{{0,15}}, not AND/OR/NOT"
        )));
    }
    let limit = a.limit.unwrap_or(DEFAULT_LIMIT);
    if limit == 0 || limit > MAX_LIMIT {
        return Err(bad(format!("limit must be 1..={MAX_LIMIT}")));
    }
    let repos = a.scope.as_ref().and_then(|s| s.repos.as_deref());
    check_lists(repos, a.refs.as_deref())?;
    let call_path = a.scope.as_ref().and_then(|s| s.path.as_deref());
    let mut terms: Vec<Term> = Vec::with_capacity(a.terms.len());
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (name, raw) in &a.terms {
        let kind = compile_term(name, raw, call_path)?;
        let key = canonical_json(raw);
        let same_as = seen.get(&key).copied();
        seen.entry(key).or_insert(terms.len());
        terms.push(Term {
            name: name.clone(),
            kind,
            same_as,
        });
    }
    let names: Vec<&str> = terms.iter().map(|t| t.name.as_str()).collect();
    let expr = parse_expr(&a.expr, &names)?;
    let file_prog = if a.within == Within::File {
        Some(file_program(&terms, &expr, call_path)?)
    } else {
        None
    };
    let digest = args_digest(&a);
    let (ctx, resume) = match &a.cursor {
        Some(c) => {
            let (ctx, r) = core.begin_cursor(p, c, NAME, &digest, a.snapshot.as_deref())?;
            let r: Resume = serde_json::from_str(&r).map_err(|_| ToolError::internal())?;
            (ctx, Some(r))
        }
        None => (core.begin(p, a.snapshot.as_deref())?, None),
    };
    let scope = ctx.scope_where(repos, a.refs.as_deref(), &|_| true)?;
    let mut u: Vec<RefHandle> = scope.refs().to_vec();
    u.sort_by(|x, y| {
        let (a1, b1) = ctx.ref_name(x);
        let (a2, b2) = ctx.ref_name(y);
        (a1.as_bytes(), b1.as_bytes()).cmp(&(a2.as_bytes(), b2.as_bytes()))
    });
    let names_u: Vec<(String, String)> = u
        .iter()
        .map(|h| {
            let (r, f) = ctx.ref_name(h);
            (r.to_string(), f.to_string())
        })
        .collect();
    let scope_skips = scope.skipped.clone();
    let lag: Vec<bool> = names_u
        .iter()
        .map(|(r, f)| ctx.view().ref_may_lag(r, f))
        .collect();
    let lag_repos: HashSet<String> = if a.within == Within::Repo {
        scope_skips
            .iter()
            .filter(|k| k.reason == "ref_not_indexed")
            .filter_map(|k| k.scope.repo.clone())
            .collect()
    } else {
        HashSet::new()
    };
    let unnameable_repos: HashSet<String> = if a.within == Within::Repo {
        scope_skips
            .iter()
            .filter(|k| k.reason == "refs_unnameable")
            .filter_map(|k| k.scope.repo.clone())
            .collect()
    } else {
        HashSet::new()
    };
    let mut s = Sets {
        ctx: &ctx,
        call: Call::new(core, db, p, &ctx, cancel.clone()),
        cancel,
        scope,
        u,
        names: names_u,
        trees: HashMap::new(),
        cells: Vec::new(),
        progs: Vec::new(),
        // Under a `perm_stale` disclosure a hidden ref of the repo that the
        // caller is entitled to may match the `refs` patterns: "false on
        // every in-scope ref" is then not a false for the repo. Without
        // `refs`, the one in-scope ref is the default branch, resolved as
        // visible, and its false stands.
        stale_repo: ctx.view().perm_stale().is_some()
            && a.within == Within::Repo
            && a.refs.is_some(),
        lag,
        lag_repos,
        unnameable_repos,
    };

    // Evaluate the slots: one per term, or the one merged program.
    let slots: Vec<usize> = match &file_prog {
        Some(prog) => {
            let cells = s.content(prog)?;
            s.cells.push(cells);
            s.progs.push(Some(prog.clone()));
            vec![0]
        }
        None => {
            for t in &terms {
                let (cells, prog) = match (&t.kind, t.same_as) {
                    (_, Some(j)) => (s.cells[j].clone(), s.progs[j].clone()),
                    (Kind::Content { prog, .. }, None) => (s.content(prog)?, Some(prog.clone())),
                    (Kind::Path { glob, scope }, None) => (s.path(glob, scope.as_ref())?, None),
                    (Kind::Dep { subject }, None) => (s.dep(subject)?, None),
                };
                s.cells.push(cells);
                s.progs.push(prog);
            }
            (0..terms.len()).collect()
        }
    };
    let value_of = |s: &Sets<'_>, refs: &[usize], fq: K| -> K {
        if file_prog.is_some() {
            s.lift(0, refs, fq)
        } else {
            expr.eval(&|t| s.lift(t, refs, fq))
        }
    };

    // Rows, in canonical order, with membership settled.
    let mut rows: Vec<Row> = Vec::new();
    for (i, (repo, rf)) in s.names.iter().enumerate() {
        match (a.within, rows.last_mut()) {
            (Within::Repo, Some(last)) if last.repo == *repo => last.refs.push(i),
            (Within::Repo, _) => rows.push(Row {
                repo: repo.clone(),
                rf: String::new(),
                refs: vec![i],
                value: K::U,
            }),
            _ => rows.push(Row {
                repo: repo.clone(),
                rf: rf.clone(),
                refs: vec![i],
                value: K::U,
            }),
        }
    }
    for r in &mut rows {
        let pess = value_of(&s, &r.refs, K::U);
        r.value = if pess != K::U {
            pess
        } else if value_of(&s, &r.refs, K::F) == K::U {
            // Unknown whatever the unchecked cells turn out to be.
            K::U
        } else {
            s.resolve_row(&slots, &r.refs)?;
            value_of(&s, &r.refs, K::U)
        };
    }

    // Buckets, skips and totals over every row (not just this page).
    let matched: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].value == K::T).collect();
    let unknown: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].value == K::U).collect();
    let mut skipped = scope_skips;
    let mut budget = false;
    for &i in &unknown {
        let r = &rows[i];
        let at = SkipScope {
            repo: Some(r.repo.clone()),
            ref_name: (!r.rf.is_empty()).then(|| r.rf.clone()),
        };
        // The terms that are unknown on their own (an unchecked `Fq` is not
        // what made the row unknown: reading it as false leaves it unknown).
        let unk: Vec<&'static str> = slots
            .iter()
            .filter(|&&sl| s.lift(sl, &r.refs, K::F) == K::U)
            .map(|&sl| s.why(sl, &r.refs))
            .collect();
        if unk.contains(&"budget") {
            budget = true;
            skipped.push(Skipped::new(
                "budget",
                at,
                "scope",
                "this row's membership was not settled within the call's budget: narrow \
                 scope.path or the terms, or query this repo alone"
                    .into(),
            ));
        } else {
            skipped.push(Skipped {
                count: Some(unk.len() as u64),
                ..Skipped::new(
                    "unknown_membership",
                    at,
                    "terms",
                    "a term could not be settled here (see the row's why); check it with \
                     verify_claims or read the files"
                        .into(),
                )
            });
        }
    }

    // With counts, a matched or unknown row whose shown counts are lower
    // bounds (a run cut on one of its refs) is a budget shortfall too.
    if a.counts {
        for r in rows.iter().filter(|r| r.value != K::F) {
            for &i in &r.refs {
                let cut = slots
                    .iter()
                    .any(|&sl| matches!(&s.cells[sl][i], Cell::T(ev) if ev.inexact));
                if cut {
                    budget = true;
                    let (repo, rf) = &s.names[i];
                    skipped.push(Skipped::new(
                        "budget",
                        SkipScope {
                            repo: Some(repo.clone()),
                            ref_name: Some(rf.clone()),
                        },
                        "scope",
                        "counts here are lower bounds (the call's budget ran out); membership \
                         is settled"
                            .into(),
                    ));
                }
            }
        }
    }

    // The page.
    let order: Vec<(u8, usize)> = matched
        .iter()
        .map(|&i| (0u8, i))
        .chain(unknown.iter().map(|&i| (1u8, i)))
        .collect();
    let start = match &resume {
        None => 0,
        Some(r) => order
            .iter()
            .position(|&(b, i)| {
                (b, rows[i].repo.as_bytes(), rows[i].rf.as_bytes())
                    > (r.b, r.repo.as_bytes(), r.rf.as_bytes())
            })
            .unwrap_or(order.len()),
    };
    let mut end = (start + limit).min(order.len());
    // Settle the unchecked cells of the page's rows for display (their
    // membership is already definite either way).
    for &(_, i) in &order[start..end] {
        let refs = rows[i].refs.clone();
        s.resolve_row(&slots, &refs)?;
    }
    let render = |s: &Sets<'_>, i: usize| -> Value {
        let r = &rows[i];
        let id = if a.within == Within::Repo {
            json!(r.repo)
        } else {
            json!(short(&r.repo, &r.rf))
        };
        if a.output == OutputKind::Repos && r.value == K::T {
            return id;
        }
        let mut row = RowOut {
            repo: r.repo.clone(),
            ref_name: (a.within != Within::Repo).then(|| r.rf.clone()),
            refs: (a.within == Within::Repo).then(|| {
                r.refs
                    .iter()
                    .take(MAX_ROW_REFS)
                    .map(|&j| s.names[j].1.clone())
                    .collect()
            }),
            refs_more: (a.within == Within::Repo && r.refs.len() > MAX_ROW_REFS)
                .then(|| r.refs.len() - MAX_ROW_REFS),
            terms: None,
            holds: None,
            exact: None,
            why: None,
            files: None,
            lines: None,
            first: None,
            text_lossy: false,
        };
        if file_prog.is_some() {
            let t = s.term_out(0, &r.refs, a.counts);
            if r.value == K::U {
                row.holds = Some(json!("unknown"));
                row.why = t.why;
            }
            row.exact = t.exact;
            row.files = t.files;
            row.lines = t.lines;
            row.first = t.first;
            row.text_lossy = t.text_lossy;
        } else {
            let mut m = BTreeMap::new();
            for (k, t) in terms.iter().enumerate() {
                let o = s.term_out(k, &r.refs, a.counts);
                if a.output == OutputKind::Repos && o.why.is_none() {
                    continue;
                }
                m.insert(t.name.clone(), o);
            }
            row.terms = Some(m);
        }
        serde_json::to_value(&row).unwrap_or(Value::Null)
    };
    let mut page: Vec<(u8, Value)> = order[start..end]
        .iter()
        .map(|&(b, i)| (b, render(&s, i)))
        .collect();
    let concise_text = a.response_format != Some(Format::Detailed);
    let head = Head {
        within: a.within,
        universe: rows.len(),
        matched_total: matched.len(),
        unknown_total: unknown.len(),
        query_note: args.get("terms").and_then(crate::meta::query_note_in),
    };
    while page.len() > 1 && over_cap(&head, &page, concise_text) {
        page.pop();
        end -= 1;
    }
    let cursor = if end < order.len() {
        let (b, i) = order[end - 1];
        let r = Resume {
            b,
            repo: rows[i].repo.clone(),
            rf: rows[i].rf.clone(),
        };
        let st = serde_json::to_string(&r).map_err(|_| ToolError::internal())?;
        Some(core.put_cursor(p, &ctx, NAME, digest, st)?)
    } else {
        None
    };
    let results = results_value(&head, &page, cursor.as_deref());
    let reason = if budget {
        Some(
            TruncationReason::new(
                Truncation::Budget,
                "the call's verification or listing budget ran out: the budget rows are \
                 under unknown; narrow scope.path or the terms, or split scope.repos",
            )
            .and(Truncation::Cap, cursor.is_some()),
        )
    } else if cursor.is_some() {
        Some(TruncationReason {
            also: Vec::new(),
            kind: Truncation::Cap,
            hint: Some("more rows: pass cursor for the next page".into()),
        })
    } else {
        None
    };
    // A dep cell reads the graph through routes over other refs, so the
    // answer rests on every visible ref the graph covers: one that it does
    // not cover is disclosed, as by `verify_claims` and the deps tools.
    // Dep terms are evaluated per call, so every page carries it.
    let short = s.call.graph_shortfall()?;
    let whole = short.is_empty();
    skipped.extend(short);
    let mut env = Envelope::of(&ctx, reason.is_none() && whole, reason, skipped, results);
    // R121: no matched row in the whole answer is an absence answer.
    env.absence(head.matched_total == 0);
    env.query_note = head.query_note;
    serde_json::to_value(env).map_err(|_| ToolError::internal())
}

/// `within: file`: every term is content without its own filters; the
/// expression becomes one per-file formula.
fn file_program(
    terms: &[Term],
    expr: &Expr,
    call_path: Option<&str>,
) -> Result<Program, ToolError> {
    let mut atoms = Vec::new();
    let mut forms = Vec::new();
    let mut base = Vec::new();
    for t in terms {
        match &t.kind {
            Kind::Content { prog, own_filters } if !own_filters => {
                base.push(atoms.len());
                atoms.extend(prog.atoms().iter().cloned());
                forms.push(prog.content().clone());
            }
            Kind::Content { .. } => {
                return Err(bad(format!(
                    "within: file: term {} has its own scope.path, file:, lang: or repo: \
                     filter, which cannot be merged into one per-file formula",
                    t.name
                ))
                .hint("put the path in the call's scope.path, or use within: ref"));
            }
            _ => {
                return Err(bad(format!(
                    "within: file: term {} is not a content term",
                    t.name
                ))
                .hint("use within: ref or within: repo for path and dep terms"));
            }
        }
    }
    let node = expr.cnode(&forms, &base);
    let mut prog = Program::new(atoms, node, Vec::new()).map_err(|e| {
        if e.code == ErrorCode::InvalidQuery {
            bad("within: file: every alternative of expr needs a term that is not negated")
                .hint("use within: ref to ask about refs without a term")
        } else {
            e
        }
    })?;
    if let Some(p) = call_path {
        prog = prog.and_filter(FilterGroup::one(Filter::Path(canon::path_glob(p)?)));
    }
    Ok(prog)
}

struct Head {
    within: Within,
    universe: usize,
    matched_total: usize,
    unknown_total: usize,
    query_note: Option<&'static str>,
}

fn results_value(h: &Head, page: &[(u8, Value)], cursor: Option<&str>) -> Value {
    let pick = |want: u8| -> Vec<Value> {
        page.iter()
            .filter(|(b, _)| *b == want)
            .map(|(_, v)| v.clone())
            .collect()
    };
    let mut v = json!({
        "within": h.within.as_str(),
        "within_rule": match h.within {
            Within::Repo => RULE_REPO,
            Within::Ref => RULE_REF,
            Within::File => RULE_FILE,
        },
        "universe": h.universe,
        "matched_total": h.matched_total,
        "unknown_total": h.unknown_total,
        "matched": pick(0),
        "unknown": pick(1),
    });
    if let Some(c) = cursor {
        v["cursor"] = json!(c);
    }
    v
}

/// Would the page overflow a response cap (with room for a cursor)?
fn over_cap(h: &Head, page: &[(u8, Value)], concise_text: bool) -> bool {
    let v = results_value(h, page, Some(CURSOR_ROOM));
    let note = crate::meta::note_bytes(h.query_note);
    serde_json::to_vec(&v).map_or(usize::MAX, |b| b.len().saturating_add(note))
        > MAX_STRUCTURED_BYTES
        || (concise_text && concise(&v).len() + note > MAX_CONCISE_BYTES)
}

/// A stand-in as long as a real cursor token, for the cap check.
const CURSOR_ROOM: &str = "lfc1.________________________________________________________________";

// ---------------------------------------------------------------------------
// Concise text
// ---------------------------------------------------------------------------

fn st<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn row_id(r: &Value) -> String {
    if let Some(s) = r.as_str() {
        return s.to_string();
    }
    match r.get("ref").and_then(Value::as_str) {
        Some(f) => short(st(r, "repo"), f),
        None => {
            let refs: Vec<&str> = r
                .get("refs")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if refs.len() == 1 {
                short(st(r, "repo"), refs[0])
            } else {
                let mut short_refs: Vec<String> = refs
                    .iter()
                    .map(|f| f.strip_prefix("refs/heads/").unwrap_or(f).to_string())
                    .collect();
                if let Some(n) = r.get("refs_more").and_then(Value::as_u64) {
                    short_refs.push(format!("+{n} more"));
                }
                format!("{} [{}]", st(r, "repo"), short_refs.join(", "))
            }
        }
    }
}

fn row_line(r: &Value) -> String {
    let id = row_id(r);
    if r.is_string() {
        return id;
    }
    let strip = |f: &str| -> String {
        match f.strip_prefix(&format!("{id}:")) {
            Some(rest) => rest.to_string(),
            None => f.to_string(),
        }
    };
    let mut line = id.clone();
    let mut ev = Vec::new();
    if let Some(m) = r.get("terms").and_then(Value::as_object) {
        for (name, t) in m {
            let mark = match &t["holds"] {
                Value::Bool(true) => "✓",
                Value::Bool(false) => "✗",
                _ => "?",
            };
            line.push_str(&format!("  {name}{mark}"));
            if let Some(f) = t.get("files").and_then(Value::as_u64) {
                line.push_str(&format!(" {f}f"));
            }
            if let Some(l) = t.get("lines").and_then(Value::as_u64) {
                line.push_str(&format!(" {l}l"));
            }
            if t["exact"] == json!(false) {
                line.push_str(" (at least)");
            }
            if let Some(w) = t.get("why").and_then(Value::as_str) {
                line.push_str(&format!(" ({w})"));
            }
            if let Some(f) = t.get("first").and_then(Value::as_str) {
                ev.push(format!("{name}: {}{}", strip(f), lossy_mark(t)));
            }
        }
    } else {
        if let Some(f) = r.get("files").and_then(Value::as_u64) {
            line.push_str(&format!("  {f}f"));
        }
        if let Some(l) = r.get("lines").and_then(Value::as_u64) {
            line.push_str(&format!(" {l}l"));
        }
        if r["exact"] == json!(false) {
            line.push_str(" (at least)");
        }
        if let Some(w) = r.get("why").and_then(Value::as_str) {
            line.push_str(&format!("  ? ({w})"));
        }
        if let Some(f) = r.get("first").and_then(Value::as_str) {
            ev.push(format!("{}{}", strip(f), lossy_mark(r)));
        }
    }
    if !ev.is_empty() {
        line.push_str(&format!("  — {}", ev.join(" | ")));
    }
    line
}

/// What follows an evidence line whose text is not the file's own bytes.
fn lossy_mark(v: &Value) -> &'static str {
    if v["text_lossy"] == json!(true) {
        crate::meta::LOSSY_MARK
    } else {
        ""
    }
}

/// The concise text of `results`.
pub fn concise(results: &Value) -> String {
    let rows = |k: &str| {
        results
            .get(k)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let n = |k: &str| results.get(k).and_then(Value::as_u64).unwrap_or(0);
    let mut out = vec![format!(
        "{AT_WITHIN}{}: {} matched, {} unknown, of {} ({})",
        st(results, "within"),
        n("matched_total"),
        n("unknown_total"),
        n("universe"),
        st(results, "within_rule")
    )];
    for r in rows("matched") {
        out.push(row_line(&r));
    }
    let unknown = rows("unknown");
    if !unknown.is_empty() {
        out.push(format!("{AT_UNKNOWN}(neither in nor out):"));
        for r in unknown {
            out.push(row_line(&r));
        }
    }
    crate::meta::join_lines(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<&'static str> {
        vec!["A", "B", "C"]
    }

    /// A page that is exactly full without a note is over with one.
    #[test]
    fn a_page_leaves_room_for_the_query_note() {
        let mut h = Head {
            within: Within::Ref,
            universe: 1,
            matched_total: 1,
            unknown_total: 0,
            query_note: None,
        };
        let page = |n: usize| vec![(0, json!("x".repeat(n)))];
        let size = |n: usize| {
            results_value(&h, &page(n), Some(CURSOR_ROOM))
                .to_string()
                .len()
        };
        let full = page(MAX_STRUCTURED_BYTES - size(0));
        assert!(!over_cap(&h, &full, false));
        h.query_note = crate::meta::query_note("\u{FFFD}");
        assert!(over_cap(&h, &full, false));

        // The text has a limit of its own.
        h.query_note = None;
        let fits = |n: &usize| !over_cap(&h, &page(*n), true);
        let most = (0..=MAX_CONCISE_BYTES).rev().find(fits).unwrap();
        h.query_note = crate::meta::query_note("\u{FFFD}");
        assert!(!over_cap(&h, &page(most), false));
        assert!(over_cap(&h, &page(most), true));
    }

    #[test]
    fn precedence_and_juxtaposition() {
        use Expr::*;
        let p = |s: &str| parse_expr(s, &names()).unwrap();
        assert_eq!(
            p("A AND NOT (B OR C)"),
            And(vec![Term(0), Not(Box::new(Or(vec![Term(1), Term(2)])))])
        );
        assert_eq!(
            p("A OR B AND C"),
            Or(vec![Term(0), And(vec![Term(1), Term(2)])])
        );
        assert_eq!(p("A B or C"), p("(A AND B) OR C"));
        assert_eq!(
            p("not not A and B or C"),
            Or(vec![
                And(vec![Not(Box::new(Not(Box::new(Term(0))))), Term(1)]),
                Term(2)
            ])
        );
    }

    #[test]
    fn expr_errors() {
        let e = |s: &str| parse_expr(s, &names()).unwrap_err().detail.unwrap();
        assert!(e("A AND D").contains("not a term"));
        assert!(e("A AND (B OR C").contains("missing )"));
        assert!(e("A AND").contains("ends early"));
        assert!(e("A & B").contains("unexpected character"));
        assert!(e("A AND B").contains("C is not used"));
        let deep = format!("{}A{} OR B OR C", "(".repeat(40), ")".repeat(40));
        assert!(e(&deep).contains("deeper"));
        assert!(e(&"A OR ".repeat(300)).contains("bytes"));
    }

    #[test]
    fn kleene() {
        use K::*;
        let e = parse_expr("A AND NOT B", &["A", "B"]).unwrap();
        let ev = |a: K, b: K| e.eval(&|i| if i == 0 { a } else { b });
        assert_eq!(ev(T, F), T);
        assert_eq!(ev(T, T), F);
        assert_eq!(ev(T, U), U);
        assert_eq!(ev(F, U), F);
        assert_eq!(ev(U, T), F);
        assert_eq!(ev(U, F), U);
        let o = parse_expr("A OR B", &["A", "B"]).unwrap();
        let ov = |a: K, b: K| o.eval(&|i| if i == 0 { a } else { b });
        assert_eq!(ov(U, T), T);
        assert_eq!(ov(U, F), U);
        assert_eq!(ov(F, F), F);
    }

    #[test]
    fn names_are_checked() {
        assert!(valid_name("A") && valid_name("lib_2") && valid_name("abcdefghijklmnop"));
        assert!(!valid_name("abcdefghijklmnopq"));
        assert!(!valid_name("1a") && !valid_name("_a") && !valid_name(""));
        assert!(!valid_name("AND") && !valid_name("not") && !valid_name("Or"));
    }

    #[test]
    fn canonical_json_sorts_keys() {
        let a: Value =
            serde_json::from_str(r#"{"b":1,"a":{"d":[1,{"z":2,"y":3}],"c":"x"}}"#).unwrap();
        assert_eq!(
            canonical_json(&a),
            r#"{"a":{"c":"x","d":[1,{"y":3,"z":2}]},"b":1}"#
        );
    }

    #[test]
    fn every_value_stays_on_its_line() {
        let r = json!({"within": "repos", "within_rule": "default branches", "matched_total": 2,
            "matched": [
                {"repo": "h/a", "ref": "refs/heads/main",
                 "terms": {"A": {"holds": true, "files": 1, "why": "w",
                                 "first": "h/b@main:p#L1: x", "text_lossy": true}}},
                {"repo": "h/c", "refs": ["refs/heads/x", "refs/heads/y"], "refs_more": 2,
                 "files": 1, "why": "w", "first": "h/b@x:q#L1: y"}],
            "unknown": ["h/d"]});
        crate::meta::line_tests::assert_one_line_each("sets", &r, &[], concise);
    }

    /// The concise cap holds for the text as shown, where a control
    /// character takes six bytes.
    #[test]
    fn the_cap_measures_the_text_as_shown() {
        let h = Head {
            within: Within::Repo,
            universe: 1,
            matched_total: 1,
            unknown_total: 0,
            query_note: None,
        };
        let row = (
            0u8,
            json!({"repo": "h/a", "ref": "main", "first": "\u{7f}".repeat(100)}),
        );
        let page = vec![row; 100];
        let shown = concise(&results_value(&h, &page, None));
        assert!(shown.len() > MAX_CONCISE_BYTES);
        assert!(shown.replace("U+007F", "x").len() < MAX_CONCISE_BYTES);
        assert!(over_cap(&h, &page, true));
        assert!(!over_cap(&h, &page, false) && !over_cap(&h, &page[..10], true));
    }

    #[test]
    fn cut_keeps_char_boundaries() {
        let s = "é".repeat(200);
        let c = cut(&s, MAX_FIRST_TEXT);
        assert!(c.len() <= MAX_FIRST_TEXT);
        assert!(c.ends_with('…'));
    }

    #[test]
    fn the_definition_is_closed() {
        let d = definition();
        assert_eq!(d["name"], NAME);
        assert_eq!(d["inputSchema"]["additionalProperties"], json!(false));
    }
}
