//! The D8 query-string subset (strategy §2 P5, decisions D8): a
//! Zoekt-compatible subset compiled to a [`Program`].
//!
//! It is opt-in (`search_code` with `syntax: "zoekt"`); the default
//! `search_code` query is one pattern, so `foo or bar` or `-x` is never
//! silently reinterpreted.
//!
//! # Grammar
//!
//! ```text
//! query  := or
//! or     := and { "or" and }          AND binds tighter than OR
//! and    := unary { unary }           juxtaposition is AND
//! unary  := "-" primary | primary     NOT applies to one term or group
//! primary:= "(" or ")" | term
//! term   := [field ":"] value         value: unquoted, or "…" with \-escapes
//! ```
//!
//! Fields: `content:`/`c:`, `regex:`, `repo:`/`r:`, `file:`/`f:`,
//! `lang:`/`l:`, `case:yes|no|auto`, `select:repo|file`,
//! `rev:`/`revision:` (D63, below). Any other `word:` is part of a content
//! term (`std::vec` searches for `std::vec`), with the exceptions below,
//! all errors with a suggested rewrite, so that a query written for another
//! product is never answered as a text search for its own filter:
//!
//! - the reserved names ([`RESERVED`], the one list): `branch:`, `type:`,
//!   `sym:`, the repo metadata filters and the request settings, refused
//!   whatever follows the colon; and the search-context and commit-search
//!   terms (`context:`, `author:`, `committer:`, `before:`/`until:`,
//!   `after:`/`since:`, `message:`/`msg:`/`m:`; D69), refused when a value
//!   follows one colon directly;
//! - a field name in another case, with a value directly after one colon
//!   (`Rev:main`, `REPO:x`, and the one-letter aliases: `R:x`, `L:go`):
//!   field names are lower-case;
//! - a reserved name in another case, with a value directly after one
//!   colon (`Author:alice`, `Type:diff`, `Branch:main`, `M:fix`,
//!   `Meta.team:x`; backlog R40, decision D74), whatever its kind.
//!
//! Content terms, as `std::vec` is: a second colon (`message::Kind`,
//! `File::open`, `Author::new`), a bare name (`message:` in
//! `message: String`, `File:`, `Type: Foo`), and an upper-case one-letter
//! name whose value starts with `/`, or with `\` not followed by regex
//! punctuation (`C:/Windows`, `D:\data`: a Windows drive path; a
//! narrowing of D74 made during R40; `F:\.go$` is refused). In
//! quotes all of these are text (`"author:x"`, `"Rev:main"`). The hint of a
//! refused search-context or commit term, or of a name in another case,
//! leads with a rewrite that searches for
//! exactly the term's text in the request's mode: the term quoted, with
//! every regex metacharacter escaped first when quoted terms are regexes,
//! and with the caller's `-` kept (backlog R60). Where quoted terms are
//! regexes and the term has a `\`, the hint gives a second reading too:
//! the term quoted as it is, for a `\` that was a regex escape.
//!
//! # Semantics, and where they differ from Zoekt
//!
//! - Terms, `content:`, `repo:` and `file:` values are **regexes** (RE2 ∩
//!   Rust), as in Zoekt; `regex:false` on the request makes bare and
//!   `content:` terms literal (`regex:` terms stay regexes).
//! - Case: `case:` applies to the whole query. Without it, the request's
//!   `case_sensitive`, else `case:auto` (Zoekt's default): a term is
//!   case-sensitive iff it has an uppercase character outside a regex escape.
//!   Insensitive is ASCII-only (D3), where Zoekt folds Unicode.
//! - **Bare terms match content only.** Zoekt also matches them against
//!   file names; here file names are `file:` (or `glob`), so a content
//!   search never reports a file for its name alone.
//! - `repo:`, `file:` and `lang:` must be top-level AND terms (alone or as an
//!   OR of one kind, optionally negated: `-(file:a or file:b)`). Inside an
//!   OR with content they are refused with a rewrite: one blob sits at many
//!   paths, so mixing would make the answer depend on which copy is shown.
//! - `case:` and `select:` must be top-level and not negated.
//! - Unquoted `OR`, `AND`, `NOT` and `and` are refused (Zoekt would search
//!   for the word, which is rarely what an agent meant); quote to search.
//! - `lang:` uses [`crate::lang`] (path-based).
//!
//! # `rev:` (D63)
//!
//! `rev:` is sugar for the `refs` parameter, not a filter: its values come
//! back in [`Parsed::rev`] and are resolved exactly as a `refs` list is.
//!
//! - A value is one `refs` entry, checked by the parameter's own code
//!   ([`crate::canon::ref_arg`], or [`crate::canon::ref_glob`] for a value
//!   with `*` or a leading `!`): `rev:main`, `rev:refs/tags/v1`, `rev:HEAD`,
//!   `rev:heads/release/*`, `rev:!heads/wip/**`. It is not a regex, and
//!   `case:` does not apply to it.
//! - `rev:` terms are top-level AND terms. Several refs are one OR group of
//!   `rev:` terms and nothing else: `(rev:main or rev:heads/release/*) foo`.
//!   Negated globs (`rev:!glob`) stand beside it as separate top-level
//!   terms and go after the positive entries, in the order written.
//! - Refused with a rewrite: two positive `rev:` terms or groups side by
//!   side, `rev:` in an OR with any other term (it is never lifted out of a
//!   branch as `case:` is), `rev:` under a negation (`-rev:x` is spelled
//!   `rev:!x`), an empty value, revision predicates (`rev:at.time(...)`,
//!   any value with a `(`),
//!   Sourcegraph's `*`-prefixed, `*!` and `a:b` forms, and `repo:name@rev`
//!   (a `repo:` value with text on both sides of an `@` that is outside a
//!   character class, as the regex parser reads classes; a repo id that
//!   contains `@` is matched as `[@]`).
//! - `b:` and `branch:` stay refused: Zoekt's `branch:` is a substring
//!   match, so an alias would select different refs for a migrated query.
//!
//! Every error echoes only the caller's text and static lists.

use lanternfish_core::{Query, QueryClass};
use regex::bytes::RegexBuilder;

use crate::canon;
use crate::error::{ErrorCode, ToolError};
use crate::lang;
use crate::program::{CNode, Filter, FilterGroup, Program};

/// Longest query string accepted.
pub const MAX_QUERY_BYTES: usize = 16 << 10;
/// Most terms in one query string.
pub const MAX_TERMS: usize = 64;
/// Deepest parenthesis nesting.
pub const MAX_DEPTH: usize = 16;

/// `select:`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Select {
    /// `select:repo`: per-(repo, ref) counts (`mode: repo_counts`).
    Repo,
    /// `select:file`: one row per file (`mode: files`).
    File,
}

/// A compiled query string.
#[derive(Debug, Clone)]
pub struct Parsed {
    /// The program.
    pub program: Program,
    /// `select:`, if given.
    pub select: Option<Select>,
    /// The `rev:` values as a `refs` list (D63): the positive entries in
    /// the order written, then the negated globs. `None` without a `rev:`
    /// term. Each is the caller's string, already checked by
    /// [`canon::ref_arg`] or [`canon::ref_glob`].
    pub rev: Option<Vec<String>>,
}

/// Request-level defaults for terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Defaults {
    /// Bare and `content:` terms are regexes (Zoekt: yes).
    pub regex: bool,
    /// The request's `case_sensitive`; `None` = `case:auto`.
    pub case_sensitive: Option<bool>,
}

impl Default for Defaults {
    fn default() -> Self {
        Defaults {
            regex: true,
            case_sensitive: None,
        }
    }
}

fn invalid(detail: impl Into<String>) -> ToolError {
    ToolError::new(ErrorCode::InvalidQuery).detail(detail)
}

fn unsupported(detail: impl Into<String>, hint: impl Into<String>) -> ToolError {
    ToolError::new(ErrorCode::UnsupportedQuery)
        .detail(detail)
        .hint(hint)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Content,
    Regex,
    Repo,
    File,
    Lang,
    Case,
    Select,
    Rev,
    HistoryType,
    Author,
    Message,
    Before,
    After,
}

impl Field {
    fn is_filter(self) -> bool {
        matches!(self, Field::Repo | Field::File | Field::Lang)
    }
    fn is_setting(self) -> bool {
        matches!(self, Field::Case | Field::Select)
    }
}

/// Every field name with its field: the one table `field_of`, the miscased
/// rule and [`field_names`] read.
const FIELDS: &[(&str, Field)] = &[
    ("content", Field::Content),
    ("c", Field::Content),
    ("regex", Field::Regex),
    ("repo", Field::Repo),
    ("r", Field::Repo),
    ("file", Field::File),
    ("f", Field::File),
    ("lang", Field::Lang),
    ("l", Field::Lang),
    ("case", Field::Case),
    ("select", Field::Select),
    ("rev", Field::Rev),
    ("revision", Field::Rev),
];

fn field_of(name: &str) -> Option<Field> {
    FIELDS.iter().find(|(n, _)| *n == name).map(|(_, f)| *f)
}

/// The field names of the subset, long and one-letter (for tests and
/// documents: there is no second list).
pub fn field_names() -> impl Iterator<Item = &'static str> {
    FIELDS.iter().map(|(n, _)| *n)
}

/// Why a reserved name is refused: which hint it gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reserved {
    /// `b:`, `branch:`: not aliases of `rev:` (D63 item 7), because
    /// Zoekt's `branch:` is a substring match on the branch name.
    Branch,
    /// `t:`, `type:`. With the value `diff` or `commit` it is refused as
    /// [`Reserved::Commit`] is; with any other value, with the mode hint.
    Type,
    /// `sym:`.
    Symbol,
    /// The repo metadata filters (and any `meta.*:`, which is not in the
    /// table: it is a prefix).
    RepoMeta,
    /// What the request parameters do (`count:`, `patterntype:`).
    Setting,
    /// `context:`, a search context (D69 item 1: on the roadmap).
    Context,
    /// The commit and diff search terms (D69 item 2: on the roadmap).
    /// `until`, `since`, `msg` and `m` are Sourcegraph's aliases of
    /// `before`, `after` and `message`
    /// (sourcegraph.com/docs/code-search/queries).
    Commit,
}

impl Reserved {
    /// Refused only with a value directly after one colon: `message::Kind`
    /// and a bare `message:` are content terms, as `std::vec` is. The
    /// older names are refused whatever follows the colon, as they
    /// always were.
    pub fn needs_value(self) -> bool {
        matches!(self, Reserved::Context | Reserved::Commit)
    }
}

/// Every reserved name (written without its colon) with its kind. The one
/// list: the parser, its unit tests and the fuzz tests read it, and the
/// operator guide's table is checked against it by hand.
pub const RESERVED: &[(&str, Reserved)] = &[
    ("b", Reserved::Branch),
    ("branch", Reserved::Branch),
    ("t", Reserved::Type),
    ("type", Reserved::Type),
    ("sym", Reserved::Symbol),
    ("archived", Reserved::RepoMeta),
    ("fork", Reserved::RepoMeta),
    ("public", Reserved::RepoMeta),
    ("visibility", Reserved::RepoMeta),
    ("count", Reserved::Setting),
    ("timeout", Reserved::Setting),
    ("patterntype", Reserved::Setting),
    ("patternType", Reserved::Setting),
    ("context", Reserved::Context),
    ("author", Reserved::Commit),
    ("committer", Reserved::Commit),
    ("before", Reserved::Commit),
    ("until", Reserved::Commit),
    ("after", Reserved::Commit),
    ("since", Reserved::Commit),
    ("message", Reserved::Commit),
    ("msg", Reserved::Commit),
    ("m", Reserved::Commit),
];

fn reserved_of(name: &str) -> Option<Reserved> {
    if name.starts_with("meta.") {
        return Some(Reserved::RepoMeta);
    }
    RESERVED.iter().find(|(n, _)| *n == name).map(|(_, k)| *k)
}

/// The fixed hint of the names that were reserved before R31. `None` for
/// the kinds whose hint starts with the caller's own term ([`Refusal`]).
fn fixed_hint(kind: Reserved) -> Option<&'static str> {
    Some(match kind {
        Reserved::Branch => {
            "use rev: with a ref name or glob, e.g. rev:main or rev:heads/release/*, or the refs \
             parameter, e.g. refs: [\"refs/heads/main\"] or [\"refs/heads/release/*\"]"
        }
        Reserved::Type => "use mode: \"files\" (type:file) or mode: \"repo_counts\" (type:repo)",
        Reserved::Symbol => {
            "symbol search is not available; search the definition text, e.g. `func Name\\(`"
        }
        Reserved::RepoMeta => "repo metadata filters are not available yet; drop the term",
        Reserved::Setting => "use the request parameters (k, mode, regex) instead",
        Reserved::Context | Reserved::Commit => return None,
    })
}

/// A refusal whose hint leads with a rewrite of the caller's own term, so
/// the text search can be retried as it is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    Context,
    Commit,
    /// A field name in another case (`Rev:`, `R:`); the field in lower
    /// case.
    Miscased(&'static str),
    /// A reserved name in another case (backlog R40, D74); the name in
    /// lower case, as the table has it (`meta.*` for the prefix).
    Capitalised(&'static str),
}

/// What the hint of a [`Refusal::Capitalised`] says after its lead and the
/// lower-case name: the lower-case name is refused too, whatever its kind.
/// Short, so that a `verify_claims` reason has room for it.
const CAPITALISED_TAIL: &str = "is not in the query subset either";

/// Longest term echoed back by a hint; a longer one gets the general
/// sentence. The limit is on the term: escaped, its rewrite can be at
/// most twice as long, plus the quotes and a `-`.
const MAX_REWRITE_BYTES: usize = 256;

/// How the hint of a [`Refusal`] starts when it gives the term back: the
/// rewrite ([`rewrite`]) follows, then a backtick (the term has none, and
/// escaping adds none), then `"; "`.
const REWRITE_LEAD: &str = "to search for this text, write `";

/// In regex mode, for a term with a `\` in it, what follows the first
/// rewrite's closing backtick: the second reading, the term as a regex
/// (the backslash taken as a regex escape, the rewrite before R60), then a
/// backtick (it holds none either), then `"; "`.
const ESCAPE_LEAD: &str = "; if a backslash in it was a regex escape, write `";

/// How the hint of a [`Refusal`] starts when the term is not given back
/// (too long, or with a backtick or a line break in it) and quoted terms
/// are literal (`regex: false`), then `"; "`.
const GENERAL_LEAD: &str = "to search for this text, put the term in double quotes, with a \
                            backslash before each `\"` and `\\` in it";

/// [`GENERAL_LEAD`] where quoted terms are regexes (the default, and
/// always on `/api/search`): the metacharacters are escaped first, as
/// `regex::escape` does, then the quoting is applied on top (backlog R60).
const GENERAL_LEAD_REGEX: &str = "to search for this text, put a backslash before each regex \
                                  metacharacter in the term (`\\.+*?()|[]{}^$#&-~`), then put \
                                  it in double quotes, with a backslash before each `\"` and \
                                  `\\` in it";

/// The rest of a hint of a [`Refusal`] after its lead (the quoted rewrite
/// or the general sentence): a complete hint on its own, for a caller
/// that has no room for the lead (`verify_claims`' reason). `None` for any
/// other hint, which has no lead to drop.
pub fn hint_without_rewrite(hint: &str) -> Option<&str> {
    let rest = match hint.strip_prefix(REWRITE_LEAD) {
        // A rewrite holds no backtick, so the first one closes it, and
        // the second reading, if there is one, closes at the next.
        Some(r) => {
            let r = &r[r.find('`')? + 1..];
            match r.strip_prefix(ESCAPE_LEAD) {
                Some(r2) => &r2[r2.find('`')? + 1..],
                None => r,
            }
        }
        None => hint
            .strip_prefix(GENERAL_LEAD)
            .or_else(|| hint.strip_prefix(GENERAL_LEAD_REGEX))?,
    };
    rest.strip_prefix("; ")
}

/// `text` as one quoted term: what the lexer reads back as exactly `text`.
fn quoted(text: &str) -> String {
    let mut s = String::with_capacity(text.len() + 2);
    s.push('"');
    for c in text.chars() {
        if c == '"' || c == '\\' {
            s.push('\\');
        }
        s.push(c);
    }
    s.push('"');
    s
}

/// What a quoted term means in the request a refusal is for, and whether
/// the refused term was negated: how its rewrite is written (backlog R60).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rewrite {
    /// The request's [`Defaults::regex`]: a quoted bare term is a regex.
    regex: bool,
    /// The term had a `-` before it, which the rewrite keeps.
    negated: bool,
}

/// The query text that searches for exactly `text` in the request's mode:
/// in regex mode the term with every regex metacharacter escaped
/// (`regex::escape`), then quoted, so the lexer reads back exactly the
/// escaped pattern (it drops one backslash before each character inside
/// quotes); in literal mode the term quoted. A negated term keeps its
/// `-`. Quoting itself is unchanged: this only chooses what is suggested.
fn rewrite(text: &str, how: Rewrite) -> String {
    let body = if how.regex {
        quoted(&regex::escape(text))
    } else {
        quoted(text)
    };
    if how.negated {
        format!("-{body}")
    } else {
        body
    }
}

/// The error of a [`Refusal`]. `name` is the name as written and `text`
/// the whole term as the lexer read it, which is the text that was
/// searched for before the name was refused; `how` says how the rewrite of
/// it is written for this request.
fn refuse(r: Refusal, name: &str, text: &str, how: Rewrite) -> ToolError {
    // The way out comes first: a person searching code for `m:oMath` must
    // not be told first to drop the term.
    let lead = if text.len() <= MAX_REWRITE_BYTES && !text.contains(['\n', '\r', '`']) {
        let exact = format!("{REWRITE_LEAD}{}`", rewrite(text, how));
        if how.regex && text.contains('\\') {
            // A `\` may have been a regex escape (the web UI's help says
            // to write them so): the term as a regex is the second
            // reading, so that neither is lost (R60, M1).
            let as_regex = rewrite(
                text,
                Rewrite {
                    regex: false,
                    ..how
                },
            );
            format!("{exact}{ESCAPE_LEAD}{as_regex}`")
        } else {
            exact
        }
    } else if how.regex {
        GENERAL_LEAD_REGEX.to_string()
    } else {
        GENERAL_LEAD.to_string()
    };
    match r {
        Refusal::Context => unsupported(
            format!("`{name}:` is not in the query subset"),
            format!(
                "{lead}; search contexts are not available, so otherwise drop the term and name \
                 the repos with repo: terms, or with scope.repos and refs where the call has them"
            ),
        ),
        Refusal::Commit => unsupported(
            format!("`{name}:` is not in the query subset"),
            format!(
                "{lead}; commit and diff search is not available on this server's tool set; \
                 otherwise drop the term{}",
                crate::toolset::HINT_COMPARE.with
            ),
        ),
        // `rev:` is refused by `/api/search`, a `search_sets` term and a
        // `verify_claims` subject, and the parser does not know its
        // caller, so the hint is one text that is true on every path.
        Refusal::Miscased(lower @ ("rev" | "revision")) => unsupported(
            format!("`{name}:` is not a field"),
            format!(
                "{lead}; field names are lower-case, and the field is `{lower}:` where the call \
                 takes it ({}; elsewhere the refs are the call's own)",
                crate::toolset::HINT_REV_TOOLS.with
            ),
        ),
        // `/api/search` refuses `select:` (it has no mode), and the parser
        // does not know its caller (backlog R60, L1).
        Refusal::Miscased(lower @ "select") => unsupported(
            format!("`{name}:` is not a field"),
            format!(
                "{lead}; field names are lower-case, and the field is `{lower}:` where the call \
                 takes it (search_code and explain_query; /api/search has no select:, so drop \
                 the term there and use search_code's mode)"
            ),
        ),
        Refusal::Miscased(lower) => unsupported(
            format!("`{name}:` is not a field"),
            format!("{lead}; field names are lower-case, so for the field write `{lower}:`"),
        ),
        Refusal::Capitalised(lower) => unsupported(
            format!("`{name}:` is not in the query subset"),
            format!("{lead}; field names are lower-case, and `{lower}:` {CAPITALISED_TAIL}"),
        ),
    }
}

/// The reserved name that `name` is in another case (`Author`, `TYPE`,
/// `PatternType`, `M`; backlog R40, D74), as the table has it in lower
/// case, or `meta.*` for the prefix (`Meta.team`). A name that is itself
/// in the table (`patternType`) is not one.
fn capitalised_reserved(name: &str) -> Option<&'static str> {
    if !name.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    if RESERVED.iter().any(|(n, _)| *n == name) {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("meta.") {
        return Some("meta.*");
    }
    RESERVED.iter().map(|(n, _)| *n).find(|n| *n == lower)
}

/// After a `\`, the regex punctuation that marks a value as a regex, not a
/// path (`F:\.go$`, `R:\(x\)`). `$` is left out: `C:\$Recycle.Bin` is a
/// path. `\d`, `\w`, `\s`, `\b` cannot be told from `\data`, `\work`,
/// `\src`, `\bin`, so they read as a path.
const ESCAPED_PUNCT: &[char] = &['.', '(', ')', '[', ']', '{', '}', '*', '+', '?', '|', '^'];

/// An upper-case one-letter name whose value starts with `/`, or with `\`
/// not followed by regex punctuation ([`ESCAPED_PUNCT`]), is a Windows
/// drive path (`C:/Windows`, `D:\data`, `C:\`), not a field: text. A
/// narrowing of D74 made during R40.
fn drive_path(name: &str, value: &str) -> bool {
    name.len() == 1
        && value
            .strip_prefix(name)
            .and_then(|v| v.strip_prefix(':'))
            .is_some_and(|v| {
                v.starts_with('/')
                    || v.strip_prefix('\\')
                        .is_some_and(|r| !r.starts_with(ESCAPED_PUNCT))
            })
}

/// The field whose name `name` is in another case (`Rev`, `REPO`, `R`).
/// A one-letter name before a drive path is text ([`drive_path`]).
fn miscased_field(name: &str) -> Option<&'static str> {
    if !name.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    field_names().find(|f| *f == lower)
}

/// The byte span of the first `@` of a `repo:` regex that is outside a
/// character class, as the regex parser itself reads the value: a class
/// is what it takes as one, also in verbose mode (`(?x)`), where a `#`
/// starts a comment. `\@` counts as an `@` (it always was refused; `[@]`
/// is the one spelling).
///
/// A value the regex parser refuses is read by [`at_by_hand`], so that a
/// `name@rev` that is not a regex still gets the `repo:name@rev` refusal
/// and not "invalid regex".
fn at_outside_class(v: &str) -> Option<(usize, usize)> {
    use regex_syntax::ast::{self, Ast};
    struct FirstAt(Option<(usize, usize)>);
    impl ast::Visitor for FirstAt {
        type Output = Option<(usize, usize)>;
        type Err = ();
        fn finish(self) -> Result<Self::Output, ()> {
            Ok(self.0)
        }
        fn visit_pre(&mut self, a: &Ast) -> Result<(), ()> {
            // A class's members are `ClassSetItem`s, never `Ast::Literal`.
            if let Ast::Literal(l) = a
                && l.c == '@'
                && self.0.is_none_or(|(s, _)| l.span.start.offset < s)
            {
                self.0 = Some((l.span.start.offset, l.span.end.offset));
            }
            Ok(())
        }
    }
    match ast::parse::Parser::new().parse(v) {
        Ok(a) => ast::visit(&a, FirstAt(None)).unwrap_or(None),
        Err(_) => at_by_hand(v),
    }
}

/// [`at_outside_class`] for a value that is not a regex. A backslash keeps
/// the next character from opening or closing a class; in a class a
/// leading `]` (after an optional `^`) is literal, and classes nest.
fn at_by_hand(v: &str) -> Option<(usize, usize)> {
    let cs: Vec<(usize, char)> = v.char_indices().collect();
    let mut depth = 0usize;
    let mut i = 0;
    while i < cs.len() {
        match cs[i].1 {
            '\\' if depth == 0 && cs.get(i + 1).is_some_and(|c| c.1 == '@') => {
                return Some((cs[i].0, cs[i + 1].0 + 1));
            }
            '\\' => i += 1,
            '[' => {
                depth += 1;
                if cs.get(i + 1).is_some_and(|c| c.1 == '^') {
                    i += 1;
                }
                if cs.get(i + 1).is_some_and(|c| c.1 == ']') {
                    i += 1;
                }
            }
            ']' if depth > 0 => depth -= 1,
            '@' if depth == 0 => return Some((cs[i].0, cs[i].0 + 1)),
            _ => {}
        }
        i += 1;
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    LParen,
    RParen,
    Or,
    Neg,
    Term { field: Option<Field>, value: String },
}

/// `regex` is the request's [`Defaults::regex`], which only the hint of a
/// refusal reads: it never changes how a term is read.
fn lex(s: &str, regex: bool, history: bool) -> Result<Vec<Tok>, ToolError> {
    let cs: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut depth = 0usize;
    let mut out = Vec::new();
    while i < cs.len() {
        let c = cs[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '(' {
            depth += 1;
            if depth > MAX_DEPTH {
                return Err(invalid(format!(
                    "parentheses nested deeper than {MAX_DEPTH}"
                )));
            }
            out.push(Tok::LParen);
            i += 1;
            continue;
        }
        if c == ')' {
            if depth == 0 {
                return Err(invalid("unbalanced `)`").hint("quote a term that contains `)`"));
            }
            depth -= 1;
            // `(get|set)Value` would lex as a group then a separate term,
            // a document-level AND the caller never wrote. A group's `)`
            // must be followed by a space, another `)` or the end.
            if cs
                .get(i + 1)
                .is_some_and(|n| !n.is_whitespace() && *n != ')')
            {
                return Err(invalid("a group's `)` is followed directly by more text")
                    .hint("a leading `(` opens a group; to search a regex that starts with `(`, quote it, e.g. \"(get|set)Value\"; otherwise put a space after `)`"));
            }
            out.push(Tok::RParen);
            i += 1;
            continue;
        }
        if c == '-' && cs.get(i + 1).is_some_and(|n| !n.is_whitespace()) {
            if matches!(out.last(), Some(Tok::Neg)) {
                return Err(invalid("double negation").hint("drop both `-`"));
            }
            out.push(Tok::Neg);
            i += 1;
            continue;
        }
        // A term: optional field prefix, then the value.
        let start = i;
        let mut field = None;
        // A refusal that quotes the whole term back: raised once the term
        // is read, below.
        let mut refusal: Option<(Refusal, String)> = None;
        // A `-` just before the term: its rewrite keeps it.
        let negated = matches!(out.last(), Some(Tok::Neg));
        let mut j = i;
        while j < cs.len() && (cs[j].is_ascii_alphanumeric() || cs[j] == '.' || cs[j] == '_') {
            j += 1;
        }
        if j > i && j < cs.len() && cs[j] == ':' {
            let name: String = cs[i..j].iter().collect();
            let peek: String = cs[j + 1..]
                .iter()
                .take_while(|c| !c.is_whitespace())
                .collect();
            // No value directly after one colon: a second colon
            // (`message::Kind`, `File::open`), or nothing before the next
            // space or the group's `)` (`message: String`, `(x or File:)`).
            let bare = peek.starts_with(':') || peek.trim_end_matches(')').is_empty();
            let history_field = if history && !bare {
                match name.as_str() {
                    "type" if matches!(peek.trim_matches(['"', ')']), "commit" | "diff") => {
                        Some(Field::HistoryType)
                    }
                    "author" => Some(Field::Author),
                    "message" => Some(Field::Message),
                    "before" => Some(Field::Before),
                    "after" => Some(Field::After),
                    "until" | "since" | "msg" | "m" | "committer" => {
                        let hint = match name.as_str() {
                            "until" => "use before: with an absolute date",
                            "since" => "use after: with an absolute date",
                            "committer" => {
                                "committer matching is unavailable; use author: to match the author"
                            }
                            _ => "use message: to search commit messages",
                        };
                        return Err(unsupported(format!("`{name}:` is unavailable"), hint));
                    }
                    _ => None,
                }
            } else {
                None
            };
            if history_field.is_none() {
                match reserved_of(&name) {
                    Some(Reserved::Type)
                        if matches!(peek.trim_matches(['"', ')']), "diff" | "commit") =>
                    {
                        refusal = Some((Refusal::Commit, name.clone()));
                    }
                    Some(Reserved::Context) if !bare => {
                        refusal = Some((Refusal::Context, name.clone()));
                    }
                    Some(Reserved::Commit) if !bare => {
                        refusal = Some((Refusal::Commit, name.clone()));
                    }
                    Some(kind) => {
                        if let Some(h) = fixed_hint(kind) {
                            return Err(unsupported(
                                format!("`{name}:` is not in the query subset"),
                                h,
                            ));
                        }
                    }
                    None => {}
                }
            }
            if let Some(f) = history_field.or_else(|| field_of(&name)) {
                field = Some(f);
                i = j + 1;
            } else if refusal.is_none()
                && !bare
                && let Some(lower) = miscased_field(&name)
            {
                // Another product may let a field name be written in any
                // case; here `Rev:main` would be a text search.
                refusal = Some((Refusal::Miscased(lower), name.clone()));
            } else if refusal.is_none()
                && !bare
                && let Some(lower) = capitalised_reserved(&name)
            {
                // The same for a reserved name (backlog R40, D74):
                // `Author:alice` would be a text search.
                refusal = Some((Refusal::Capitalised(lower), name.clone()));
            }
        }
        let mut value = String::new();
        let mut quoted = false;
        let mut local = 0i64;
        while i < cs.len() {
            let c = cs[i];
            if c == '"' {
                quoted = true;
                i += 1;
                let mut closed = false;
                while i < cs.len() {
                    match cs[i] {
                        '\\' if i + 1 < cs.len() => {
                            value.push(cs[i + 1]);
                            i += 2;
                        }
                        '"' => {
                            closed = true;
                            i += 1;
                            break;
                        }
                        ch => {
                            value.push(ch);
                            i += 1;
                        }
                    }
                }
                if !closed {
                    return Err(invalid("unterminated quote").hint("close the `\"`"));
                }
                continue;
            }
            if c.is_whitespace() {
                break;
            }
            if c == '\\' && i + 1 < cs.len() {
                value.push(c);
                value.push(cs[i + 1]);
                i += 2;
                continue;
            }
            if c == '(' {
                local += 1;
            } else if c == ')' {
                if local == 0 && depth > 0 {
                    break;
                }
                local -= 1;
            }
            value.push(c);
            i += 1;
        }
        // `C:/Windows`: a drive path, text (R40's narrowing).
        if let Some((Refusal::Miscased(_) | Refusal::Capitalised(_), name)) = &refusal
            && drive_path(name, &value)
        {
            refusal = None;
        }
        if let Some((r, name)) = refusal {
            // `value` is the whole term, name and colon included (no field
            // was taken off it): the text this was a search for.
            return Err(refuse(r, &name, &value, Rewrite { regex, negated }));
        }
        let raw: String = cs[start..i].iter().collect();
        if field.is_none() && !quoted {
            match raw.as_str() {
                "or" => {
                    out.push(Tok::Or);
                    continue;
                }
                "OR" | "AND" | "NOT" | "and" => {
                    return Err(unsupported(
                        format!("`{raw}` is not an operator here"),
                        "write `or` (lowercase) for OR, juxtapose terms for AND, `-term` for NOT; \
                         quote the word to search for it",
                    ));
                }
                _ => {}
            }
        }
        if value.is_empty() {
            let e = invalid(format!("empty term `{raw}`"));
            return Err(if field == Some(Field::Rev) {
                of_rev(e.hint("give one ref or ref glob, e.g. rev:main or rev:heads/release/*"))
            } else {
                e
            });
        }
        out.push(Tok::Term { field, value });
    }
    if depth != 0 {
        return Err(invalid("unbalanced `(`").hint("close the group with `)`"));
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ast {
    Term(Field, String),
    And(Vec<Ast>),
    Or(Vec<Ast>),
    Not(Box<Ast>),
}

struct P {
    toks: Vec<Tok>,
    i: usize,
}

impl P {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.i)
    }

    fn or(&mut self) -> Result<Ast, ToolError> {
        let mut xs = vec![self.and()?];
        while self.peek() == Some(&Tok::Or) {
            self.i += 1;
            if matches!(self.peek(), None | Some(Tok::Or | Tok::RParen)) {
                return Err(invalid("`or` needs a term on both sides"));
            }
            xs.push(self.and()?);
        }
        Ok(if xs.len() == 1 {
            xs.pop().unwrap_or(Ast::And(vec![]))
        } else {
            Ast::Or(xs)
        })
    }

    fn and(&mut self) -> Result<Ast, ToolError> {
        let mut xs = Vec::new();
        loop {
            match self.peek() {
                None | Some(Tok::RParen) => break,
                Some(Tok::Or) => {
                    if xs.is_empty() {
                        return Err(invalid("`or` needs a term on both sides"));
                    }
                    break;
                }
                _ => xs.push(self.unary()?),
            }
        }
        if xs.is_empty() {
            return Err(invalid("empty query or group"));
        }
        Ok(if xs.len() == 1 {
            xs.pop().unwrap_or(Ast::And(vec![]))
        } else {
            Ast::And(xs)
        })
    }

    fn unary(&mut self) -> Result<Ast, ToolError> {
        if self.peek() == Some(&Tok::Neg) {
            self.i += 1;
            return Ok(Ast::Not(Box::new(self.primary()?)));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Ast, ToolError> {
        match self.toks.get(self.i).cloned() {
            Some(Tok::LParen) => {
                self.i += 1;
                let x = self.or()?;
                if self.peek() != Some(&Tok::RParen) {
                    return Err(invalid("unbalanced `(`"));
                }
                self.i += 1;
                Ok(x)
            }
            Some(Tok::Term { field, value }) => {
                self.i += 1;
                Ok(Ast::Term(field.unwrap_or(Field::Content), value))
            }
            Some(Tok::Neg) => Err(invalid("double negation")),
            _ => Err(invalid("expected a term")),
        }
    }
}

fn parse_ast(s: &str, regex: bool, history: bool) -> Result<Ast, ToolError> {
    if s.len() > MAX_QUERY_BYTES {
        return Err(invalid(format!(
            "query string over {MAX_QUERY_BYTES} bytes"
        )));
    }
    let toks = lex(s, regex, history)?;
    let terms = toks
        .iter()
        .filter(|t| matches!(t, Tok::Term { .. }))
        .count();
    if terms > MAX_TERMS {
        return Err(invalid(format!("{terms} terms; the limit is {MAX_TERMS}"))
            .hint("split the query into several searches"));
    }
    let mut p = P { toks, i: 0 };
    let ast = p.or()?;
    if p.i != p.toks.len() {
        return Err(invalid("unbalanced `)`"));
    }
    Ok(ast)
}

/// Case-sensitive under `case:auto`: an uppercase character outside a
/// regex escape (so `\S` and `\W` do not count).
fn auto_case(value: &str, regex: bool) -> bool {
    let mut esc = false;
    for c in value.chars() {
        if esc {
            esc = false;
            continue;
        }
        if regex && c == '\\' {
            esc = true;
            continue;
        }
        if c.is_uppercase() {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseMode {
    Yes,
    No,
    Auto,
}

struct Build {
    defaults: Defaults,
    case: CaseMode,
    atoms: Vec<Query>,
}

impl Build {
    fn sensitive(&self, value: &str, regex: bool) -> bool {
        match self.case {
            CaseMode::Yes => true,
            CaseMode::No => false,
            CaseMode::Auto => auto_case(value, regex),
        }
    }

    fn content(&mut self, a: &Ast) -> Result<CNode, ToolError> {
        Ok(match a {
            // `parse` takes every well-placed `rev:` out first.
            Ast::Term(Field::Rev, v) => return Err(rev_in_or(v)),
            Ast::Term(
                Field::HistoryType | Field::Author | Field::Before | Field::After | Field::Message,
                _,
            ) => {
                return Err(unsupported(
                    "history selector inside a boolean expression",
                    "use history selectors as top-level AND terms",
                ));
            }
            Ast::Term(f, v) if f.is_filter() || f.is_setting() => {
                let name = match f {
                    Field::Repo => "repo:",
                    Field::File => "file:",
                    Field::Lang => "lang:",
                    Field::Case => "case:",
                    _ => "select:",
                };
                return Err(unsupported(
                    format!("`{name}{v}` inside a group with content terms"),
                    "make repo:, file: and lang: top-level AND terms (an OR of one kind is fine: \
                     `(file:a or file:b) foo`); put case: and select: at the top level; \
                     or run one search per alternative",
                ));
            }
            Ast::Term(f, v) => {
                let regex = *f == Field::Regex || self.defaults.regex;
                let q = Query {
                    id: format!("qs{}", self.atoms.len()),
                    class: QueryClass::C1,
                    pattern: v.clone(),
                    is_regex: regex,
                    case_sensitive: self.sensitive(v, regex),
                    filters: Default::default(),
                    k: None,
                };
                self.atoms.push(q);
                CNode::Atom(self.atoms.len() - 1)
            }
            Ast::Not(x) => CNode::Not(Box::new(self.content(x)?)),
            Ast::And(xs) => CNode::And(
                xs.iter()
                    .map(|x| self.content(x))
                    .collect::<Result<_, _>>()?,
            ),
            Ast::Or(xs) => CNode::Or(
                xs.iter()
                    .map(|x| self.content(x))
                    .collect::<Result<_, _>>()?,
            ),
        })
    }

    fn filter(&self, f: Field, v: &str) -> Result<Filter, ToolError> {
        let rx = |what: &str| {
            if v.len() > crate::admission::MAX_PATTERN_BYTES {
                return Err(invalid(format!("{what} pattern too long")));
            }
            // D3: Unicode off, as for content atoms. Case folding is then
            // ASCII-only (KELVIN SIGN never matches `k`), and a literal
            // `é` still matches its UTF-8 bytes.
            RegexBuilder::new(v)
                .unicode(false)
                .case_insensitive(!self.sensitive(v, true))
                .size_limit(1 << 20)
                .nest_limit(crate::admission::NEST_LIMIT)
                .build()
                .map_err(|_| {
                    invalid(format!("{what}: invalid regex `{v}`"))
                        .hint("values are regexes; escape metacharacters such as `.` and `(`")
                })
        };
        Ok(match f {
            Field::Repo => {
                if v.starts_with("has.") || v.starts_with("contains.") {
                    return Err(unsupported(
                        format!("`repo:{v}` predicates are not available yet"),
                        "find repos with glob(...) first, then pass them in scope.repos",
                    ));
                }
                // Sourcegraph's `repo:name@rev` (D63 item 4). A repo id may
                // itself hold an `@` (`canon::repo_id` allows it), so the
                // hint says how to match one: in a character class.
                // The `@` is looked for outside character classes, so the
                // regex-shaped form (`^host/[a-z]+/x$@v1`, which as a regex
                // matches no repository) is refused too, and `[@]` is not.
                if let Some((at, end)) = at_outside_class(v)
                    && at > 0
                    && end < v.len()
                {
                    return Err(unsupported(
                        format!("`repo:{v}` names a revision"),
                        "name the revision apart from repo: (search_code takes a `rev:` term or \
                         the refs parameter); to match a repo id that contains `@`, write it as \
                         `[@]`",
                    ));
                }
                Filter::Repo(rx("repo")?)
            }
            Field::File => {
                if v.starts_with("has.") || v.starts_with("contains.") {
                    return Err(unsupported(
                        format!("`file:{v}` predicates are not supported"),
                        "search the content directly and add file: with a path regex",
                    ));
                }
                Filter::File(rx("file")?)
            }
            Field::Lang => Filter::Lang(lang::by_name(v).ok_or_else(|| {
                invalid(format!("unknown language `{v}`")).hint(format!("known: {}", lang::names()))
            })?),
            _ => return Err(ToolError::internal()),
        })
    }

    /// A filter group, if `a` is one: a filter term, an OR of one filter
    /// kind, or the negation of either.
    fn filter_group(&self, a: &Ast) -> Option<Result<FilterGroup, ToolError>> {
        fn collect<'a>(a: &'a Ast, out: &mut Vec<(Field, &'a str)>) -> bool {
            match a {
                Ast::Term(f, v) if f.is_filter() => {
                    out.push((*f, v));
                    true
                }
                Ast::Or(xs) => xs.iter().all(|x| collect(x, out)),
                _ => false,
            }
        }
        let (negated, inner) = match a {
            Ast::Not(x) => (true, x.as_ref()),
            x => (false, x),
        };
        let mut terms = Vec::new();
        if !collect(inner, &mut terms) {
            return None;
        }
        if terms.iter().any(|(f, _)| *f != terms[0].0) {
            return Some(Err(unsupported(
                "an OR mixes repo:, file: and lang:",
                "use one kind per OR group, e.g. `(file:a or file:b) (repo:x or repo:y)`",
            )));
        }
        Some(
            terms
                .iter()
                .map(|(f, v)| self.filter(*f, v))
                .collect::<Result<Vec<_>, _>>()
                .map(|alts| FilterGroup { negated, alts }),
        )
    }
}

fn has_rev(a: &Ast) -> bool {
    match a {
        Ast::Term(f, _) => *f == Field::Rev,
        Ast::And(xs) | Ast::Or(xs) => xs.iter().any(has_rev),
        Ast::Not(x) => has_rev(x),
    }
}

/// The first `rev:` value under `a`, for an error's detail.
fn first_rev(a: &Ast) -> Option<&str> {
    match a {
        Ast::Term(Field::Rev, v) => Some(v),
        Ast::Term(..) => None,
        Ast::And(xs) | Ast::Or(xs) => xs.iter().find_map(first_rev),
        Ast::Not(x) => first_rev(x),
    }
}

/// The values of an OR group of `rev:` terms and nothing else.
fn rev_group<'a>(a: &'a Ast, out: &mut Vec<&'a str>) -> bool {
    match a {
        Ast::Term(Field::Rev, v) => {
            out.push(v);
            true
        }
        Ast::Or(xs) => xs.iter().all(|x| rev_group(x, out)),
        _ => false,
    }
}

/// `e` marked as the refusal of a `rev:` term.
fn of_rev(mut e: ToolError) -> ToolError {
    e.rev_term = true;
    e
}

fn rev_in_or(v: &str) -> ToolError {
    of_rev(unsupported(
        format!("`rev:{v}` inside a group with other terms"),
        "make rev: a top-level AND term; for several refs write one OR group of rev: terms \
         and nothing else, e.g. `(rev:a or rev:b) foo`",
    ))
}

/// [`canon::REF_GLOB_HINT`] in the syntax of the query string: the hint of
/// a `rev:` glob without a namespace. Fixed text, like that one.
pub const REV_GLOB_HINT: &str = "start the glob with its namespace (after the `!`, if any): \
     `rev:refs/**` is every visible branch and tag, `rev:refs/heads/...` or `rev:refs/tags/...` \
     is one kind, e.g. `rev:refs/heads/release-*`";

/// `e` with `hint` in place of its own when it refuses a `rev:` term
/// ([`ToolError::rev_term`]); any other error unchanged. For a caller that
/// refuses every `rev:` term, where naming a `rev:` would lead to a second
/// refusal.
pub fn rev_refusal_with(mut e: ToolError, hint: &str) -> ToolError {
    if e.rev_term {
        e.hint = Some(hint.to_string());
    }
    e
}

/// Check one `rev:` value as the `refs` entry it is (D63 items 1 and 4).
fn rev_value(v: &str) -> Result<(), ToolError> {
    let shown = || format!("`rev:{v}`");
    if v.starts_with("*!") {
        return Err(unsupported(
            shown(),
            "write an exclusion as `rev:!...` with a glob and its namespace, e.g. \
             rev:!heads/wip/**",
        ));
    }
    if v.starts_with('*') {
        // Dropping the `*` helps only where a namespace follows it and what
        // is left is accepted (`refs/*` and `heads/` are not).
        let rest = v.trim_start_matches('*');
        let named = ["refs/", "heads/", "tags/"]
            .iter()
            .any(|ns| rest.starts_with(ns))
            && rev_value(rest).is_ok();
        return Err(unsupported(
            shown(),
            if named {
                "drop the leading `*`; a glob is written with its namespace, e.g. rev:heads/x/*"
            } else {
                REV_GLOB_HINT
            },
        ));
    }
    // Any `(`: an unquoted predicate with a space (`rev:at.time(2 years
    // ago)`) is cut at the space, so its value does not end with `)`.
    if v.contains('(') {
        return Err(unsupported(
            format!("{}: revision predicates are not supported", shown()),
            "name a ref or a ref glob, e.g. rev:main or rev:tags/v1.*",
        ));
    }
    if v.contains(':') {
        return Err(unsupported(
            shown(),
            "one ref per rev: term; for several write an OR group, e.g. `(rev:a or rev:b)`",
        ));
    }
    // The same split as the `refs` parameter (`Ctx::scope_where`).
    if v.starts_with('!') || v.contains('*') {
        canon::ref_glob(v).map_err(|e| {
            let no_namespace = e.rule == canon::GLOB_NEEDS_NAMESPACE;
            let e = ToolError::from(e);
            if no_namespace {
                e.hint(REV_GLOB_HINT)
            } else {
                e
            }
        })?;
    } else {
        canon::ref_arg(v)?;
    }
    Ok(())
}

/// Parse and compile a D8 query string.
pub fn parse(s: &str, defaults: Defaults) -> Result<Parsed, ToolError> {
    match compile(s, defaults, false, None)? {
        QueryPlan::Content(parsed) => Ok(parsed),
        QueryPlan::History(_) => Err(ToolError::internal()),
    }
}

/// The history mode selected by a query or request argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryMode {
    /// Commit metadata, including merges.
    Commits,
    /// Changes in non-merge commits.
    Diffs,
}

/// Compiled history selectors. Ref and repository filters use the content parser's rules.
#[derive(Debug, Clone)]
pub struct HistoryQuery {
    /// Selected history mode.
    pub mode: HistoryMode,
    /// Author expression over the visible identity.
    pub author: Option<String>,
    /// Commit message expression (requires content search).
    pub message: Option<String>,
    /// Inclusive upper committer date.
    pub before: Option<String>,
    /// Inclusive lower committer date.
    pub after: Option<String>,
    /// Explicit case sensitivity for metadata.
    pub case_sensitive: bool,
    /// Repository and path selectors.
    pub filters: Vec<FilterGroup>,
    /// Ref selectors in their canonical input order.
    pub rev: Option<Vec<String>>,
}

/// Result of compiling with the history capability enabled.
#[derive(Debug, Clone)]
pub enum QueryPlan {
    /// Ordinary content search.
    Content(Parsed),
    /// History search.
    History(HistoryQuery),
}

/// Whether the parsed query selects a history walk. Admission checks arguments
/// before it can see the toolset or construct the walk.
pub(crate) fn selects_history(s: &str) -> bool {
    fn has_type(a: &Ast) -> bool {
        match a {
            Ast::And(terms) => terms.iter().any(has_type),
            Ast::Term(Field::HistoryType, _) => true,
            _ => false,
        }
    }
    s.contains("type:") && parse_ast(s, false, true).is_ok_and(|a| has_type(&a))
}

/// The hint of a history filter without a history mode. Only `type:commit`
/// is named: `type:diff` is refused while history content search is off
/// (the only setting built), so suggesting it would send the caller to a
/// second refusal.
pub const HISTORY_MODE_HINT: &str = "add type:commit";

/// Parse the default arm's history-enabled query, including an optional structured mode.
pub fn parse_with_history(
    s: &str,
    defaults: Defaults,
    mode: Option<HistoryMode>,
) -> Result<QueryPlan, ToolError> {
    compile(s, defaults, true, mode)
}

fn compile(
    s: &str,
    defaults: Defaults,
    history: bool,
    mut mode: Option<HistoryMode>,
) -> Result<QueryPlan, ToolError> {
    let mut ast = if mode.is_some() && s.trim().is_empty() && s.len() <= MAX_QUERY_BYTES {
        Ast::And(Vec::new())
    } else {
        parse_ast(s, defaults.regex, history)?
    };
    // `case:` and `select:` apply to the whole query (as in Zoekt), so they
    // may also sit in a top-level OR branch: `case:yes a or b`.
    let mut settings = Vec::new();
    if let Ast::Or(branches) = &mut ast {
        for b in branches.iter_mut() {
            if let Ast::And(xs) = b {
                xs.retain(|x| {
                    let keep = !matches!(x, Ast::Term(f, _) if f.is_setting());
                    if !keep {
                        settings.push(x.clone());
                    }
                    keep
                });
                if xs.len() == 1 {
                    *b = xs.pop().unwrap_or(Ast::And(vec![]));
                } else if xs.is_empty() {
                    return Err(invalid("an OR branch has only case: or select:"));
                }
            } else if matches!(b, Ast::Term(f, _) if f.is_setting()) {
                return Err(invalid("an OR branch has only case: or select:"));
            }
        }
    }
    let conjuncts: Vec<Ast> = match ast {
        Ast::And(xs) => {
            // Flatten nested top-level ANDs from parentheses.
            let mut out = Vec::new();
            let mut stack: Vec<Ast> = xs.into_iter().rev().collect();
            while let Some(x) = stack.pop() {
                match x {
                    Ast::And(ys) => stack.extend(ys.into_iter().rev()),
                    y => out.push(y),
                }
            }
            out
        }
        x => vec![x],
    };
    let conjuncts: Vec<Ast> = settings.into_iter().chain(conjuncts).collect();
    let (mut author, mut message, mut before, mut after) = (None, None, None, None);
    let mut case = None;
    let mut select = None;
    let mut rest = Vec::new();
    // `rev:` (D63 items 2 to 4): the positive entries (one term or one OR
    // group), then the negated globs.
    let mut rev_pos: Vec<String> = Vec::new();
    let mut rev_neg: Vec<String> = Vec::new();
    let mut rev_groups = 0usize;
    for c in conjuncts {
        let mut group = Vec::new();
        if rev_group(&c, &mut group) {
            for v in &group {
                rev_value(v).map_err(of_rev)?;
            }
            if let [v] = group[..]
                && matches!(c, Ast::Term(..))
                && v.starts_with('!')
            {
                rev_neg.push(v.to_string());
                continue;
            }
            if let Some(v) = group.iter().find(|v| v.starts_with('!')) {
                return Err(of_rev(unsupported(
                    format!("`rev:{v}` inside an OR group"),
                    "put `rev:!glob` beside the group as its own top-level term, e.g. \
                     `(rev:a or rev:b) rev:!heads/wip/**`",
                )));
            }
            rev_groups += 1;
            if rev_groups > 1 {
                return Err(of_rev(unsupported(
                    "two rev: terms side by side would mean a file on both refs",
                    "write `(rev:a or rev:b)`",
                )));
            }
            rev_pos.extend(group.iter().map(|v| v.to_string()));
            continue;
        }
        match &c {
            Ast::Not(x) if has_rev(x) => {
                return Err(of_rev(match x.as_ref() {
                    Ast::Term(_, v) => unsupported(
                        format!("`-rev:{v}`"),
                        "write `rev:!x`; a negated value must be a glob with its namespace",
                    ),
                    _ => unsupported(
                        "rev: inside a negated group",
                        "exclude refs with `rev:!glob` as a top-level term, e.g. \
                         rev:!heads/wip/**",
                    ),
                }));
            }
            x if has_rev(x) => {
                return Err(rev_in_or(first_rev(x).unwrap_or_default()));
            }
            Ast::Term(Field::HistoryType, v) => {
                let selected = match v.as_str() {
                    "commit" => HistoryMode::Commits,
                    "diff" => HistoryMode::Diffs,
                    _ => return Err(invalid("unknown history type")),
                };
                if mode.replace(selected).is_some() {
                    return Err(invalid("history mode is set twice")
                        .hint("use one type: term or one history argument"));
                }
            }
            Ast::Term(f @ (Field::Author | Field::Message | Field::Before | Field::After), v) => {
                let slot = match f {
                    Field::Author => &mut author,
                    Field::Message => &mut message,
                    Field::Before => &mut before,
                    _ => &mut after,
                };
                if slot.replace(v.clone()).is_some() {
                    return Err(invalid("duplicate history filter"));
                }
            }
            Ast::Term(Field::Case, v) => {
                let m = match v.as_str() {
                    "yes" => CaseMode::Yes,
                    "no" => CaseMode::No,
                    "auto" => CaseMode::Auto,
                    _ => {
                        return Err(
                            invalid(format!("case:{v}")).hint("use case:yes, case:no or case:auto")
                        );
                    }
                };
                if case.replace(m).is_some_and(|old| old != m) {
                    return Err(invalid("conflicting case: terms"));
                }
            }
            Ast::Term(Field::Select, v) => {
                let s = match v.as_str() {
                    "repo" => Select::Repo,
                    "file" => Select::File,
                    _ => {
                        return Err(unsupported(
                            format!("select:{v}"),
                            "use select:repo or select:file",
                        ));
                    }
                };
                if select.replace(s).is_some_and(|old| old != s) {
                    return Err(invalid("conflicting select: terms"));
                }
            }
            Ast::Not(x) if matches!(x.as_ref(), Ast::Term(f, _) if f.is_setting()) => {
                return Err(invalid("case: and select: cannot be negated"));
            }
            _ => rest.push(c),
        }
    }
    let case = case.unwrap_or(match defaults.case_sensitive {
        Some(true) => CaseMode::Yes,
        Some(false) => CaseMode::No,
        None => CaseMode::Auto,
    });
    let mut b = Build {
        defaults,
        case,
        atoms: Vec::new(),
    };
    let mut filters = Vec::new();
    let mut content = Vec::new();
    for c in &rest {
        match b.filter_group(c) {
            Some(g) => filters.push(g?),
            None => content.push(b.content(c)?),
        }
    }
    let rev = (!rev_pos.is_empty() || !rev_neg.is_empty()).then(|| {
        rev_pos.extend(rev_neg);
        rev_pos
    });
    if let Some(mode) = mode {
        if mode == HistoryMode::Diffs || message.is_some() {
            return Err(unsupported(
                "history content search is unavailable",
                crate::history::CONTENT_SEARCH_OFF,
            ));
        }
        if select.is_some() {
            return Err(unsupported("select: in a history query", "drop select:"));
        }
        if !content.is_empty() {
            return Err(unsupported(
                "content terms in a history query",
                "use metadata selectors for commit search",
            ));
        }
        if filters
            .iter()
            .flat_map(|g| &g.alts)
            .any(|f| !matches!(f, Filter::Repo(_)))
        {
            return Err(unsupported(
                "file: or lang: in a commit query",
                "use repo: to select repositories",
            ));
        }
        return Ok(QueryPlan::History(HistoryQuery {
            mode,
            author,
            message,
            before,
            after,
            case_sensitive: case == CaseMode::Yes,
            filters,
            rev,
        }));
    }
    if author.is_some() || message.is_some() || before.is_some() || after.is_some() {
        return Err(unsupported(
            "history filters require a history mode",
            HISTORY_MODE_HINT,
        ));
    }
    if content.is_empty() {
        return Err(invalid("the query has no content term")
            .hint("to find files by name or path use glob(...)"));
    }
    let formula = if content.len() == 1 {
        content.pop().unwrap_or(CNode::And(vec![]))
    } else {
        CNode::And(content)
    };
    Ok(QueryPlan::Content(Parsed {
        program: Program::new(b.atoms, formula, filters)?,
        select,
        rev,
    }))
}

#[cfg(test)]
mod tests;
