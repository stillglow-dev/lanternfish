//! Syntactic code navigation: `lf_nav_definitions` and `lf_nav_references`
//! (docs/design/nav.md §3, §7).
//!
//! ```json
//! {"symbol": "parseConfig"}
//! {"symbol": "parseConfig", "repo": "host/acme/api", "ref": "v1.2"}
//! {"symbol": "Handler", "scope": "scope", "refs": ["refs/heads/*"], "path": "**/*.go", "roles": ["definition"]}
//! {"symbol": "Widget", "repo": "host/acme/lib", "scope": "dependents"}
//! ```
//!
//! **Labels, never filters (§3.2).** Both tools return the same row set:
//! every word-bounded, case-sensitive occurrence of the symbol in the
//! visible content in scope (the **lexical set**). The syntactic tier only
//! labels and orders the rows; it never removes one. A row whose file has no
//! syntactic data (another language, a parse that failed or was cut, a nav
//! state that is unavailable) is still a row, at the `search` tier, with a
//! `reason`. `roles` is an explicit filter; the counts always cover the
//! whole set.
//!
//! **Pipeline (§7.2).**
//! 1. The scope resolves through [`Ctx`], so a hidden repo or ref answers
//!    exactly as a nonexistent one.
//! 2. The lexical tier is [`Ctx::run`] in the batch class (exhaustive),
//!    with a [`PostVerify`] that keeps the lines holding a boundary-valid
//!    occurrence: ACL before anything is counted, canonical order, the
//!    batch budgets, `complete` and `skipped[]` are `search_code`'s.
//! 3. Each visible group's doc and the grammar of **that group's path**
//!    give its nav record (memoized per `(doc, grammar)`, never per blob
//!    alone), and each occurrence gets a role, a tier and a kind or reason.
//! 4. Rows are ordered by `(role rank for the tool, repo, ref, path, line,
//!    column)`, cut at `limit` and at the response caps (`cap`), with exact
//!    counts of the uncut set.
//! 5. Path-only files (binary, too large, symlinks) are disclosed as
//!    `search_code` discloses them: `skipped[]` entries, from a listing
//!    with a `path` and from the generation's stored per-ref counts
//!    without one (`skipped_hint` only when the generation has none).
//!
//! **Leaks (§8).** A nav record is a pure function of the visible doc's
//! content and the visible path's grammar; availability is generation-wide
//! (fixed when the snapshot is opened); order, counts and coverage are
//! computed over visible groups only. Graph scopes read the dependency
//! graph with [`Visible::Refs`]. Error texts echo only the caller's
//! strings or are fixed.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::Arc;

use lanternfish_deps::Scope as DepScope;
use lanternfish_deps::query::{self, Filters, Visible};
use lanternfish_nav::{ImportStatus, NavRecord, Status, grammar_of};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::admission::{CancelToken, Class, ClockRun, Stop};
use crate::canon;
use crate::core::{BUDGET_HINT, Core, Ctx, PostMatch, PostVerify, RunOpts, Scope};
use crate::deps::DepsDb;
use crate::error::{ErrorCode, ToolError};
use crate::meta::{Envelope, SkipScope, Skipped, Truncation, TruncationReason};
use crate::principal::Principal;
use crate::program::{Filter, FilterGroup, Program};
use crate::search_code::{
    Format, check_lists, cut_path, long_paths_skip, path_only_skips, stored_path_only_counts,
};
use crate::snapshot::{DocId, Grammar, NavLookup};

/// The tool names, in `tools/list` order.
pub const NAV_TOOL_NAMES: [&str; 2] = ["lf_nav_definitions", "lf_nav_references"];

/// The query parser's refusal of a `sym:` term, as its detail reads
/// (`qs.rs`, the reserved names). `sym:` is not query syntax (D75 item 2).
pub const SYM_REFUSAL: &str = "`sym:` is not in the query subset";

/// The hint of that refusal where an agent is offered `lf_nav_definitions`
/// (backlog R15): the default arm with nav on, on the agents' transports.
/// Everywhere else (every evaluation arm, nav off, the web UI's calls,
/// `/api/search`) the parser's own hint stands byte for byte.
pub const SYM_NAV_HINT: &str = "symbol search is not in the query string; call \
lf_nav_definitions with the name, e.g. {\"symbol\": \"Name\"} (definitions by name, not \
type-checked), or search the definition text, e.g. `func Name\\(`";

/// `e` with [`SYM_NAV_HINT`] when it is the parser's `sym:` refusal; any
/// other error unchanged. The caller decides where nav is offered.
pub fn sym_refusal_with_nav(mut e: ToolError) -> ToolError {
    if e.code == ErrorCode::UnsupportedQuery && e.detail.as_deref() == Some(SYM_REFUSAL) {
        e.hint = Some(SYM_NAV_HINT.to_string());
    }
    e
}

/// Default `limit` (rows).
pub const DEFAULT_LIMIT: usize = 50;
/// Largest `limit`.
pub const MAX_LIMIT: usize = 200;
/// Longest `symbol`, in bytes [T].
pub const MAX_SYMBOL_BYTES: usize = 128;

/// The `skipped[]` hint of files left unclassified by the occurrence
/// budget ([`crate::admission::Budgets::nav_occurrences`]).
pub const OCCURRENCES_HINT: &str = "too many occurrences to classify in one call; narrow with \
     path, repos or refs, or filter a longer symbol";

/// Why classification stopped before the last group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cut {
    /// The request's deadline.
    Deadline,
    /// The occurrence budget (memory).
    Occurrences,
}

/// The refusal of a graph scope on a server without a dependency graph
/// (fixed text, §7.4).
pub const NO_GRAPH: &str = "scope deps_of_repo/dependents needs a dependency graph, which this \
     server does not have";

/// The refusal of a graph scope with `ref`, `refs` or `repos`, or without
/// `repo` (fixed text, §7.1).
pub const GRAPH_ARGS: &str = "scope deps_of_repo/dependents takes repo and no ref, refs or \
     repos: the dependency graph covers the refs it was built from (default branches, or every pinned ref with --all-refs)";

/// The server instructions paragraph for the nav tools.
pub const NAV_INSTRUCTIONS: &str = "\
- lf_nav_definitions and lf_nav_references find an identifier (exact, \
case-sensitive, word-bounded) across visible repos and refs. Both return \
every occurrence; each row has a tier and a role: syntactic \
definition or code (parsed: Rust, Go, Java, JavaScript, TypeScript, Python, \
C, C++), or search-tier comment, string or unparsed (another language, or a \
file that could not be parsed; reason says why). code is a use or an \
uncaptured definition, not a resolved reference. lf_nav_definitions lists \
definitions first, lf_nav_references code first; roles filters explicitly \
and counts always cover every row. Scope: repo (with ref), or \
repos/refs/path as search_code, or deps_of_repo/dependents of a repo where \
the server has a dependency graph.";

/// What the default arm's instructions say of `from` and `imports`: in
/// [`NAV_INSTRUCTIONS`], before its last sentence ([`nav_instructions`]).
/// Short: with the history tools' paragraph the instructions must stay
/// under the length a client cuts at. The argument's own description
/// ([`add_import_labels`]) says each label and language.
pub const NAV_IMPORTS_SENTENCES: &str = "\
For same-named symbols, pass from, the defining module as imported \
(std::fs, a/b.h): rows say if the file imports it; imports filters. \
Keeping imported, in_module and unknown drops only not_imported (blind to \
headers within headers and packages a build remaps). ";

/// The nav paragraph of an arm that offers `from` and `imports`
/// ([`crate::toolset::Arm::offers_import_labels`]).
pub fn nav_instructions() -> String {
    let at = NAV_INSTRUCTIONS
        .rfind("Scope: repo")
        .expect("the paragraph ends with its scopes");
    format!(
        "{}{NAV_IMPORTS_SENTENCES}{}",
        &NAV_INSTRUCTIONS[..at],
        &NAV_INSTRUCTIONS[at..]
    )
}

/// Where a call looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NavScope {
    /// `repo` at `ref` (default branch when absent).
    Repo,
    /// `repo` and the repos it depends on, at their default branches.
    DepsOfRepo,
    /// `repo` and the repos that depend on it, at their default branches.
    Dependents,
    /// `repos` / `refs` / `path`, as `search_code`.
    Scope,
}

/// What an occurrence is (§3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The name of a captured definition, outside error regions.
    Definition,
    /// Parsed code outside comments, strings and error regions.
    Code,
    /// Inside a comment.
    Comment,
    /// Inside a string or template literal.
    String,
    /// No syntactic data applies (`reason`).
    Unparsed,
}

impl Role {
    /// The response name.
    pub const fn name(self) -> &'static str {
        match self {
            Role::Definition => "definition",
            Role::Code => "code",
            Role::Comment => "comment",
            Role::String => "string",
            Role::Unparsed => "unparsed",
        }
    }

    /// The tier of a role (§3.1, O6).
    pub const fn tier(self) -> Tier {
        match self {
            Role::Definition | Role::Code => Tier::Syntactic,
            Role::Comment | Role::String | Role::Unparsed => Tier::Search,
        }
    }

    /// Every role, in response order.
    pub const ALL: [Role; 5] = [
        Role::Definition,
        Role::Code,
        Role::Comment,
        Role::String,
        Role::Unparsed,
    ];
}

/// A confidence tier. `precise` is reserved and never emitted (SCIP is a
/// non-goal).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// From the parse.
    Syntactic,
    /// From the lexical sweep alone.
    Search,
}

impl Tier {
    /// The response name.
    pub const fn name(self) -> &'static str {
        match self {
            Tier::Syntactic => "syntactic",
            Tier::Search => "search",
        }
    }
}

/// Most bytes of `from`. The schema says the same number in words: its
/// `maxLength` would count characters.
pub const MAX_FROM_BYTES: usize = 256;

/// What a file's own import table says about the module asked for with
/// `from`. It is a label on a row and never drops one: `imports` filters
/// explicitly, and the counts cover every row.
///
/// The module is matched as written: nothing is resolved to a repository,
/// a package or a file, so the label is a function of the row's own file
/// (its content, repository id and path) and the caller's argument alone.
///
/// A wrong [`ImportLabel::NotImported`] points a reader away from a true
/// reference, so it is said only where nothing in the file speaks
/// against it; every doubt is [`ImportLabel::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportLabel {
    /// An import statement of the file names the module.
    Imported,
    /// No import names it, and the file's own place (its repository id
    /// and path) ends as the module's name does, in two names at least: a
    /// file of the module itself, which needs no import. A guess from
    /// names, said as one.
    InModule,
    /// Every import of the file was read, none loads the module or may
    /// lead to it, the file does not write the module's path in full, and
    /// its place is not the module's.
    ///
    /// What it does not see: a C or C++ header reached through another
    /// header; a build that maps a package to a directory of another name
    /// (Python `package_dir`, a bundler's alias that looks like a
    /// package); a name that some other module exports again.
    NotImported,
    /// The file may use the module, or its imports are not all known:
    ///
    /// - not parsed or parsed with errors, a load that the table does not
    ///   list (`require`, `import(`, `__import__`, a Rust macro that can
    ///   import, a C include that is not a path, a C++ module), or too
    ///   many imports;
    /// - an import that may be the module under another spelling: a
    ///   relative one, one a build maps (`@/a`, `~/a`, `#a`), in C the
    ///   same file name under another directory, in Rust a path that
    ///   starts at a module of the crate;
    /// - an import of a parent of the module, or of a name from a parent
    ///   (`import os` for `os.path`), through which it may be reached;
    /// - the module's path written out in the file (`std::fs::read()`), or
    ///   a module that needs no import (`java.lang`);
    /// - a place that has one name of the module and no more: `email` is a
    ///   directory of many repositories, and not Python's module there.
    Unknown,
}

impl ImportLabel {
    /// Every label, in response order.
    pub const ALL: [ImportLabel; 4] = [
        ImportLabel::Imported,
        ImportLabel::InModule,
        ImportLabel::NotImported,
        ImportLabel::Unknown,
    ];

    /// The response name.
    pub const fn name(self) -> &'static str {
        match self {
            ImportLabel::Imported => "imported",
            ImportLabel::InModule => "in_module",
            ImportLabel::NotImported => "not_imported",
            ImportLabel::Unknown => "unknown",
        }
    }
}

/// Whether `inner` is `outer` followed by `sep` and more: inside it, on a
/// whole component.
fn inside(inner: &[u8], outer: &[u8], sep: u8) -> bool {
    inner.len() > outer.len() && inner.starts_with(outer) && inner[outer.len()] == sep
}

/// Whether the last part of a dotted Java name is written as a class is.
fn class_name(name: &[u8]) -> bool {
    let last = name.iter().rposition(|b| *b == b'.').map_or(0, |n| n + 1);
    name.get(last).is_some_and(u8::is_ascii_uppercase)
}

/// What one import says about the module `from`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Loads {
    /// It names the module, or something inside it.
    Yes,
    /// It may be a way to the module: a parent of it, or another spelling.
    Maybe,
    No,
}

impl Loads {
    /// `Yes` or `Maybe`, else `No`.
    fn of(yes: bool, maybe: bool) -> Loads {
        match (yes, maybe) {
            (true, _) => Loads::Yes,
            (_, true) => Loads::Maybe,
            _ => Loads::No,
        }
    }
}

/// Whether an import of `module` (with `member`, when the statement names
/// one, or `wildcard`, when it brings every name) loads the module
/// `from`, in `grammar`'s own terms.
///
/// - Everywhere: the module as written is `from`.
/// - Java and Python, on whole dotted components:
///   - `module.member` is `from` (`import a.b.C;` imports the class
///     `a.b.C`; `from a import b` loads `a.b` when it is a module);
///   - `module` is inside `from` (`import a.b.c` and
///     `from a.b.c import d` load `a.b`; `import a.b.C.Inner;` and
///     `import static a.b.C.m;` name the package `a.b`);
///   - a wildcard import of `module`, with `from` inside it
///     (`import a.b.*;` brings the class `a.b.C`; `from a import *` may
///     bring `a.b`).
///   - Java's packages do not nest: `import a.b.*;` brings no name of the
///     package `a.b.c`, and an import from `a.b.c` none of `a.b`. A name
///     that starts with a capital is taken for a class, and only a class
///     directly in the package is brought; else it is a maybe.
///   - Maybe: `from` is inside what is imported (`import os` for
///     `os.path`, `import a.b.C;` for `a.b.C.Inner`). In Python also
///     inside the module a member is taken from, since a package passes
///     on names of its modules (`from json import JSONDecoder` for
///     `json.decoder`), and a module of two names or more that `from`
///     ends with (`import b.c` for `a.b.c`: where the top is, the path
///     setting says).
/// - JavaScript and TypeScript: `module` is a path inside the package
///   `from` (`lodash/map` for `lodash`), and a `node:` prefix is the same
///   module without it. Maybe: `from` is a path inside `module`, or the
///   two differ in a file extension or a last `/index` alone.
/// - Go, C and C++: nothing more. An import path names one package,
///   and an `#include` one file.
///
/// Rust is not matched here but in [`rust_loads`].
fn loads(
    grammar: Grammar,
    module: &[u8],
    member: Option<&[u8]>,
    wildcard: bool,
    from: &[u8],
) -> Loads {
    if module == from {
        return Loads::Yes;
    }
    match grammar {
        Grammar::Java | Grammar::Python => {
            // What follows `module.member` in `from`, when it starts so.
            let after_member = member.and_then(|m| {
                inside(from, module, b'.')
                    .then(|| from[module.len() + 1..].strip_prefix(m))
                    .flatten()
            });
            let parent = if grammar == Grammar::Python || member.is_none() {
                inside(from, module, b'.')
            } else {
                after_member.is_some_and(|rest| rest.starts_with(b"."))
            };
            let tail = grammar == Grammar::Python
                && module.contains(&b'.')
                && !module.starts_with(b".")
                && from
                    .strip_suffix(module)
                    .is_some_and(|head| head.ends_with(b"."));
            let java = grammar == Grammar::Java;
            // What follows `outer.` in `inner`, when it is inside.
            let class_in = |inner: &[u8], outer: &[u8]| {
                inner[outer.len() + 1..]
                    .first()
                    .is_some_and(u8::is_ascii_uppercase)
            };
            let holds = inside(module, from, b'.');
            let brings = wildcard && inside(from, module, b'.');
            Loads::of(
                (holds && (!java || class_in(module, from) || class_name(from)))
                    || (brings
                        && (!java
                            || (class_in(from, module)
                                && !from[module.len() + 1..].contains(&b'.'))))
                    || after_member == Some(b""),
                parent || tail || holds || brings,
            )
        }
        Grammar::JavaScript | Grammar::TypeScript | Grammar::Tsx => {
            let module = module.strip_prefix(b"node:").unwrap_or(module);
            let from = from.strip_prefix(b"node:").unwrap_or(from);
            Loads::of(
                module == from || inside(module, from, b'/'),
                inside(from, module, b'/') || js_file(module) == js_file(from),
            )
        }
        _ => Loads::No,
    }
}

/// A JavaScript specifier without a file extension and a last `/index`,
/// which the resolver may add.
fn js_file(spec: &[u8]) -> &[u8] {
    let bare = [
        &b".d.ts"[..],
        b".js",
        b".mjs",
        b".cjs",
        b".jsx",
        b".ts",
        b".mts",
        b".cts",
        b".tsx",
    ]
    .iter()
    .find_map(|x| spec.strip_suffix(*x))
    .unwrap_or(spec);
    bare.strip_suffix(b"/index").unwrap_or(bare)
}

/// Whether a module is written relative to the importing file (Python
/// `.`, `..pkg`; JavaScript `./a`, `../a`, `/a`), or, in JavaScript, in a
/// form that a build or a loader maps and that is no package name (`@/a`,
/// `~/a`, `#a`, `$lib/a`, `npm:a`, `https:...`, `x!./a`, `./a?raw`). What
/// it names is not in the table.
fn relative(grammar: Grammar, module: &[u8]) -> bool {
    match grammar {
        Grammar::Python => module.starts_with(b"."),
        Grammar::JavaScript | Grammar::TypeScript | Grammar::Tsx => {
            let module = module.strip_prefix(b"node:").unwrap_or(module);
            matches!(module.first(), Some(b'.' | b'/' | b'~' | b'#' | b'$'))
                || module.starts_with(b"@/")
                || module.iter().any(|b| matches!(b, b':' | b'!' | b'?'))
        }
        _ => false,
    }
}

/// A relative Python import (`.`, `..pkg`, with `member` or a
/// `wildcard`), resolved against the importing file's own place: its
/// repository id and path, as [`place_of`] reads them.
///
/// One dot is the file's directory, each further dot one directory up;
/// the names after the dots, then the member, follow. Where the
/// top-level package starts is not known, so the resolved names load
/// `from` when `from`'s dotted names appear in them as a run: any
/// directory may be the root, and an import of `a.b.c` loads `a.b`. They
/// may lead to it when they, or the package the member is taken from,
/// end with a parent of `from`. A `from` of one name is a top-level
/// package or module. A relative import names nothing at the top, and that
/// a directory above the file has the name says little: such an import may
/// lead to it at most.
/// A `from` that is not a dotted name of identifiers is no Python
/// module, and no relative import is it.
fn python_relative(
    module: &[u8],
    member: Option<&[u8]>,
    wildcard: bool,
    place: (&str, &str),
    from: &[u8],
) -> Loads {
    let ident = |p: &[u8]| {
        !p.is_empty()
            && p.iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b >= 0x80)
    };
    let want: Vec<&[u8]> = from.split(|b| *b == b'.').collect();
    if !want.iter().all(|p| ident(p)) {
        return Loads::No;
    }
    let dots = module.iter().take_while(|b| **b == b'.').count();
    let (repo, path) = place;
    let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
    let mut names: Vec<&[u8]> = repo
        .split('/')
        .chain(dir.split('/'))
        .filter(|p| !p.is_empty())
        .map(str::as_bytes)
        .collect();
    // The repository id's parts are not Python packages to climb out of.
    let depth = dir.split('/').filter(|p| !p.is_empty()).count();
    if dots == 0 || dots - 1 > depth {
        return Loads::Maybe;
    }
    names.truncate(names.len() - (dots - 1));
    names.extend(
        module[dots..]
            .split(|b| *b == b'.')
            .filter(|p| !p.is_empty()),
    );
    let package_len = names.len();
    names.extend(member);
    if names.windows(want.len()).any(|w| w == want.as_slice()) {
        return Loads::of(want.len() > 1, true);
    }
    // A star import brings names that are not written: `from` may be
    // one more name under the package.
    if wildcard && want.len() > 1 && names[..package_len].ends_with(&want[..want.len() - 1]) {
        return Loads::Yes;
    }
    let parent = (1..want.len())
        .any(|k| names.ends_with(&want[..k]) || names[..package_len].ends_with(&want[..k]));
    Loads::of(false, wildcard || parent)
}

/// Whether a C or C++ include of `module` may be the header `from`
/// under another spelling: the same file name with other directories
/// before it (`stream.h`, `../codec/stream.h` for `codec/stream.h`).
/// Where an include is looked up is the build's business.
fn c_may_be(module: &[u8], from: &[u8]) -> bool {
    let name = |p: &'_ [u8]| {
        let cut = p.iter().rposition(|b| matches!(b, b'/' | b'\\'));
        cut.map_or(0, |n| n + 1)
    };
    module[name(module)..] == from[name(from)..]
}

// ---- Rust paths ----

/// Whether `path` starts with `prefix` on whole `::` names.
fn rust_within(path: &[u8], prefix: &[u8]) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"::"))
}

/// The names of a path, each without the `r#` of a raw identifier.
fn rust_names(path: &[u8]) -> Vec<&[u8]> {
    let mut names = Vec::new();
    let mut rest = path;
    while let Some(n) = rest.windows(2).position(|w| w == b"::") {
        names.push(&rest[..n]);
        rest = &rest[n + 2..];
    }
    names.push(rest);
    for n in &mut names {
        *n = n.strip_prefix(b"r#").unwrap_or(n);
    }
    names
}

/// The crates whose items are one library's under three names.
fn rust_std(name: &[u8]) -> bool {
    matches!(name, b"std" | b"core" | b"alloc")
}

/// Whether `name` is a public module at the root of the standard library,
/// by what `std`, `core` and `alloc` document. A name that is not listed (a
/// macro, a primitive, a newer module) is only not known to be one.
/// `prelude` is left out: it is there to pass names on.
fn rust_std_module(name: &[u8]) -> bool {
    const MODULES: [&[u8]; 47] = [
        b"alloc",
        b"any",
        b"arch",
        b"array",
        b"ascii",
        b"backtrace",
        b"borrow",
        b"boxed",
        b"cell",
        b"char",
        b"clone",
        b"cmp",
        b"collections",
        b"convert",
        b"default",
        b"env",
        b"error",
        b"f32",
        b"f64",
        b"ffi",
        b"fmt",
        b"fs",
        b"future",
        b"hash",
        b"hint",
        b"io",
        b"iter",
        b"marker",
        b"mem",
        b"net",
        b"num",
        b"ops",
        b"option",
        b"os",
        b"panic",
        b"path",
        b"pin",
        b"process",
        b"ptr",
        b"rc",
        b"result",
        b"slice",
        b"str",
        b"string",
        b"sync",
        b"thread",
        b"time",
    ];
    MODULES.contains(&name)
}

/// Whether the names of one path start with the other's: the shorter is
/// the other, or on the way to it.
fn rust_along(a: &[&[u8]], b: &[&[u8]]) -> bool {
    a.iter().zip(b).all(|(x, y)| x == y)
}

/// Whether `path` may name what `from` names, or a path inside it or on
/// the way to it, although it is spelled otherwise. Where the file is in
/// its crate is not in the table, so:
///
/// - `self::p` and `super::p` are `m::p` for a module `m` that is not
///   known and may be inside `from`: always;
/// - `crate::p` is `x::p` for the crate's own name `x`: `p` is compared
///   with `from` after its first name, and with all of it, since a file
///   of the 2015 edition writes `p` alone for it;
/// - `p` may start at a module of the crate (`mod codec; use codec::X;`,
///   and every path of the 2015 edition): it is compared with every end
///   of `from`;
/// - a `from` that is itself written `crate::p` is compared with `path`
///   after its first name;
/// - `std::p`, `core::p` and `alloc::p` are compared as one.
fn rust_other_spelling(path: &[u8], from: &[u8]) -> bool {
    let (path, from) = (rust_names(path), rust_names(from));
    match path[0] {
        b"self" | b"super" => true,
        b"crate" => rust_along(&path[1..], &from[1..]) || rust_along(&path[1..], &from),
        first => {
            (1..from.len()).any(|k| rust_along(&path, &from[k..]))
                || (from[0] == b"crate" && path.len() > 1 && rust_along(&path[1..], &from[1..]))
                || (rust_std(first) && rust_std(from[0]) && rust_along(&path[1..], &from[1..]))
        }
    }
}

/// Whether a Rust import of `path` loads `from`. `path` is the whole
/// path the import names, `module::member`, with the module as
/// [`lanternfish_nav::imports::rust_path`] reads its range; `from` is
/// without a leading `::`. Neither is empty, and neither has an `r#`.
///
/// Yes: the path is `from` or continues it (`a::b` is imported by
/// `use a::b;`, `use a::b::C;`, `use a::b::{C};` and `use a::b::*;`).
/// Maybe: `from` continues the path (`use a::b;` and `use a::b::*;` for
/// `a::b::c`), or [`rust_other_spelling`].
fn rust_loads(path: &[u8], from: &[u8]) -> Loads {
    Loads::of(
        rust_within(path, from),
        rust_within(from, path) || rust_other_spelling(path, from),
    )
}

/// `path` without the `r#` of its raw identifiers.
fn rust_plain(path: &[u8]) -> Vec<u8> {
    rust_names(path).join(&b"::"[..])
}

/// The label of a Rust file whose table `t` lists its imports; `from` is
/// [`rust_plain`] and without a leading `::`. `crate_at` says whether the
/// file's place names the crate of `from`.
fn rust_import_label(
    t: &lanternfish_nav::ImportTable,
    content: &[u8],
    from: &[u8],
    crate_at: bool,
) -> ImportLabel {
    use lanternfish_nav::imports::{MAX_RUST_MODULE_BYTES, rust_path};
    if from.is_empty() {
        return ImportLabel::Unknown;
    }
    let mut unsure = t.status != ImportStatus::Complete;
    let mut path = Vec::new();
    // A group's module ranges overlap: a table is written with at most
    // this many bytes of them, and no more are read back.
    let mut budget = MAX_RUST_MODULE_BYTES;
    for i in &t.items {
        // A range outside this content, or one that does not spell a
        // path: the record is not this file's.
        let read = i.module.get(content).is_some_and(|module| {
            budget.checked_sub(module.len()).is_some_and(|left| {
                budget = left;
                rust_path(module, &mut path)
            })
        });
        if !read {
            return ImportLabel::Unknown;
        }
        let mut whole = rust_plain(&path);
        if let Some(m) = i.member {
            let Some(m) = m.get(content) else {
                return ImportLabel::Unknown;
            };
            // A module passes on names of the modules inside it
            // (`use a::B;` for `a::b`, which holds `B`). `use crate::B;`
            // says so of every module of the crate: only where the
            // file's place names it.
            // A module of the standard library passes on no name of
            // another (`use std::fmt;` for `std::fs`).
            let m = m.strip_prefix(b"r#").unwrap_or(m);
            unsure |= (whole != b"crate" || crate_at)
                && !(rust_std(&whole) && rust_std_module(m) && rust_std(rust_names(from)[0]))
                && rust_loads(&whole, from) != Loads::No;
            whole.extend_from_slice(b"::");
            whole.extend_from_slice(m);
        }
        match rust_loads(&whole, from) {
            Loads::Yes => return ImportLabel::Imported,
            Loads::Maybe => unsure = true,
            Loads::No => {}
        }
    }
    if unsure {
        ImportLabel::Unknown
    } else {
        ImportLabel::NotImported
    }
}

/// Whether the bytes of a Rust file write a path to `from` that is no
/// import: `std::fs::read()` and `crate::codec::f()` need none. One pass
/// over the file's paths (names joined by `::`, blanks between), those in
/// comments and strings included: a hit too many costs a reader one row.
///
/// A path names `from` when it holds `from`'s names as a run, or after
/// `crate`, `self`, `super` or nothing continues at an end of it.
/// A path that starts with a name an import of the file binds (`bound`)
/// is that import's, which the table has already answered for.
fn rust_writes(content: &[u8], from: &[u8], bound: &dyn Fn(&[u8]) -> bool) -> bool {
    let want = rust_names(from);
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    let blanks = |mut i: usize| {
        while content.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        i
    };
    let same = |a: &[u8], b: &[u8]| a == b || (rust_std(a) && rust_std(b));
    let mut path: Vec<&[u8]> = Vec::new();
    let mut i = 0;
    while i < content.len() {
        if !word(content[i]) {
            i += 1;
            continue;
        }
        // A path, from its first name on. One that continues something
        // that is no name (`<T>::a`) starts with a name nobody binds.
        path.clear();
        loop {
            let start = i;
            while i < content.len() && word(content[i]) {
                i += 1;
            }
            // `r#name` is `name`.
            if &content[start..i] == b"r"
                && content.get(i) == Some(&b'#')
                && content.get(i + 1).is_some_and(|b| word(*b))
            {
                i += 1;
                continue;
            }
            path.push(&content[start..i]);
            let sep = blanks(i);
            let next = blanks(sep + 2);
            let raw = content[next.min(content.len())..].starts_with(b"r#");
            if content[sep.min(content.len())..].starts_with(b"::")
                && (raw || content.get(next).is_some_and(|b| word(*b)))
            {
                i = next;
            } else {
                break;
            }
        }
        // The whole name of the module, with more after it when it is one
        // name alone: `serde::to_string`, not the word `serde`.
        let whole = path.windows(want.len()).enumerate().any(|(at, w)| {
            same(w[0], want[0]) && w[1..] == want[1..] && (want.len() > 1 || at + 1 < path.len())
        });
        if whole {
            return true;
        }
        let (first, rest) = (path[0], &path[1..]);
        let end_of = |p: &[&[u8]], more: bool| {
            (1..want.len())
                .any(|k| p.starts_with(&want[k..]) && p.len() >= want.len() - k + usize::from(more))
        };
        let other = match first {
            b"crate" => want.len() > 1 && rest.starts_with(&want[1..]),
            b"self" | b"super" => {
                let up = rest.iter().take_while(|n| **n == b"super").count();
                end_of(&rest[up..], false)
            }
            _ => {
                (end_of(&path, true) && !bound(first))
                    || (want[0] == b"crate" && want.len() > 1 && rest.starts_with(&want[1..]))
            }
        };
        if other {
            return true;
        }
    }
    false
}

/// Whether `content` spells the dotted name `parts` on whole names, with
/// blanks (and line continuations) around the dots or none.
fn dotted_in(content: &[u8], parts: &[&[u8]]) -> bool {
    let word = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
    let blanks = |mut i: usize| {
        while content
            .get(i)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'\\')
        {
            i += 1;
        }
        i
    };
    let Some((first, rest)) = parts.split_first() else {
        return false;
    };
    memchr::memmem::find_iter(content, first).any(|s| {
        if s > 0 && word(content.get(s - 1)) {
            return false;
        }
        let mut at = s + first.len();
        for p in rest {
            at = blanks(at);
            if content.get(at) != Some(&b'.') {
                return false;
            }
            at = blanks(at + 1);
            if !content[at..].starts_with(p) {
                return false;
            }
            at += p.len();
        }
        !word(content.get(at))
    })
}

/// Whether a `package` clause of the Java file `content` names a package
/// that `from` is or is inside: the file's own package needs no import.
/// The language allows blanks around the dots (`package a . b ;`); a
/// comment there is not read, and counts as the package.
fn java_package_of(content: &[u8], from: &[u8]) -> bool {
    let word = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
    memchr::memmem::find_iter(content, b"package").any(|s| {
        let mut rest = &content[s + b"package".len()..];
        if word(rest.first()) {
            return false;
        }
        // Along `from`, one name at a time: it ends at the first that
        // differs.
        for part in from.split(|b| *b == b'.') {
            rest = rest.trim_ascii_start();
            if rest.starts_with(b"/") {
                return matches!(rest.get(1), Some(b'/' | b'*'));
            }
            match rest.strip_prefix(part) {
                Some(after) if !word(after.first()) => rest = after.trim_ascii_start(),
                _ => return false,
            }
            match rest.split_first() {
                Some((b';', _)) => return true,
                Some((b'.', after)) => rest = after,
                Some((b'/', after)) => return matches!(after.first(), Some(b'/' | b'*')),
                _ => return false,
            }
        }
        false
    })
}

/// Whether the file `content` writes the module `from` out without
/// importing it, as `grammar`'s language writes a path: the dotted name in
/// Java and Python, a path in Rust ([`rust_writes`]), the specifier in
/// quotes in JavaScript and TypeScript (`declare module "m"`,
/// `jest.mock("m")`). The bytes alone are looked at: a comment or a string
/// counts too.
fn writes_out(
    grammar: Grammar,
    t: &lanternfish_nav::ImportTable,
    content: &[u8],
    from: &[u8],
) -> bool {
    match grammar {
        Grammar::Java | Grammar::Python => {
            let parts: Vec<&[u8]> = from.split(|b| *b == b'.').collect();
            if parts.iter().any(|p| p.is_empty()) {
                return false;
            }
            if grammar == Grammar::Java {
                // A class of the unnamed package is one name.
                return dotted_in(content, &parts) || java_package_of(content, from);
            }
            if parts.len() > 1 {
                return dotted_in(content, &parts);
            }
            // `mock.patch("requests.get")` loads its module; the bare name
            // without an import is another thing.
            memchr::memmem::find_iter(content, from).any(|s| {
                s > 0
                    && matches!(content[s - 1], b'"' | b'\'')
                    && content.get(s + from.len()) == Some(&b'.')
            })
        }
        Grammar::JavaScript | Grammar::TypeScript | Grammar::Tsx => {
            let from = from.strip_prefix(b"node:").unwrap_or(from);
            memchr::memmem::find_iter(content, from).any(|s| {
                let before = &content[..s];
                let before = before.strip_suffix(b"node:").unwrap_or(before);
                matches!(before.last(), Some(b'"' | b'\'' | b'`'))
                    && matches!(
                        content.get(s + from.len()),
                        Some(b'"' | b'\'' | b'`' | b'/')
                    )
            })
        }
        Grammar::Rust => {
            let bound: std::collections::HashSet<&[u8]> = t
                .items
                .iter()
                .filter_map(|i| match i.local {
                    lanternfish_nav::Local::Named(s) => s.get(content),
                    _ => None,
                })
                .map(|n| n.strip_prefix(b"r#").unwrap_or(n))
                .collect();
            rust_writes(content, from, &|n| bound.contains(n))
        }
        Grammar::Go | Grammar::C | Grammar::Cpp => false,
    }
}

/// Whether a file may use `from` with no import of it at all: the
/// language brings it into every file, or `from` is relative and names
/// nothing on its own.
fn needs_no_import(grammar: Grammar, from: &[u8]) -> bool {
    match grammar {
        Grammar::Java => from == b"java.lang" || inside(from, b"java.lang", b'.'),
        Grammar::Python => {
            matches!(from, b"builtins" | b"__builtin__" | b"__builtins__")
                || inside(from, b"builtins", b'.')
                || relative(grammar, from)
        }
        Grammar::JavaScript | Grammar::TypeScript | Grammar::Tsx => relative(grammar, from),
        Grammar::Go => from == b"builtin",
        Grammar::Rust => {
            let names = rust_names(from);
            matches!(names[0], b"self" | b"super")
                || (rust_std(names[0])
                    && names.get(1).is_none_or(|n| {
                        // The modules the prelude takes its names from.
                        matches!(
                            *n,
                            b"borrow"
                                | b"boxed"
                                | b"clone"
                                | b"cmp"
                                | b"convert"
                                | b"default"
                                | b"fmt"
                                | b"future"
                                | b"hash"
                                | b"iter"
                                | b"macros"
                                | b"marker"
                                | b"mem"
                                | b"ops"
                                | b"option"
                                | b"prelude"
                                | b"primitive"
                                | b"result"
                                | b"string"
                                | b"vec"
                        )
                    }))
        }
        Grammar::C | Grammar::Cpp => false,
    }
}

/// The parts of a file's place and of a module, as [`place_of`] compares
/// them.
struct Parts<'a> {
    module: Vec<&'a str>,
    /// `repo/dir`, and the file's own name where a file is a module.
    place: Vec<&'a str>,
    /// How many of `place` are the repository id's.
    repo: usize,
    grammar: Grammar,
}

impl<'a> Parts<'a> {
    fn new(grammar: Grammar, repo: &'a str, path: &'a str, from: &'a str) -> Parts<'a> {
        let sep = match grammar {
            Grammar::Java | Grammar::Python => ".",
            Grammar::Rust => "::",
            _ => "/",
        };
        let module = from
            .split(sep)
            .filter(|p| !p.is_empty())
            .map(|p| p.strip_prefix("r#").unwrap_or(p))
            .collect();
        let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
        // Cargo's own layout: `src` is no module.
        let named = |p: &&str| !p.is_empty() && !(grammar == Grammar::Rust && *p == "src");
        let mut place: Vec<&str> = repo.split('/').filter(named).collect();
        let repo = place.len();
        place.extend(dir.split('/').filter(named));
        if matches!(grammar, Grammar::Python | Grammar::Rust) {
            let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
            if !matches!(stem, "__init__" | "mod" | "lib" | "main") {
                place.push(stem);
            }
        }
        Parts {
            module,
            place,
            repo,
            grammar,
        }
    }

    /// One part is the other; a crate `a-b` is `a_b` in a path.
    fn same(&self, a: &str, b: &str) -> bool {
        a == b
            || (self.grammar == Grammar::Rust
                && a.len() == b.len()
                && a.bytes()
                    .zip(b.bytes())
                    .all(|(x, y)| x == y || (matches!(x, b'-' | b'_') && matches!(y, b'-' | b'_'))))
    }

    fn run(&self, a: &[&str], b: &[&str]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| self.same(x, y))
    }

    /// The place names the first part of the module, a Rust crate.
    fn names_crate(&self) -> bool {
        self.module
            .first()
            .is_some_and(|c| self.place.iter().any(|p| self.same(p, c)))
    }
}

/// What a file's place says of a module: a file of a package uses the
/// package's names with no import, so "no import names it" says nothing
/// there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Two names agree: a file of the module.
    In,
    /// Too little for that, too much to rule it out.
    May,
    Elsewhere,
}

/// Whether a file is, by its place, inside the module `from`.
///
/// The module's parts (split on `/`, on `.` for Java and Python, on `::`
/// for Rust) are compared, from the end, with the parts of `repo/dir` (for
/// Rust without `src`, and with `-` as `_`), plus the file's own name
/// without its extension where a file is a module (Python, Rust; not
/// `__init__`, `mod`, `lib` or `main`). It is [`Place::In`] when the last
/// two parts agree. One part that agrees is a name that many directories
/// have (`email`, `log`): for a module of one part that is
/// [`Place::May`]. In the dotted languages `from` may also name a member of
/// the module (a class, a function), so it is tried without its last part
/// too. Go has rules of its own ([`go_place`]).
///
/// Names only, and only the row's own: nothing is read or resolved. It
/// can be wrong both ways (a vendored copy, a module whose directory is
/// named otherwise), which is why the answer is a label of its own.
fn place_of(p: &Parts<'_>) -> Place {
    if p.grammar == Grammar::Go {
        return go_place(p);
    }
    let agrees = |module: &[&str]| {
        let need = module.len().min(2);
        let ends = need > 0
            && p.place.len() >= need
            && p.run(
                &module[module.len() - need..],
                &p.place[p.place.len() - need..],
            );
        match (ends, need) {
            (true, 2) => Place::In,
            (true, _) => Place::May,
            _ => Place::Elsewhere,
        }
    };
    let member_form = matches!(p.grammar, Grammar::Java | Grammar::Python | Grammar::Rust);
    let whole = agrees(&p.module);
    if whole == Place::Elsewhere && member_form && p.module.len() > 1 {
        return agrees(&p.module[..p.module.len() - 1]);
    }
    whole
}

/// `v1`, `v2`: a part of a Go import path that is a major version, or a
/// package directory of that name (`k8s.io/api/core/v1`).
fn go_version(p: &str) -> bool {
    p.len() > 1 && p.starts_with('v') && p[1..].bytes().all(|b| b.is_ascii_digit())
}

/// [`place_of`] for Go, where a directory is a package and the import path
/// is the module's path and the directory in it.
///
/// A version part is compared like any other, and passed over where the
/// place lacks it: the files of `example.com/m/v2` are at the module's root
/// or in its `v2`. It never counts as one of the two names that agree
/// (every `core/v1` would be every other). Passed over, it makes a guess of
/// what is said where no such module path exists (`v0`, `v1`), or where the
/// last part names a directory more likely than a version (`core/v2` for a
/// file in `core`).
///
/// The module's path need not be the repository's (`k8s.io/api` in
/// `kubernetes/api`), so a file whose whole directory in the repository ends
/// the import path may be of the package, as may one at the root of a
/// repository whose own name does.
fn go_place(p: &Parts<'_>) -> Place {
    let dir = p.place.len() - p.repo;
    let (mut i, mut j) = (p.module.len(), p.place.len());
    let (mut names, mut sure) = (0, true);
    while i > 0 {
        let part = p.module[i - 1];
        // `gopkg.in/yaml.v3`: the version is in the name.
        let bare = part
            .rsplit_once('.')
            .map_or(part, |(n, v)| if go_version(v) { n } else { part });
        if j > 0 && (p.place[j - 1] == part || p.place[j - 1] == bare) {
            j -= 1;
            names += usize::from(!go_version(part));
        } else if go_version(part) {
            sure &= !matches!(part, "v0" | "v1") && (i < p.module.len() || dir == 0);
        } else {
            break;
        }
        i -= 1;
    }
    let agreed = p.place.len() - j;
    if names >= 2 && sure {
        Place::In
    } else if names >= 2 || agreed >= dir.max(1) || (p.module.len() == 1 && names == 1) {
        Place::May
    } else {
        Place::Elsewhere
    }
}

/// Whether a file that is not [`Place::In`] may still be of the module by
/// its place, in a language whose packages pass on names of the files
/// under them:
///
/// - Python, Rust, JavaScript and TypeScript: a directory of the place is
///   the module (`json/decoder.py` for `json`), by its last two parts or
///   its only one; a `from` of three parts or more is tried without its
///   last too, as a member. A scoped package is found by its own name
///   (`packages/ui` for `@acme/ui`);
/// - Rust: a part of the place is the module's own name. A crate's
///   directory need not be named as the crate.
fn may_be_in_module(p: &Parts<'_>) -> bool {
    let under = |module: &[&str]| {
        let tail = &module[module.len() - module.len().min(2)..];
        !tail.is_empty() && p.place.windows(tail.len()).any(|w| p.run(w, tail))
    };
    let named = |part: Option<&&str>| part.is_some_and(|m| p.place.iter().any(|x| p.same(x, m)));
    let n = p.module.len();
    match p.grammar {
        Grammar::Python => under(&p.module) || (n > 2 && under(&p.module[..n - 1])),
        Grammar::Rust => named(p.module.last()) || (n > 2 && named(p.module.get(n - 2))),
        Grammar::JavaScript | Grammar::TypeScript | Grammar::Tsx => match p.module.first() {
            Some(scope) if scope.starts_with('@') => named(p.module.get(1)),
            _ => under(&p.module),
        },
        Grammar::Go | Grammar::Java | Grammar::C | Grammar::Cpp => false,
    }
}

/// The label of a file with nav source `src` and content `content` at
/// `place` (its repository id and path).
///
/// First its imports ([`table_label`]). Where every one of them was read
/// and none may load `from`, the file's place and its text are looked at:
/// `not_imported` is what is left when neither names the module.
fn import_label(
    src: &Source,
    grammar: Option<Grammar>,
    content: &[u8],
    place: (&str, &str),
    from: &str,
) -> ImportLabel {
    let (Source::Parsed(rec), Some(grammar)) = (src, grammar) else {
        return ImportLabel::Unknown;
    };
    // A leading `::` is not part of a Rust path, here or in the file, and
    // a raw identifier is its name.
    let plain;
    let named = if grammar == Grammar::Rust {
        plain = rust_plain(from.strip_prefix("::").unwrap_or(from).as_bytes());
        plain.as_slice()
    } else {
        from.as_bytes()
    };
    let parts = Parts::new(grammar, place.0, place.1, from);
    let at = place_of(&parts);
    match table_label(&rec.imports, grammar, content, place, &parts, named) {
        ImportLabel::NotImported if at == Place::In => ImportLabel::InModule,
        ImportLabel::NotImported
            if at == Place::May
                || needs_no_import(grammar, named)
                || may_be_in_module(&parts)
                || writes_out(grammar, &rec.imports, content, named) =>
        {
            ImportLabel::Unknown
        }
        l => l,
    }
}

/// What the import table `t` alone says: `not_imported` only when every
/// import was read, none loads `from`, none may, and none is relative
/// with an unknown target.
fn table_label(
    t: &lanternfish_nav::ImportTable,
    grammar: Grammar,
    content: &[u8],
    place: (&str, &str),
    parts: &Parts<'_>,
    from: &[u8],
) -> ImportLabel {
    if !matches!(t.status, ImportStatus::Complete | ImportStatus::Dynamic) {
        return ImportLabel::Unknown;
    }
    if grammar == Grammar::Rust {
        return rust_import_label(t, content, from, parts.names_crate());
    }
    let c_family = matches!(grammar, Grammar::C | Grammar::Cpp);
    let mut unsure = t.status != ImportStatus::Complete;
    for i in &t.items {
        // A range outside this content: the record is not this file's.
        let Some(module) = i.module.get(content) else {
            return ImportLabel::Unknown;
        };
        let member = match i.member {
            Some(m) => match m.get(content) {
                Some(m) => Some(m),
                None => return ImportLabel::Unknown,
            },
            None => None,
        };
        let wildcard = matches!(i.local, lanternfish_nav::Local::Wildcard);
        let mut says = loads(grammar, module, member, wildcard, from);
        if says != Loads::Yes && relative(grammar, module) {
            // Relative and not the same spelling: it may still be `from`.
            says = if grammar == Grammar::Python {
                python_relative(module, member, wildcard, place, from)
            } else {
                Loads::Maybe
            };
        }
        match says {
            Loads::Yes => return ImportLabel::Imported,
            Loads::Maybe => unsure = true,
            Loads::No => unsure |= c_family && c_may_be(module, from),
        }
    }
    if unsure {
        ImportLabel::Unknown
    } else {
        ImportLabel::NotImported
    }
}

/// Which tool: the order of the roles (§7.2 step 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavTool {
    /// `lf_nav_definitions`.
    Definitions,
    /// `lf_nav_references`.
    References,
}

impl NavTool {
    /// The tool of a name.
    pub fn of(tool: &str) -> Option<NavTool> {
        match tool {
            "lf_nav_definitions" => Some(NavTool::Definitions),
            "lf_nav_references" => Some(NavTool::References),
            _ => None,
        }
    }

    /// `tool_order` in the response.
    pub const fn order_name(self) -> &'static str {
        match self {
            NavTool::Definitions => "definitions",
            NavTool::References => "references",
        }
    }

    /// The rank of `role` in this tool's order. `unparsed` is second in
    /// both: it may hide either.
    pub const fn rank(self, role: Role) -> u8 {
        match (self, role) {
            (NavTool::Definitions, Role::Definition) => 0,
            (NavTool::Definitions, Role::Unparsed) => 1,
            (NavTool::Definitions, Role::Code) => 2,
            (NavTool::Definitions, Role::String) => 3,
            (NavTool::Definitions, Role::Comment) => 4,
            (NavTool::References, Role::Code) => 0,
            (NavTool::References, Role::Unparsed) => 1,
            (NavTool::References, Role::String) => 2,
            (NavTool::References, Role::Comment) => 3,
            (NavTool::References, Role::Definition) => 4,
        }
    }
}

/// Arguments of both tools (§7.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NavArgs {
    /// The identifier.
    pub symbol: String,
    /// `scope: "repo"` (default when given) and the graph scopes.
    #[serde(default)]
    pub repo: Option<String>,
    /// The ref of `scope: "repo"`.
    #[serde(default, rename = "ref")]
    pub ref_name: Option<String>,
    /// Where to look.
    #[serde(default)]
    pub scope: Option<NavScope>,
    /// `scope: "scope"` repos.
    #[serde(default)]
    pub repos: Option<Vec<String>>,
    /// `scope: "scope"` refs.
    #[serde(default)]
    pub refs: Option<Vec<String>>,
    /// A path glob (every scope).
    #[serde(default)]
    pub path: Option<String>,
    /// Keep only these roles (counts still cover every row).
    #[serde(default)]
    pub roles: Option<Vec<Role>>,
    /// Rows returned.
    #[serde(default)]
    pub limit: Option<usize>,
    /// A snapshot token.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// `concise` or `detailed`.
    #[serde(default)]
    pub response_format: Option<Format>,
    /// `results.cursor` of the previous page (D47 item 3; the default arm
    /// and the web UI only).
    #[serde(default)]
    pub cursor: Option<String>,
    /// A module as an import statement writes it: every row is labelled
    /// by whether its file imports it. The default arm only, as `imports`;
    /// both are last, so that a list of arguments keeps its order.
    #[serde(default)]
    pub from: Option<String>,
    /// Keep only rows with these import labels (needs `from`; counts
    /// still cover every row).
    #[serde(default)]
    pub imports: Option<Vec<ImportLabel>>,
}

/// The arguments of an arm that does not offer `from` and `imports`.
mod unlabelled {
    use super::{Deserialize, Format, NavScope, Role};

    /// [`super::NavArgs`] without the two: here they are unknown fields,
    /// refused in the words of any other. The other fields are the same, in
    /// the same order, and so is the type's name, which serde says when the
    /// arguments are no object (`expected struct NavArgs`; a `rename` does
    /// not change that text).
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)] // parsed for the refusal alone
    pub(super) struct NavArgs {
        symbol: String,
        #[serde(default)]
        repo: Option<String>,
        #[serde(default, rename = "ref")]
        ref_name: Option<String>,
        #[serde(default)]
        scope: Option<NavScope>,
        #[serde(default)]
        repos: Option<Vec<String>>,
        #[serde(default)]
        refs: Option<Vec<String>>,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        roles: Option<Vec<Role>>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        snapshot: Option<String>,
        #[serde(default)]
        response_format: Option<Format>,
        #[serde(default)]
        cursor: Option<String>,
    }
}

/// Refuse the arguments of `lf_nav_definitions` or `lf_nav_references`
/// that an arm without the import labels
/// ([`crate::toolset::Arm::offers_import_labels`]) does not know.
pub(crate) fn refuse_import_labels(args: &Value) -> Result<(), ToolError> {
    parse::<unlabelled::NavArgs>(args).map(drop)
}

/// Arguments after the checks that need no snapshot.
#[derive(Debug, Clone)]
pub struct Checked {
    /// The symbol's bytes.
    pub symbol: String,
    /// The effective scope.
    pub scope: NavScope,
    /// Sorted, deduplicated.
    pub roles: Option<Vec<Role>>,
    /// The module of `from`.
    pub from: Option<String>,
    /// Sorted, deduplicated.
    pub imports: Option<Vec<ImportLabel>>,
    /// Rows returned.
    pub limit: usize,
    /// The literal (and the path filter).
    pub program: Program,
}

fn invalid(d: impl Into<String>) -> ToolError {
    ToolError::new(ErrorCode::InvalidArgument).detail(d)
}

/// Check the arguments (pure: no snapshot, no view). `has_graph`: the
/// server has a dependency graph.
pub fn check(a: &NavArgs, has_graph: bool) -> Result<Checked, ToolError> {
    let sym = &a.symbol;
    if sym.is_empty() {
        return Err(invalid("symbol is empty"));
    }
    if sym.len() > MAX_SYMBOL_BYTES {
        return Err(invalid(format!("symbol is over {MAX_SYMBOL_BYTES} bytes")));
    }
    if sym.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid("symbol has whitespace or a control character")
            .hint("pass one identifier, e.g. parseConfig"));
    }
    check_lists(a.repos.as_deref(), a.refs.as_deref())?;
    let limit = match a.limit {
        None => DEFAULT_LIMIT,
        Some(n) if (1..=MAX_LIMIT).contains(&n) => n,
        Some(_) => return Err(invalid(format!("limit must be 1..={MAX_LIMIT}"))),
    };
    let roles = match &a.roles {
        None => None,
        Some(r) if r.is_empty() => {
            return Err(invalid("roles is empty").hint("omit roles for every role"));
        }
        Some(r) => {
            let mut r = r.clone();
            r.sort();
            r.dedup();
            Some(r)
        }
    };
    if let Some(f) = &a.from {
        if f.is_empty() {
            return Err(invalid("from is empty").hint("omit from for no import labels"));
        }
        if f.len() > MAX_FROM_BYTES {
            return Err(invalid(format!("from is over {MAX_FROM_BYTES} bytes")));
        }
        // `from` is echoed in the text: nothing in it may break a line,
        // turn the text around or show nothing.
        if f.chars()
            .any(|c| c.is_whitespace() || c.is_control() || crate::meta::is_format(c))
        {
            return Err(
                invalid("from has whitespace or a control or format character")
                    .hint("pass the module as the import statement writes it, e.g. encoding/json"),
            );
        }
    }
    let imports = match &a.imports {
        None => None,
        Some(_) if a.from.is_none() => {
            return Err(invalid("imports needs from").hint("name the module with from"));
        }
        Some(l) if l.is_empty() => {
            return Err(invalid("imports is empty").hint("omit imports for every row"));
        }
        Some(l) => {
            let mut l = l.clone();
            l.sort();
            l.dedup();
            Some(l)
        }
    };
    let scope = a.scope.unwrap_or(if a.repo.is_some() {
        NavScope::Repo
    } else {
        NavScope::Scope
    });
    match scope {
        NavScope::Repo => {
            if a.repo.is_none() {
                return Err(invalid("scope repo needs repo"));
            }
            if a.repos.is_some() || a.refs.is_some() {
                return Err(invalid(
                    "repos and refs go with scope \"scope\"; scope \"repo\" takes repo and ref",
                ));
            }
        }
        NavScope::Scope => {
            if a.repo.is_some() || a.ref_name.is_some() {
                return Err(invalid(
                    "repo and ref go with scope \"repo\"; scope \"scope\" takes repos and refs",
                ));
            }
        }
        NavScope::DepsOfRepo | NavScope::Dependents => {
            if !has_graph {
                return Err(invalid(NO_GRAPH));
            }
            if a.repo.is_none() || a.ref_name.is_some() || a.refs.is_some() || a.repos.is_some() {
                return Err(invalid(GRAPH_ARGS));
            }
        }
    }
    let q = lanternfish_core::Query {
        id: "nav".into(),
        class: lanternfish_core::QueryClass::C1,
        pattern: sym.clone(),
        is_regex: false,
        case_sensitive: true,
        filters: Default::default(),
        k: None,
    };
    let mut program = Program::single(q)?;
    if let Some(p) = &a.path {
        program = program.and_filter(FilterGroup::one(Filter::Path(canon::path_glob(p)?)));
    }
    Ok(Checked {
        symbol: sym.clone(),
        scope,
        roles,
        from: a.from.clone(),
        imports,
        limit,
        program,
    })
}

// ------------------------------------------------------------- lexical set

/// An identifier byte of the boundary rule (§3.2, O7).
fn ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Start offsets of every boundary-valid occurrence of `sym` in `content`,
/// ascending, overlapping ones included (§3.2): where the symbol's first
/// (last) byte is an ASCII identifier byte, the byte before (after) must
/// not be one.
pub fn occurrences(content: &[u8], sym: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    if sym.is_empty() || sym.len() > content.len() {
        return out;
    }
    let (first, last) = (sym[0], sym[sym.len() - 1]);
    let finder = memchr::memmem::Finder::new(sym);
    let mut from = 0;
    while let Some(i) = finder.find(&content[from..]) {
        let s = from + i;
        let e = s + sym.len();
        let left = !ident(first) || s == 0 || !ident(content[s - 1]);
        let right = !ident(last) || e == content.len() || !ident(content[e]);
        if left && right {
            out.push(s);
        }
        from = s + 1;
        if from + sym.len() > content.len() {
            break;
        }
    }
    out
}

/// The lexical tier's per-document check: the lines with a boundary-valid
/// occurrence. It sees only a visible document's content.
#[derive(Debug)]
struct Boundary(Vec<u8>);

impl PostVerify for Boundary {
    fn check(&self, content: &[u8]) -> Option<PostMatch> {
        let occ = occurrences(content, &self.0);
        if occ.is_empty() {
            return None;
        }
        let lines: Vec<u64> = locate(content, &occ).into_iter().map(|o| o.line).collect();
        let mut lines = lines;
        lines.dedup();
        Some(PostMatch { lines, score: 0 })
    }
}

/// One occurrence in a document.
#[derive(Debug, Clone)]
struct LexOcc {
    /// 1-based line (contracts §3 line semantics).
    line: u64,
    /// The line's byte range in the content.
    range: Range<usize>,
    /// The occurrence's start offset in the content.
    start: usize,
}

/// The line of each occurrence (`occ` ascending), under
/// [`lanternfish_core::split_lines`].
fn locate(content: &[u8], occ: &[usize]) -> Vec<LexOcc> {
    let mut out = Vec::with_capacity(occ.len());
    let mut it = occ.iter().peekable();
    for (n, l) in lanternfish_core::split_lines(content) {
        let start = l.as_ptr() as usize - content.as_ptr() as usize;
        let end = start + l.len();
        while let Some(&&s) = it.peek() {
            if s < start {
                // Inside a separator: impossible for a symbol without
                // whitespace; skipped rather than misplaced.
                it.next();
                continue;
            }
            if s >= end {
                break;
            }
            out.push(LexOcc {
                line: n,
                range: start..end,
                start: s,
            });
            it.next();
        }
        if it.peek().is_none() {
            break;
        }
    }
    out
}

// ---------------------------------------------------------- classification

/// What applies to a file's occurrences.
#[derive(Debug, Clone)]
enum Source {
    /// The path has no nav grammar.
    NoGrammar,
    /// Nav is unavailable, or the record is missing or invalid.
    Unavailable,
    /// A failure status.
    Failed(&'static str),
    /// A parsed record.
    Parsed(Arc<NavRecord>),
}

/// The role of one occurrence, with its kind or reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Label {
    role: Role,
    kind: Option<&'static str>,
    reason: Option<&'static str>,
}

impl Label {
    fn unparsed(reason: &'static str) -> Label {
        Label {
            role: Role::Unparsed,
            kind: None,
            reason: Some(reason),
        }
    }
}

fn source_of(lookup: NavLookup) -> Source {
    match lookup {
        NavLookup::Record(r) => match r.status.reason() {
            None => Source::Parsed(Arc::new(r)),
            Some(reason) => Source::Failed(reason),
        },
        NavLookup::Unavailable | NavLookup::Missing | NavLookup::Invalid => Source::Unavailable,
    }
}

/// Whether `[s, e)` overlaps a span of a sorted, disjoint list; `at` gives
/// a span's `(start, len)`. A binary search on the record's own list: no
/// copy, so labelling `n` occurrences costs `n log spans`, not `n * spans`
/// (a 1 MiB file of `x;"";` has about 200k spans and 200k occurrences).
fn overlaps<T>(spans: &[T], at: impl Fn(&T) -> (u32, u32), s: usize, e: usize) -> Option<usize> {
    // The last span starting before `e`.
    let i = spans.partition_point(|x| (at(x).0 as usize) < e);
    if i == 0 {
        return None;
    }
    let (st, len) = at(&spans[i - 1]);
    ((st as usize + len as usize) > s).then_some(i - 1)
}

/// The label of the occurrence `[s, s + len)` under `src` (§3.1).
fn label(src: &Source, s: usize, len: usize) -> Label {
    let rec = match src {
        Source::NoGrammar => return Label::unparsed("unsupported_language"),
        Source::Unavailable => return Label::unparsed("nav_unavailable"),
        Source::Failed(r) => return Label::unparsed(r),
        Source::Parsed(r) => r,
    };
    debug_assert_eq!(rec.status, Status::Ok);
    let e = s + len;
    if overlaps(&rec.errors, |x| (x.start, x.len), s, e).is_some() {
        return Label::unparsed("parse_error_region");
    }
    let d = rec.defs.partition_point(|d| (d.start as usize) < s);
    if let Some(def) = rec.defs.get(d)
        && def.start as usize == s
        && def.len as usize == len
    {
        return Label {
            role: Role::Definition,
            kind: Some(def.kind.name()),
            reason: None,
        };
    }
    if let Some(i) = overlaps(&rec.noncode, |x| (x.start, x.len), s, e) {
        return Label {
            role: match rec.noncode[i].class {
                lanternfish_nav::SpanClass::Comment => Role::Comment,
                lanternfish_nav::SpanClass::String => Role::String,
            },
            kind: None,
            reason: None,
        };
    }
    Label {
        role: Role::Code,
        kind: None,
        reason: None,
    }
}

// --------------------------------------------------------------- response

fn is_false(b: &bool) -> bool {
    !*b
}

/// One result row: a lexical occurrence with its labels (§7.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NavRow {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Path.
    pub path: String,
    /// `path` is longer than any path a call can name, and cut there.
    #[serde(skip_serializing_if = "is_false")]
    pub path_cut: bool,
    /// 1-based line.
    pub line: u64,
    /// Byte offset of the occurrence in the raw line.
    pub col_start: u64,
    /// Byte offset just past it.
    pub col_end: u64,
    /// The line (lossy UTF-8), cut at the line byte budget.
    pub line_text: String,
    /// `line_text` was cut.
    #[serde(skip_serializing_if = "is_false")]
    pub line_cut: bool,
    /// `line_text`, as shown, is not the file's own bytes
    /// ([`lanternfish_core::is_lossy`]); absent otherwise.
    #[serde(skip_serializing_if = "is_false")]
    pub text_lossy: bool,
    /// `syntactic` or `search`.
    pub tier: Tier,
    /// The role.
    pub role: Role,
    /// Definition kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    /// Why `unparsed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// The nav grammar of the path, if it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grammar: Option<&'static str>,
    /// With `from`: what the file's imports say about that module.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import: Option<ImportLabel>,
}

/// Exact counts over the uncut, post-ACL set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Counts {
    /// Every row of the lexical set swept.
    pub rows: u64,
    /// Rows passing the `roles` filter.
    pub selected: u64,
    /// Rows in `results`.
    pub returned: u64,
    /// Selected rows on the earlier pages: present on a page reached with
    /// a cursor only (D47 item 3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
    /// Per role (every role listed).
    pub by_role: BTreeMap<&'static str, u64>,
    /// Per tier (both listed).
    pub by_tier: BTreeMap<&'static str, u64>,
    /// With `from`: per import label (every label listed), over every
    /// row, whatever the filters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_import: Option<BTreeMap<&'static str, u64>>,
}

/// Files of the swept set by how they were labelled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Coverage {
    /// Files with at least one row.
    pub files: u64,
    /// Files labelled from a parse.
    pub files_syntactic: u64,
    /// Files labelled from the sweep alone, by reason.
    pub files_search: BTreeMap<&'static str, u64>,
}

/// `results` of both tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NavResults {
    /// The symbol asked.
    pub symbol: String,
    /// `definitions` or `references`.
    pub tool_order: &'static str,
    /// The explicit `roles` filter, echoed.
    pub roles_filter: Option<Vec<Role>>,
    /// The module asked with `from`, echoed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The explicit `imports` filter, echoed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imports_filter: Option<Vec<ImportLabel>>,
    /// The tiers that ran.
    pub tiers_ran: Vec<Tier>,
    /// `available` or `unavailable` (generation-wide, §6.5).
    pub nav: &'static str,
    /// The rows.
    pub results: Vec<NavRow>,
    /// Exact counts.
    pub counts: Counts,
    /// File coverage.
    pub coverage: Coverage,
    /// Graph scopes: dependency edges that named no visible repo.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_notes: Option<BTreeMap<&'static str, u64>>,
    /// Pass as `cursor` for the next page; absent on the last page and
    /// where cursors are not offered (D47 item 3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

// ----------------------------------------------------------------- cursors

/// Bytes kept free for `results.cursor` in a page that may carry one:
/// `,"cursor":"lfc1.` + 22 characters + `"`, with room to spare.
const CURSOR_RESERVE: usize = 64;

/// A stand-in of a cursor token's exact length, so the caps see the bytes
/// the real token will take.
fn cursor_placeholder() -> String {
    format!("{}{}", crate::lease::CURSOR_PREFIX, "A".repeat(22))
}

/// Where a nav page resumes: the last returned row's order key, as names
/// and numbers only, never internal ids (a lease's pin may move to a
/// renumbered generation, as for `compare_revisions`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Resume {
    rank: u8,
    repo: String,
    #[serde(rename = "ref")]
    ref_name: String,
    path: String,
    line: u64,
    col: u64,
}

/// Where an outline page resumes: the last listed entry's position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct OutlineResume {
    line: u64,
    col: u64,
}

/// One length-prefixed field of a cursor digest.
fn field(h: &mut blake3::Hasher, b: &[u8]) {
    h.update(&(b.len() as u64).to_le_bytes());
    h.update(b);
}

/// An optional field: absent and present differ in the digest.
fn opt_field(h: &mut blake3::Hasher, v: Option<&str>) {
    match v {
        Some(x) => {
            field(h, b"+");
            field(h, x.as_bytes());
        }
        None => field(h, b"-"),
    }
}

fn list_field(h: &mut blake3::Hasher, v: Option<&[String]>) {
    match v {
        Some(xs) => {
            field(h, b"+");
            field(h, &(xs.len() as u64).to_le_bytes());
            for x in xs {
                field(h, x.as_bytes());
            }
        }
        None => field(h, b"-"),
    }
}

/// The nav cursor's argument digest: everything that changes the row list
/// (D47 item 3), as given (`begin_cursor` needs it before any
/// resolution), with the effective scope and the sorted roles. `limit`,
/// `snapshot` and `response_format` may change between pages. The tool is
/// bound by the cursor table itself.
fn cursor_digest(a: &NavArgs, c: &Checked) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish-nav-cursor-v1");
    field(&mut h, a.symbol.as_bytes());
    opt_field(&mut h, a.repo.as_deref());
    opt_field(&mut h, a.ref_name.as_deref());
    let scope: &[u8] = match c.scope {
        NavScope::Repo => b"repo",
        NavScope::DepsOfRepo => b"deps_of_repo",
        NavScope::Dependents => b"dependents",
        NavScope::Scope => b"scope",
    };
    field(&mut h, scope);
    list_field(&mut h, a.repos.as_deref());
    list_field(&mut h, a.refs.as_deref());
    opt_field(&mut h, a.path.as_deref());
    let roles: Option<Vec<String>> = c
        .roles
        .as_ref()
        .map(|r| r.iter().map(|x| x.name().to_string()).collect());
    list_field(&mut h, roles.as_deref());
    // Appended only when given: a call without `from` keeps its digest.
    if let Some(f) = &c.from {
        field(&mut h, b"from");
        field(&mut h, f.as_bytes());
        let imports: Option<Vec<String>> = c
            .imports
            .as_ref()
            .map(|l| l.iter().map(|x| x.name().to_string()).collect());
        list_field(&mut h, imports.as_deref());
    }
    *h.finalize().as_bytes()
}

/// The outline cursor's digest: `repo`, `ref` and `path` as given.
fn outline_digest(a: &OutlineArgs) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish-outline-cursor-v1");
    field(&mut h, a.repo.as_bytes());
    opt_field(&mut h, a.ref_name.as_deref());
    field(&mut h, a.path.as_bytes());
    *h.finalize().as_bytes()
}

/// The refusal of `cursor` where it is not offered (an evaluation arm's
/// agent transport): fixed text.
pub const NO_CURSOR: &str = "cursor is not offered on this server's tool set";

/// The truncation hint of a page that has a cursor.
pub const MORE_ROWS_CURSOR_HINT: &str = "more rows: pass results.cursor as cursor for the next \
     page, or raise limit (at most 200), filter roles, or narrow path, repos or refs";

// ---------------------------------------------------------------- outline

/// The outline tool's name (web-ui.md §16.3). In
/// [`crate::tools::UI_TOOLS`] when nav is on, and since D47 item 1 in the
/// default arm's `tools/list` when nav is on (after the other two nav
/// tools); no evaluation arm lists it.
pub const OUTLINE: &str = "lf_nav_outline";

/// Most outline entries [T].
pub const MAX_OUTLINE: usize = 500;

/// `lf_nav_outline` arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutlineArgs {
    /// Repo id.
    pub repo: String,
    /// Ref (absent: the default branch).
    #[serde(default, rename = "ref")]
    pub ref_name: Option<String>,
    /// The file.
    pub path: String,
    /// A snapshot token.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// `concise` or `detailed` (the text rendering only).
    #[serde(default)]
    pub response_format: Option<Format>,
    /// `results.cursor` of the previous page (D47 item 3).
    #[serde(default)]
    pub cursor: Option<String>,
}

/// One syntactic definition of the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutlineEntry {
    /// The defined name (the file's bytes, lossy UTF-8).
    pub name: String,
    /// Definition kind.
    pub kind: &'static str,
    /// 1-based line.
    pub line: u64,
    /// Byte offset of the name in the raw line.
    pub col_start: u64,
    /// Byte offset just past it.
    pub col_end: u64,
    /// `name` is not the file's bytes: cut at the line budget, or not
    /// valid UTF-8. A UI must not search for it as given.
    #[serde(skip_serializing_if = "is_false")]
    pub name_cut: bool,
}

/// `results` of `lf_nav_outline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutlineResults {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Path.
    pub path: String,
    /// The ref's pinned commit.
    pub indexed_commit: String,
    /// `available` or `unavailable` (generation-wide, §6.5).
    pub nav: &'static str,
    /// The path's nav grammar, if it has one.
    pub grammar: Option<&'static str>,
    /// `parsed`, or why there is no outline: `not_indexed` (a path-only
    /// file, a directory, a symlink), `unsupported_language`, `nav_unavailable`, or a parse
    /// failure reason (`too_large`, `timeout`, …).
    pub status: &'static str,
    /// Definitions in parse-error regions, not listed (they read as
    /// `unparsed: parse_error_region` in the other nav tools).
    pub in_error_regions: u64,
    /// The parse found errors: definitions inside the broken regions may
    /// be missing from `symbols` and from `in_error_regions` alike.
    pub parse_errors: bool,
    /// Definitions in line order.
    pub symbols: Vec<OutlineEntry>,
    /// Every listable definition, `symbols` or not.
    pub total: u64,
    /// Listable definitions on the earlier pages: present on a page
    /// reached with a cursor only (D47 item 3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
    /// Pass as `cursor` for the next page; absent on the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// Run `lf_nav_outline`: the syntactic definitions of one file the
/// principal can read, from that file's own nav record (a function of its
/// bytes and its path's grammar, §8.1). Repo, ref and path resolve as
/// `read_file`'s do, so hidden and nonexistent answer alike. `paging`:
/// cursors are offered (the default arm and the web UI, D47 item 3).
pub fn outline(
    core: &Core,
    p: &Principal,
    args: &Value,
    paging: bool,
) -> Result<Envelope<OutlineResults>, ToolError> {
    let a: OutlineArgs = parse(args)?;
    let path = canon::path(&a.path)?;
    let digest = outline_digest(&a);
    let (ctx, resume) = match &a.cursor {
        Some(_) if !paging => return Err(invalid(NO_CURSOR)),
        Some(cur) => {
            let (ctx, r) = core.begin_cursor(p, cur, OUTLINE, &digest, a.snapshot.as_deref())?;
            let r: OutlineResume = serde_json::from_str(&r).map_err(|_| ToolError::internal())?;
            (ctx, Some(r))
        }
        None => (core.begin(p, a.snapshot.as_deref())?, None),
    };
    let r = ctx.resolve_repo(&a.repo)?;
    let rf = ctx.resolve_ref(&r, a.ref_name.as_deref().unwrap_or("HEAD"))?;
    let (repo, rname) = ctx.ref_name(&rf);
    if ctx.item(&rf, path)?.is_none() {
        return Err(ToolError::new(ErrorCode::UnknownPath)
            .detail(format!("no file {path:?} at {repo}@{rname}"))
            .hint("glob or list_tree show the paths of this ref"));
    }
    let available = ctx.nav_available();
    let grammar = grammar_of(path);
    let mut out = OutlineResults {
        repo: repo.to_string(),
        ref_name: rname.to_string(),
        path: path.to_string(),
        indexed_commit: ctx.indexed_commit(&rf).to_string(),
        nav: if available {
            "available"
        } else {
            "unavailable"
        },
        grammar: grammar.map(Grammar::name),
        status: "parsed",
        in_error_regions: 0,
        parse_errors: false,
        symbols: Vec::new(),
        total: 0,
        before: None,
        cursor: None,
    };
    let doc = ctx.file_doc(&rf, path)?;
    let src = match (doc, grammar) {
        (None, _) => {
            out.status = "not_indexed";
            None
        }
        // Unavailable is generation-wide (§6.5), whatever the grammar.
        (Some(_), _) if !available => {
            out.status = "nav_unavailable";
            None
        }
        (Some(_), None) => {
            out.status = "unsupported_language";
            None
        }
        (Some(d), Some(g)) => match source_of(ctx.nav(d, g)) {
            Source::Parsed(rec) => Some((d, rec)),
            Source::Failed(reason) => {
                out.status = reason;
                None
            }
            Source::Unavailable | Source::NoGrammar => {
                out.status = "nav_unavailable";
                None
            }
        },
    };
    let mut cap_hit = false;
    let mut before = 0u64;
    let reserve = if paging { CURSOR_RESERVE } else { 0 };
    if let Some((doc, rec)) = src {
        out.parse_errors = rec.has_errors;
        let content = ctx.doc_content(doc)?;
        let b = ctx.budgets();
        // Line starts, for line numbers and columns.
        let starts: Vec<usize> = std::iter::once(0)
            .chain(memchr::memchr_iter(b'\n', content).map(|i| i + 1))
            .collect();
        let src = Source::Parsed(rec.clone());
        let mut used = 0usize;
        for d in &rec.defs {
            let (s, len) = (d.start as usize, d.len as usize);
            let l = label(&src, s, len);
            if l.role != Role::Definition {
                out.in_error_regions += 1;
                continue;
            }
            out.total += 1;
            let li = starts.partition_point(|x| *x <= s) - 1;
            // Entries are in offset order, so in (line, column) order: a
            // page resumes after the cursor's entry.
            let at = (li as u64 + 1, (s - starts[li]) as u64);
            if resume.is_some_and(|r| at <= (r.line, r.col)) {
                before += 1;
                continue;
            }
            if cap_hit {
                continue;
            }
            let raw = content.get(s..s + len).unwrap_or_default();
            let lossy = std::str::from_utf8(raw).is_err();
            let name = String::from_utf8_lossy(raw);
            let (name, was_cut) = cut(&name, b.line_bytes);
            let e = OutlineEntry {
                name,
                kind: d.kind.name(),
                line: li as u64 + 1,
                col_start: (s - starts[li]) as u64,
                col_end: (s + len - starts[li]) as u64,
                name_cut: was_cut || lossy,
            };
            used += serde_json::to_vec(&e).map_or(usize::MAX / 2, |v| v.len()) + 1;
            // A page that may carry a cursor keeps its bytes free, and
            // always holds one entry (progress).
            let over = used + reserve > b.response_bytes && !(paging && out.symbols.is_empty());
            if out.symbols.len() >= MAX_OUTLINE || over {
                cap_hit = true;
                continue;
            }
            out.symbols.push(e);
        }
    }
    if resume.is_some() {
        out.before = Some(before);
    }
    if paging
        && cap_hit
        && let Some(last) = out.symbols.last()
    {
        let r = OutlineResume {
            line: last.line,
            col: last.col_start,
        };
        let r = serde_json::to_string(&r).map_err(|_| ToolError::internal())?;
        out.cursor = Some(core.put_cursor(p, &ctx, OUTLINE, digest, r)?);
    }
    let why = cap_hit.then(|| TruncationReason {
        also: Vec::new(),
        kind: Truncation::Cap,
        hint: Some(if out.cursor.is_some() {
            format!(
                "this page lists {} definitions; pass results.cursor as cursor for the next \
                 page (lf_nav_definitions finds any by name)",
                out.symbols.len()
            )
        } else {
            format!(
                "the outline lists the first {} definitions; lf_nav_definitions finds any by name",
                out.symbols.len()
            )
        }),
    });
    Ok(Envelope::of(&ctx, !cap_hit, why, Vec::new(), out))
}

fn parse<T: DeserializeOwned>(args: &Value) -> Result<T, ToolError> {
    let v = match args {
        Value::Null => json!({}),
        v => v.clone(),
    };
    serde_json::from_value(v).map_err(|e| {
        ToolError::new(ErrorCode::InvalidArgument)
            .detail(e.to_string())
            .hint("see the tool's input schema")
    })
}

/// Graph-scope edges that named no repo, by status.
type Notes = BTreeMap<&'static str, u64>;

/// A resolved graph scope: its notes, and the aggregate `no_dep_graph`
/// shortfall when the graph does not cover every visible ref (D104).
struct GraphScope {
    notes: Notes,
    short: Option<Skipped>,
}

/// The principal's view as `(repo id, full ref name)` pairs (D18), as the
/// deps tools pass it.
fn visible(ctx: &Ctx) -> Visible {
    let mut pairs = std::collections::HashSet::new();
    for repo in ctx.visible_repos() {
        for rf in ctx.visible_refs(&repo) {
            let (r, name) = ctx.ref_name(&rf);
            pairs.insert((r.to_string(), name.to_string()));
        }
    }
    Visible::Refs(pairs)
}

/// The repos of a graph scope (the repo itself first) and the edges that
/// named no repo, counted by status.
fn graph_repos(
    ctx: &Ctx,
    db: &DepsDb,
    id: &str,
    scope: NavScope,
) -> Result<(Vec<String>, Notes), ToolError> {
    let vis = visible(ctx);
    let all = Filters {
        limit: usize::MAX,
        include_nonprimary: true,
        include_transitive: true,
        include_internal: false,
        scopes: Vec::new(),
    };
    let not_in_graph = |e: anyhow::Error| {
        if e.to_string().starts_with("unknown repo") {
            ToolError::new(ErrorCode::UnknownRepo)
                .detail(format!("no dependency graph for {id:?}"))
                .hint("the graph covers the repos of the manifest it was built from")
        } else {
            ToolError::internal()
        }
    };
    let mut repos = vec![id.to_string()];
    let mut notes: BTreeMap<&'static str, u64> = [
        ("deps_ambiguous", 0),
        ("deps_external", 0),
        ("deps_unresolved", 0),
    ]
    .into_iter()
    .collect();
    match scope {
        NavScope::DepsOfRepo => {
            let out = db.with(|c| query::dependencies(c, id, &all, &vis).map_err(not_in_graph))?;
            for e in out.results {
                match (e.resolution.kind.as_str(), e.resolution.repo) {
                    ("cross-repo", Some(r)) => repos.push(r),
                    ("ambiguous", _) => *notes.entry("deps_ambiguous").or_default() += 1,
                    ("external", _) => *notes.entry("deps_external").or_default() += 1,
                    ("unresolved", _) => *notes.entry("deps_unresolved").or_default() += 1,
                    _ => {}
                }
            }
        }
        NavScope::Dependents => {
            let scopes = [
                DepScope::Compile,
                DepScope::Runtime,
                DepScope::Test,
                DepScope::Dev,
                DepScope::Build,
                DepScope::Optional,
                DepScope::Peer,
                DepScope::Provided,
                DepScope::Import,
                DepScope::Other,
                DepScope::BuildPlugin,
            ];
            let out =
                db.with(|c| query::impact(c, id, &scopes, 1, &all, &vis).map_err(not_in_graph))?;
            for r in out.results {
                if r.via_ambiguous {
                    *notes.entry("deps_ambiguous").or_default() += 1;
                } else {
                    repos.push(r.repo);
                }
            }
        }
        NavScope::Repo | NavScope::Scope => return Err(ToolError::internal()),
    }
    // Only repos the principal sees exactly (the graph masks the others
    // already; this keeps an id the view lacks from ever being echoed).
    // Plain membership, not `resolve_repo`: that also records the repo for
    // `index_lag_s` and consults the pending view, so a dropped id (or a
    // pending repo its shorthand suffix matched) would move the lag of a
    // repo this scope never sweeps. `scope_where` records the kept ones.
    // TODO(nav slice 3): `Visible::Refs` holds served refs only, so a
    // visible repo with no served ref yet (synced visibility's pending
    // view) is masked by the graph without a `ref_not_indexed` entry, as in
    // the `lf_deps_*` tools. Unreachable until the daemon serves deps.
    let served: std::collections::HashSet<&str> = ctx
        .visible_repos()
        .iter()
        .map(|h| ctx.repo_name(h))
        .collect();
    repos.retain(|r| served.contains(r.as_str()));
    repos.sort();
    repos.dedup();
    Ok((repos, notes))
}

/// Resolve the scope of a checked call.
fn resolve_scope(
    ctx: &Ctx,
    a: &NavArgs,
    c: &Checked,
    deps: Option<&DepsDb>,
) -> Result<(Scope, Option<GraphScope>), ToolError> {
    match c.scope {
        NavScope::Scope => Ok((
            ctx.scope_where(a.repos.as_deref(), a.refs.as_deref(), &|r| {
                c.program.repo_may_pass(r)
            })?,
            None,
        )),
        NavScope::Repo => {
            let arg = a.repo.as_deref().ok_or_else(ToolError::internal)?;
            let repo = ctx.resolve_repo(arg)?;
            let id = ctx.repo_name(&repo).to_string();
            let refs = match &a.ref_name {
                Some(x) => {
                    let h = ctx.resolve_ref(&repo, x)?;
                    Some(vec![ctx.ref_name(&h).1.to_string()])
                }
                None => None,
            };
            Ok((
                ctx.scope_where(Some(&[id]), refs.as_deref(), &|_| true)?,
                None,
            ))
        }
        NavScope::DepsOfRepo | NavScope::Dependents => {
            let db = deps.ok_or_else(|| invalid(NO_GRAPH))?;
            let arg = a.repo.as_deref().ok_or_else(|| invalid(GRAPH_ARGS))?;
            let repo = ctx.resolve_repo(arg)?;
            let id = ctx.repo_name(&repo).to_string();
            let (repos, notes) = graph_repos(ctx, db, &id, c.scope)?;
            // D104: the graph covers the refs it was built from, as they
            // were then; a visible ref it does not cover may hold an edge
            // that would have put another repo in this scope. Counted over
            // the caller's visible refs only, as the deps tools count them.
            let n = crate::deps::refs_not_in_graph(db, ctx)?;
            let short = (n > 0).then(|| crate::deps::no_dep_graph_skip(n));
            Ok((
                ctx.scope_where(Some(&repos), None, &|_| true)?,
                Some(GraphScope { notes, short }),
            ))
        }
    }
}

fn cut(s: &str, max: usize) -> (String, bool) {
    if s.len() <= max {
        return (s.to_string(), false);
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

/// A labelled occurrence before rendering.
struct Pending {
    rank: u8,
    group: usize,
    line: u64,
    col: usize,
    label: Label,
    import: Option<ImportLabel>,
    doc: DocId,
    range: Range<usize>,
    start: usize,
}

/// Run a nav tool for `p`. `deps`: the server's dependency graph, if any.
/// `paging`: cursors are offered (the default arm and the web UI, D47
/// item 3); elsewhere `cursor` is refused and no answer carries one, so
/// the evaluation arms' answers are as before.
pub fn call(
    core: &Core,
    deps: Option<&DepsDb>,
    p: &Principal,
    tool: &str,
    args: &Value,
    cancel: CancelToken,
    paging: bool,
) -> Result<Value, ToolError> {
    let token = cancel.clone();
    call_with_stop(core, deps, p, tool, args, cancel, paging, &mut || {
        token.check()
    })
}

/// [`call`], with the check made before classifying each group given
/// separately (tests stop the call there deterministically; [`call`] passes
/// the token's own check). `Cancelled` fails the call; `Deadline` (after the
/// first group, which is always classified) ends it with
/// `truncation_reason: budget` and a `budget` entry in `skipped[]` per
/// `(repo, ref)` with unclassified files, as `search_code`'s verify loop
/// does. The occurrence budget (`Budgets::nav_occurrences`, a memory
/// bound) ends it the same way, with [`OCCURRENCES_HINT`]. Only visible
/// groups are classified, so where it stops reveals nothing hidden.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn call_with_stop(
    core: &Core,
    deps: Option<&DepsDb>,
    p: &Principal,
    tool: &str,
    args: &Value,
    cancel: CancelToken,
    paging: bool,
    stop: &mut dyn FnMut() -> Option<Stop>,
) -> Result<Value, ToolError> {
    let which = NavTool::of(tool).ok_or_else(|| {
        ToolError::new(ErrorCode::UnknownTool).detail(format!("no tool {tool:?}"))
    })?;
    // The cursor table binds the tool by a static name.
    let tool: &'static str = match which {
        NavTool::Definitions => NAV_TOOL_NAMES[0],
        NavTool::References => NAV_TOOL_NAMES[1],
    };
    let a: NavArgs = parse(args)?;
    let concise = !matches!(a.response_format, Some(Format::Detailed));
    // Every argument check before any lease, as `compare_revisions`.
    let c = check(&a, deps.is_some())?;
    let digest = cursor_digest(&a, &c);
    let (ctx, resume) = match &a.cursor {
        Some(_) if !paging => return Err(invalid(NO_CURSOR)),
        // Unknown, garbage, foreign, evicted and expired cursors are one
        // `snapshot_expired` (lease.rs); another call's live cursor is
        // `invalid_argument`, reachable by its owner only.
        Some(cur) => {
            let (ctx, r) = core.begin_cursor(p, cur, tool, &digest, a.snapshot.as_deref())?;
            let r: Resume = serde_json::from_str(&r).map_err(|_| ToolError::internal())?;
            (ctx, Some(r))
        }
        None => (core.begin(p, a.snapshot.as_deref())?, None),
    };
    let (scope, graph) = resolve_scope(&ctx, &a, &c, deps)?;
    let (notes, graph_short) = match graph {
        Some(g) => (Some(g.notes), g.short),
        None => (None, None),
    };
    let opts = RunOpts {
        k: None,
        class: Class::Batch,
        line_text: false,
        shown: None,
        cancel,
        per_repo_limit: None,
        post: Some(Arc::new(Boundary(c.symbol.as_bytes().to_vec()))),
        rank: None,
    };
    let mut o = ctx.run(&c.program, &scope, &opts)?;
    // The sweep's own truncation: a path-less R107 listing cut (below)
    // leaves no row unclassified and every page reports it again, so it
    // does not stop paging (as in search_code).
    let swept = o.truncation;
    let mut pathless_cut = false;
    let hint = if c.program.has_path_predicate() {
        path_only_skips(
            &ctx,
            &c.program,
            &scope,
            &opts.cancel,
            true,
            opts.post.as_deref(),
            &mut o,
        )?;
        None
    } else if scope.refs().is_empty() {
        None
    } else {
        // R107: as search_code, a file at a non-UTF-8 path whose content
        // holds the symbol (word-bounded, the same post-check) is
        // disclosed.
        pathless_cut = path_only_skips(
            &ctx,
            &c.program,
            &scope,
            &opts.cancel,
            false,
            opts.post.as_deref(),
            &mut o,
        )?;
        stored_path_only_counts(&ctx, &scope, &mut o)
    };

    // TODO(nav slice 3): the operator metrics of design nav §7.6
    // (`lf_nav_records_total`, `lf_nav_missing_records_total`,
    // `lf_nav_available`, worker counters) are not wired; the index-side
    // `missing_records`/`invalid_records` counters and log lines exist.
    // Calls, outcomes and durations of the `lf_nav_*` tools themselves
    // are counted by `crate::tool_metrics` (`lf_tool_*`).
    // Classify every occurrence of every visible group.
    let sym = c.symbol.as_bytes();
    let available = ctx.nav_available();
    let mut occ_memo: HashMap<DocId, Arc<Vec<LexOcc>>> = HashMap::new();
    let mut src_memo: HashMap<(DocId, Option<Grammar>), Source> = HashMap::new();
    let mut pending: Vec<Pending> = Vec::new();
    let mut by_role: BTreeMap<&'static str, u64> =
        Role::ALL.iter().map(|r| (r.name(), 0)).collect();
    let mut by_tier: BTreeMap<&'static str, u64> = [Tier::Syntactic, Tier::Search]
        .iter()
        .map(|t| (t.name(), 0))
        .collect();
    let mut coverage = Coverage {
        files: 0,
        files_syntactic: 0,
        files_search: BTreeMap::new(),
    };
    let mut by_import: Option<BTreeMap<&'static str, u64>> = c
        .from
        .as_ref()
        .map(|_| ImportLabel::ALL.iter().map(|l| (l.name(), 0)).collect());
    let mut stopped_at: Option<(usize, Cut)> = None;
    // Occurrences held (`pending`, and through it every memoized list):
    // bounded by the occurrence budget plus the first file (§18.5).
    let max_held = ctx.budgets().nav_occurrences;
    let mut held = 0u64;
    // Classifying the visible groups is post-ACL work: the call's time
    // budget runs again for it (admission.rs), paused at the end.
    let _clock = ClockRun::start(&opts.cancel, ctx.budgets().wall(opts.class));
    for (gi, g) in o.groups.iter().enumerate() {
        match stop() {
            Some(Stop::Cancelled) => return Err(ToolError::new(ErrorCode::Cancelled)),
            // At least one group is classified, as `compare`'s loop does: a
            // search run that itself hit the deadline still returns rows.
            Some(Stop::Deadline) if gi > 0 => {
                stopped_at = Some((gi, Cut::Deadline));
                break;
            }
            _ => {}
        }
        let doc = ctx.group_doc(g)?;
        let (occs, memo) = match occ_memo.get(&doc) {
            Some(v) => (v.clone(), true),
            None => {
                let content = ctx.doc_content(doc)?;
                (Arc::new(locate(content, &occurrences(content, sym))), false)
            }
        };
        // The occurrence budget, between files: a function of the visible
        // groups classified so far and this one's content.
        if gi > 0 && held.saturating_add(occs.len() as u64) > max_held {
            stopped_at = Some((gi, Cut::Occurrences));
            break;
        }
        held += occs.len() as u64;
        if !memo {
            occ_memo.insert(doc, occs.clone());
        }
        if occs.is_empty() {
            // The PostVerify matched this doc: an empty list is a bug.
            return Err(ToolError::internal());
        }
        let grammar = grammar_of(&g.path);
        let src = src_memo
            .entry((doc, grammar))
            .or_insert_with(|| match grammar {
                // Unavailable is generation-wide and covers every row
                // (§6.5), whatever the path's grammar.
                _ if !available => Source::Unavailable,
                None => Source::NoGrammar,
                Some(gr) => source_of(ctx.nav(doc, gr)),
            })
            .clone();
        // The file's import label: from its own record and content only.
        let import = match &c.from {
            None => None,
            // Per file and place: a relative import is resolved against
            // the path, so the same blob at two paths may differ.
            Some(from) => Some(import_label(
                &src,
                grammar,
                ctx.doc_content(doc)?,
                (ctx.ref_name(&g.rf).0, &g.path),
                from,
            )),
        };
        if let (Some(l), Some(by)) = (import, by_import.as_mut()) {
            *by.entry(l.name()).or_default() += occs.len() as u64;
        }
        let mut file_error_region = false;
        for oc in occs.iter() {
            let l = label(&src, oc.start, sym.len());
            file_error_region |= l.reason == Some("parse_error_region");
            *by_role.entry(l.role.name()).or_default() += 1;
            *by_tier.entry(l.role.tier().name()).or_default() += 1;
            pending.push(Pending {
                rank: which.rank(l.role),
                group: gi,
                line: oc.line,
                col: oc.start - oc.range.start,
                label: l,
                import,
                doc,
                range: oc.range.clone(),
                start: oc.start,
            });
        }
        coverage.files += 1;
        let file_reason = match &src {
            Source::NoGrammar => Some("unsupported_language"),
            Source::Unavailable => Some("nav_unavailable"),
            Source::Failed(r) => Some(*r),
            Source::Parsed(_) if file_error_region => Some("parse_error_region"),
            Source::Parsed(_) => None,
        };
        match file_reason {
            None => coverage.files_syntactic += 1,
            Some(r) => *coverage.files_search.entry(r).or_default() += 1,
        }
    }
    if let Some((gi, cut)) = stopped_at {
        let hint = match cut {
            Cut::Deadline => BUDGET_HINT,
            Cut::Occurrences => OCCURRENCES_HINT,
        };
        // The unclassified files per (repo, ref), merged into any `budget`
        // entry the verify loop already made for that ref.
        let mut per_ref: BTreeMap<(String, String), u64> = BTreeMap::new();
        for g in &o.groups[gi..] {
            let (repo, rf) = ctx.ref_name(&g.rf);
            *per_ref
                .entry((repo.to_string(), rf.to_string()))
                .or_default() += 1;
        }
        for ((repo, rf), n) in per_ref {
            let have = o.skipped.iter_mut().find(|x| {
                x.reason == "budget"
                    && x.scope.repo.as_deref() == Some(repo.as_str())
                    && x.scope.ref_name.as_deref() == Some(rf.as_str())
            });
            match have {
                Some(x) => x.count = x.count.map(|have| have + n),
                None => o.skipped.push(Skipped {
                    count: Some(n),
                    ..Skipped::new(
                        "budget",
                        SkipScope {
                            repo: Some(repo),
                            ref_name: Some(rf),
                        },
                        "scope",
                        hint.to_string(),
                    )
                }),
            }
        }
        o.complete = false;
        o.truncation = Some(Truncation::Budget);
    }
    let total = pending.len() as u64;
    // Groups by `(repo, ref, path)` names: the canonical order the run
    // returns them in (`Generation::ref_rank`, `path_rank`), made explicit
    // because a cursor resumes by names.
    let names = |gi: usize| {
        let g = &o.groups[gi];
        let (repo, rf) = ctx.ref_name(&g.rf);
        (repo, rf, g.path.as_str())
    };
    let mut by_name: Vec<usize> = (0..o.groups.len()).collect();
    by_name.sort_by(|x, y| names(*x).cmp(&names(*y)));
    let mut pos = vec![0usize; o.groups.len()];
    for (i, gi) in by_name.iter().enumerate() {
        pos[*gi] = i;
    }
    debug_assert!(
        pos.iter().enumerate().all(|(i, p)| i == *p),
        "the run's group order is not (repo, ref, path) name order"
    );
    pending.sort_by_key(|x| (x.rank, pos[x.group], x.line, x.col));
    if let Some(r) = &c.roles {
        pending.retain(|x| r.contains(&x.label.role));
    }
    if let Some(keep) = &c.imports {
        pending.retain(|x| x.import.is_some_and(|l| keep.contains(&l)));
    }
    let selected = pending.len() as u64;
    // A page after a cursor starts after the cursor's row, by names: rows
    // of the earlier pages are counted, not returned.
    let before = resume.as_ref().map(|r| {
        let at = (
            r.rank,
            r.repo.as_str(),
            r.ref_name.as_str(),
            r.path.as_str(),
            r.line,
            r.col,
        );
        let n = pending.partition_point(|x| {
            let (repo, rf, path) = names(x.group);
            (x.rank, repo, rf, path, x.line, x.col as u64) <= at
        });
        pending.drain(..n);
        n as u64
    });

    // Cut: the row limit, then the response byte budget. A page that may
    // carry a cursor keeps its bytes free and always holds one row.
    let b = *ctx.budgets();
    let reserve = if paging { CURSOR_RESERVE } else { 0 };
    let mut cap_hit = pending.len() > c.limit;
    pending.truncate(c.limit);
    let mut rows: Vec<NavRow> = Vec::with_capacity(pending.len());
    let query_note = crate::meta::query_note(&c.symbol);
    let note = crate::meta::note_bytes(query_note);
    let mut used = note;
    for x in &pending {
        let g = &o.groups[x.group];
        let (repo, rf) = ctx.ref_name(&g.rf);
        let content = ctx.doc_content(x.doc)?;
        let raw = &content[x.range.clone()];
        let (line_text, line_cut) = cut(&String::from_utf8_lossy(raw), b.line_bytes);
        let (path, path_cut) = cut_path(&g.path);
        let row = NavRow {
            repo: repo.to_string(),
            ref_name: rf.to_string(),
            path,
            path_cut,
            line: x.line,
            col_start: x.col as u64,
            col_end: (x.start + sym.len() - x.range.start) as u64,
            text_lossy: lanternfish_core::is_lossy(raw, &line_text),
            line_text,
            line_cut,
            tier: x.label.role.tier(),
            role: x.label.role,
            kind: x.label.kind,
            reason: x.label.reason,
            grammar: grammar_of(&g.path).map(Grammar::name),
            import: x.import,
        };
        used += serde_json::to_vec(&row).map_or(usize::MAX / 2, |v| v.len()) + 1;
        if used + reserve > b.response_bytes && !(paging && rows.is_empty()) {
            cap_hit = true;
            break;
        }
        rows.push(row);
    }
    let mut results = NavResults {
        symbol: c.symbol.clone(),
        tool_order: which.order_name(),
        roles_filter: c.roles.clone(),
        from: c.from.clone(),
        imports_filter: c.imports.clone(),
        tiers_ran: if available {
            vec![Tier::Syntactic, Tier::Search]
        } else {
            vec![Tier::Search]
        },
        nav: if available {
            "available"
        } else {
            "unavailable"
        },
        results: rows,
        counts: Counts {
            rows: total,
            selected,
            returned: 0,
            before,
            by_role,
            by_tier,
            by_import,
        },
        coverage,
        scope_notes: notes,
        cursor: None,
    };
    // Only a cut by the limit or the caps is paged: rows a budget or
    // deadline left unclassified are not in the set a cursor walks.
    let sweep_truncation = if pathless_cut { swept } else { o.truncation };
    let pageable = paging && !matches!(sweep_truncation, Some(Truncation::Budget));
    // The text caps (deps' caps): drop trailing rows until the concise
    // text (and the structured JSON) or the detailed JSON fits, counting a
    // cursor's bytes wherever the page will carry one.
    loop {
        results.counts.returned = results.results.len() as u64;
        results.cursor =
            (pageable && cap_hit && !results.results.is_empty()).then(cursor_placeholder);
        let v = serde_json::to_value(&results).map_err(|_| ToolError::internal())?;
        let size = serde_json::to_vec(&v).map_or(usize::MAX, |x| x.len().saturating_add(note));
        let over = if concise {
            size > crate::deps::MAX_STRUCTURED_BYTES
                || crate::nav_text::concise(tool, &v).len() + note
                    > crate::nav_text::MAX_CONCISE_BYTES
        } else {
            size > crate::deps::MAX_RESULT_BYTES
        };
        // A page that may carry a cursor keeps one row (progress).
        if !over || results.results.len() <= usize::from(paging) {
            break;
        }
        let n = results.results.len();
        results.results.truncate(n - (n / 8).max(1));
        cap_hit = true;
    }
    results.counts.returned = results.results.len() as u64;
    results.cursor = None;
    if pageable
        && cap_hit
        && let Some(last) = results.results.last()
    {
        let r = Resume {
            rank: which.rank(last.role),
            repo: last.repo.clone(),
            ref_name: last.ref_name.clone(),
            // The whole path: the row's own may be cut. Rows are the first
            // of `pending`, in its order.
            path: o.groups[pending[results.results.len() - 1].group]
                .path
                .clone(),
            line: last.line,
            col: last.col_start,
        };
        let r = serde_json::to_string(&r).map_err(|_| ToolError::internal())?;
        results.cursor = Some(core.put_cursor(p, &ctx, tool, digest, r)?);
    }

    let mut truncation = o.truncation;
    let mut complete = o.complete;
    if let Some(sk) = graph_short {
        complete = false;
        o.skipped.push(sk);
    }
    for r in results.results.iter().filter(|r| r.path_cut) {
        complete = false;
        let at = SkipScope {
            repo: Some(r.repo.clone()),
            ref_name: Some(r.ref_name.clone()),
        };
        o.skipped.push(long_paths_skip(at, 1));
    }
    if cap_hit {
        complete = false;
        if matches!(
            truncation,
            None | Some(Truncation::KLimit | Truncation::RepoCap)
        ) {
            truncation = Some(Truncation::Cap);
        }
    }
    let why = truncation.map(|kind| {
        TruncationReason::new(
            kind,
            match kind {
                Truncation::Budget => {
                    "see skipped[] for what was not swept; narrow with path, repos or refs"
                }
                Truncation::Cap if results.cursor.is_some() => MORE_ROWS_CURSOR_HINT,
                Truncation::Cap => {
                    "more rows: raise limit (at most 200), filter roles, or narrow path, repos or refs"
                }
                Truncation::KLimit | Truncation::RepoCap => "narrow the scope",
            },
        )
        .and(Truncation::Cap, cap_hit)
    });
    let absent = results.results.is_empty() && before.unwrap_or(0) == 0;
    let mut env = Envelope::of(&ctx, complete, why, o.skipped, results);
    // R121: no row on this page nor before it is an absence answer.
    env.absence(absent);
    env.order = crate::meta::ORDER_NAV_ROLE;
    env.skipped_hint = hint;
    env.query_note = query_note;
    serde_json::to_value(&env).map_err(|_| ToolError::internal())
}

// ----------------------------------------------------------------- schema

/// The `tools/list` entries of the nav tools, in [`NAV_TOOL_NAMES`] order.
pub fn definitions() -> Vec<Value> {
    let props = json!({
        "symbol": {"type": "string", "minLength": 1, "maxLength": MAX_SYMBOL_BYTES,
                   "description": "one identifier, matched exactly (case-sensitive, word-bounded)"},
        "repo": {"type": "string", "description": "repo id; scope repo (the default when given), deps_of_repo or dependents"},
        "ref": {"type": "string", "description": "a ref of repo (scope repo only); default: its default branch"},
        "scope": {"type": "string", "enum": ["repo", "deps_of_repo", "dependents", "scope"],
                  "description": "repo: repo at ref; scope: repos/refs/path as search_code (default without repo); deps_of_repo / dependents: repo and the repos it depends on / that depend on it, over the refs the dependency graph was built from (needs a dependency graph; a visible ref without a fresh snapshot is disclosed as no_dep_graph)"},
        "repos": {"type": "array", "items": {"type": "string"}, "minItems": 1,
                  "description": "scope scope: repo ids; default every visible repo"},
        "refs": {"type": "array", "items": {"type": "string"}, "minItems": 1,
                 "description": "scope scope: refs per repo, as search_code; default each repo's default branch"},
        "path": {"type": "string", "description": "path glob: * within a segment, ** any depth, ?, [..], {a,b}"},
        "roles": {"type": "array", "minItems": 1,
                  "items": {"type": "string", "enum": ["definition", "code", "comment", "string", "unparsed"]},
                  "description": "keep only these roles; counts still cover every row"},
        "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT,
                  "description": "rows returned"},
        "snapshot": {"type": "string", "description": "snapshot token from an earlier response (pins the index state)"},
        "response_format": {"type": "string", "enum": ["concise", "detailed"], "default": "concise",
                            "description": "text rendering: concise repo@ref:path:line:col lines, or the full JSON"},
        // The default arm only: `Toolset::definitions` removes it from the
        // evaluation arms' schemas (D47 item 3).
        "cursor": {"type": "string", "description": "results.cursor of the previous page, with the same arguments (implies its snapshot; limit may change)"},
    });
    let schema = json!({
        "type": "object",
        "properties": props,
        "required": ["symbol"],
        "additionalProperties": false,
    });
    let ann = |title: &str| {
        json!({"title": title, "readOnlyHint": true, "destructiveHint": false,
               "idempotentHint": true, "openWorldHint": false})
    };
    let common = "Every word-bounded occurrence of symbol in visible content, each with a tier \
                  (syntactic: parsed with tree-sitter; search: lexical only) and a role \
                  (definition, code, comment, string, or unparsed with a reason). No occurrence is \
                  ever dropped for lack of a parse; roles filters explicitly and counts cover every \
                  row. col_start/col_end are byte offsets in the line.";
    vec![
        json!({
            "name": NAV_TOOL_NAMES[0],
            "title": "Find definitions",
            "description": format!(
                "Where a symbol is defined: definitions first, then unparsed, code, string and \
                 comment rows. {common}\nExamples:\n\
                 {{\"symbol\": \"parseConfig\"}}\n\
                 {{\"symbol\": \"Handler\", \"repo\": \"host/acme/api\", \"ref\": \"v1.2\"}}\n\
                 {{\"symbol\": \"Widget\", \"scope\": \"scope\", \"path\": \"**/*.go\", \"roles\": [\"definition\"]}}"
            ),
            "inputSchema": schema,
            "annotations": ann("Find definitions"),
        }),
        json!({
            "name": NAV_TOOL_NAMES[1],
            "title": "Find references",
            "description": format!(
                "Where a symbol is used: code rows first, then unparsed, string, comment and \
                 definition rows. {common}\nExamples:\n\
                 {{\"symbol\": \"parseConfig\"}}\n\
                 {{\"symbol\": \"Widget\", \"repo\": \"host/acme/lib\", \"scope\": \"dependents\"}}"
            ),
            "inputSchema": schema,
            "annotations": ann("Find references"),
        }),
    ]
}

/// Add `from` and `imports` to the [`definitions`]: the two arguments, and
/// an example on `lf_nav_references`. For the arms that offer them alone
/// ([`crate::toolset::Arm::offers_import_labels`]).
pub fn add_import_labels(defs: &mut [Value]) {
    let from = json!({"type": "string", "minLength": 1,
        "description": format!("a module as an import of the language names it, at most {MAX_FROM_BYTES} bytes: Go encoding/json; Java java.util; Python a.b; JavaScript and TypeScript lodash; Rust std::fs; C and C++ codec/stream.h. Each row then says what its own file shows: imported (an import names the module or something inside it); in_module (no import, but the file's repo and path end as the module's name does, so it is probably a file of the module itself, which needs none); not_imported (every import was read, and none names the module or a parent of it); unknown (its imports are not all readable, one is relative or of a parent of the module, or the module's path is written out in the file). not_imported does not see a name that another module exports again (from mylib import X, use mylib::X, a barrel file), a C or C++ header reached through another header, or a build that maps a package to another directory. Nothing is resolved; in_module is a guess from names")});
    let imports = json!({"type": "array", "minItems": 1,
        "items": {"type": "string", "enum": ImportLabel::ALL.map(ImportLabel::name)},
        "description": "with from: keep only rows with these labels; counts still cover every row. Keeping imported, in_module and unknown keeps every row but the not_imported ones: the definition and same-package uses are in_module, and a file that may use the module is unknown"});
    for d in defs {
        if d["name"] == NAV_TOOL_NAMES[1]
            && let Some(text) = d["description"].as_str()
        {
            d["description"] = json!(format!(
                "{text}\n{{\"symbol\": \"NewDecoder\", \"from\": \"encoding/json\", \"imports\": [\"imported\", \"in_module\", \"unknown\"]}}"
            ));
        }
        if let Some(p) = d["inputSchema"]["properties"].as_object_mut() {
            p.insert("from".into(), from.clone());
            p.insert("imports".into(), imports.clone());
        }
    }
}

/// The `tools/list` entry of [`OUTLINE`] (default arm with nav on, D47
/// item 1).
pub fn outline_definition() -> Value {
    let props = json!({
        "repo": {"type": "string", "description": "repo id"},
        "ref": {"type": "string", "description": "a ref of repo; default: its default branch"},
        "path": {"type": "string", "description": "the file's path"},
        "snapshot": {"type": "string", "description": "snapshot token from an earlier response (pins the index state)"},
        "response_format": {"type": "string", "enum": ["concise", "detailed"], "default": "concise",
                            "description": "text rendering: concise line:col kind name lines, or the full JSON"},
        "cursor": {"type": "string", "description": "results.cursor of the previous page, with the same repo, ref and path (implies its snapshot)"},
    });
    let title = "Outline a file";
    json!({
        "name": OUTLINE,
        "title": title,
        "description": format!(
            "The syntactic definitions of one file (parsed with tree-sitter: Rust, Go, Java, \
             JavaScript, TypeScript, Python, C, C++), in line order: name, kind, line and byte \
             columns. status says why there is none (not_indexed, unsupported_language, \
             nav_unavailable, or a parse failure); definitions inside parse-error regions are \
             counted in in_error_regions, not listed. By name, not type-checked. At most \
             {MAX_OUTLINE} per page; results.cursor continues.\nExamples:\n\
             {{\"repo\": \"host/acme/api\", \"path\": \"src/config.go\"}}\n\
             {{\"repo\": \"host/acme/api\", \"ref\": \"v1.2\", \"path\": \"lib/parse.rs\"}}"
        ),
        "inputSchema": {
            "type": "object",
            "properties": props,
            "required": ["repo", "path"],
            "additionalProperties": false,
        },
        "annotations": {"title": title, "readOnlyHint": true, "destructiveHint": false,
                        "idempotentHint": true, "openWorldHint": false},
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn rust_loads_on_whole_names() {
        use super::{Loads, rust_loads};
        for (path, from, want) in [
            ("a::b::C", "a::b", Loads::Yes),
            ("a::b", "a::b", Loads::Yes),
            ("a::b::C", "a", Loads::Yes),
            ("a::b", "a::b::C", Loads::Maybe),
            ("a", "a::b", Loads::Maybe),
            ("a::bc", "a::b", Loads::No),
            ("a::b", "a::bc", Loads::No),
            ("ab::c", "a", Loads::No),
            ("a::b", "a::", Loads::No),
            ("a::b", "a:", Loads::No),
            ("x::a::b", "a::b", Loads::No),
            // A path may start at a module of the crate.
            ("b::C", "a::b", Loads::Maybe),
            ("b", "x::a::b", Loads::Maybe),
            ("b::C", "a::b::D", Loads::No),
            // One library under three names.
            ("core::cell::Cell", "std::cell", Loads::Maybe),
            ("core::cell::Cell", "std::fs", Loads::No),
            // `from` as a file of the crate writes it.
            ("a::b::C", "crate::b", Loads::Maybe),
            ("a::c", "crate::b", Loads::No),
            // `crate` stands for the first name of `from`.
            ("crate::b::C", "a::b", Loads::Maybe),
            ("crate::b", "a::b::C", Loads::Maybe),
            ("crate", "a::b", Loads::Maybe),
            ("crate::b::C", "a", Loads::Maybe),
            ("crate::c::D", "a::b", Loads::No),
            ("crate::a::b", "a::b", Loads::Maybe),
            ("crate::a::b", "crate::a", Loads::Yes),
            // `self` and `super` stand for any module.
            ("super::b::C", "a::b", Loads::Maybe),
            ("super::super::C", "a::b::C", Loads::Maybe),
            ("self::b", "a::b::C", Loads::Maybe),
            ("super", "a::b", Loads::Maybe),
            ("super::c", "a::b", Loads::Maybe),
            ("self::bc", "a", Loads::Maybe),
        ] {
            assert_eq!(
                rust_loads(path.as_bytes(), from.as_bytes()),
                want,
                "{path} {from}"
            );
        }
    }

    #[test]
    fn c_may_be_is_the_same_file_name() {
        use super::c_may_be;
        for (module, from, want) in [
            ("stream.h", "codec/stream.h", true),
            ("../codec/stream.h", "codec/stream.h", true),
            ("codec\\stream.h", "codec/stream.h", true),
            ("codec/stream.h", "stream.h", true),
            ("codec/stream.hpp", "codec/stream.h", false),
            ("codec/frame.h", "codec/stream.h", false),
            ("codec/stream.h/x", "codec/stream.h", false),
        ] {
            assert_eq!(
                c_may_be(module.as_bytes(), from.as_bytes()),
                want,
                "{module} {from}"
            );
        }
    }

    use super::*;
    use lanternfish_nav::{Def, DefKind, ErrorSpan, NonCode, SpanClass};

    #[test]
    fn boundary_rule() {
        let c = b"foo foobar barfoo _foo foo_ foo1 foo";
        assert_eq!(occurrences(c, b"foo"), vec![0, 33]);
        // Non-ASCII neighbours are boundaries (a superset, O7).
        assert_eq!(occurrences("éfooé".as_bytes(), b"foo"), vec![2]);
        // `$` is a boundary.
        assert_eq!(occurrences(b"$foo$", b"foo"), vec![1]);
        // A symbol ending in a non-identifier byte needs no right boundary.
        assert_eq!(occurrences(b"a:: a::b xa::", b"a::"), vec![0, 4]);
        // One starting in one needs no left boundary.
        assert_eq!(occurrences(b"x::y ::y", b"::y"), vec![1, 5]);
        // Overlapping occurrences all count.
        assert_eq!(occurrences(b"::::", b"::"), vec![0, 1, 2]);
        // Case-sensitive.
        assert_eq!(occurrences(b"Foo foo FOO", b"foo"), vec![4]);
        // Edges of the content.
        assert_eq!(occurrences(b"foo", b"foo"), vec![0]);
        assert!(occurrences(b"fo", b"foo").is_empty());
        assert!(occurrences(b"", b"foo").is_empty());
    }

    #[test]
    fn lines_follow_the_core_semantics() {
        let c = b"a foo\n\nfoo foo\nx";
        let occ = occurrences(c, b"foo");
        let l = locate(c, &occ);
        let got: Vec<(u64, usize)> = l
            .iter()
            .map(|o| (o.line, o.start - o.range.start))
            .collect();
        assert_eq!(got, vec![(1, 2), (3, 0), (3, 4)]);
        let b = Boundary(b"foo".to_vec());
        assert_eq!(b.check(c).unwrap().lines, vec![1, 3]);
        assert!(b.check(b"foobar").is_none());
    }

    fn rec() -> Source {
        // 0         1         2         3
        // 0123456789012345678901234567890123456789
        // fn foo() { foo(); } // foo  "foo"
        Source::Parsed(Arc::new(NavRecord {
            status: Status::Ok,
            has_errors: true,
            defs: vec![Def {
                start: 3,
                len: 3,
                kind: DefKind::Function,
            }],
            noncode: vec![
                NonCode {
                    start: 20,
                    len: 6,
                    class: SpanClass::Comment,
                },
                NonCode {
                    start: 28,
                    len: 5,
                    class: SpanClass::String,
                },
            ],
            errors: vec![ErrorSpan { start: 40, len: 10 }],
            imports: lanternfish_nav::ImportTable::unknown(
                lanternfish_nav::ImportStatus::Unreadable,
            ),
        }))
    }

    /// A 1 MiB blob of `x;"";` (anyone can commit it) has about 200k string
    /// spans and 200k occurrences of `x`. Labelling every occurrence once
    /// copied both span lists per call: about 4e10 copies, minutes per
    /// group. Now it is a binary search per occurrence (debug: well under a
    /// second; the bound is generous so load cannot trip it).
    #[test]
    fn labelling_is_not_quadratic_in_spans() {
        const N: u32 = 200_000;
        // `x;"";` per unit: `x` at 5i, the string `""` at 5i + 2.
        let src = Source::Parsed(Arc::new(NavRecord {
            status: Status::Ok,
            has_errors: false,
            defs: Vec::new(),
            noncode: (0..N)
                .map(|i| NonCode {
                    start: 5 * i + 2,
                    len: 2,
                    class: SpanClass::String,
                })
                .collect(),
            errors: (0..N)
                .map(|i| ErrorSpan {
                    start: 5 * i + 4,
                    len: 1,
                })
                .collect(),
            imports: lanternfish_nav::ImportTable::unknown(
                lanternfish_nav::ImportStatus::Unreadable,
            ),
        }));
        let t = std::time::Instant::now();
        let mut code = 0u32;
        for i in 0..N {
            let l = label(&src, 5 * i as usize, 1);
            code += u32::from(l.role == Role::Code);
        }
        assert_eq!(code, N);
        assert_eq!(label(&src, 2, 1).role, Role::String);
        assert_eq!(label(&src, 4, 1).reason, Some("parse_error_region"));
        let took = t.elapsed();
        assert!(
            took < std::time::Duration::from_secs(10),
            "{took:?}: labelling is quadratic in the span count"
        );
    }

    #[test]
    fn roles_from_a_record() {
        let r = rec();
        assert_eq!(label(&r, 3, 3).role, Role::Definition);
        assert_eq!(label(&r, 3, 3).kind, Some("function"));
        assert_eq!(label(&r, 11, 3).role, Role::Code);
        assert_eq!(label(&r, 23, 3).role, Role::Comment);
        assert_eq!(label(&r, 29, 3).role, Role::String);
        assert_eq!(label(&r, 41, 3).reason, Some("parse_error_region"));
        // A def range that is longer than the occurrence is not this
        // symbol's definition.
        assert_eq!(label(&r, 3, 2).role, Role::Code);
        assert_eq!(
            label(&Source::NoGrammar, 0, 3).reason,
            Some("unsupported_language")
        );
        assert_eq!(
            label(&Source::Unavailable, 0, 3).reason,
            Some("nav_unavailable")
        );
        assert_eq!(
            label(&Source::Failed("too_large"), 0, 3),
            Label::unparsed("too_large")
        );
        for role in Role::ALL {
            let t = role.tier();
            assert_eq!(
                t == Tier::Syntactic,
                matches!(role, Role::Definition | Role::Code),
                "{role:?}"
            );
        }
    }

    #[test]
    fn lookups_map_to_sources() {
        assert!(matches!(
            source_of(NavLookup::Unavailable),
            Source::Unavailable
        ));
        assert!(matches!(source_of(NavLookup::Missing), Source::Unavailable));
        assert!(matches!(source_of(NavLookup::Invalid), Source::Unavailable));
        assert!(matches!(
            source_of(NavLookup::Record(NavRecord::failed(Status::Crash))),
            Source::Failed("crash")
        ));
        assert!(matches!(
            source_of(NavLookup::Record(NavRecord::failed(
                Status::GrammarUnavailable
            ))),
            Source::Failed("unsupported_language")
        ));
    }

    #[test]
    fn each_tool_orders_every_role() {
        for t in [NavTool::Definitions, NavTool::References] {
            let mut ranks: Vec<u8> = Role::ALL.iter().map(|r| t.rank(*r)).collect();
            ranks.sort();
            assert_eq!(ranks, vec![0, 1, 2, 3, 4], "{t:?}");
            assert_eq!(t.rank(Role::Unparsed), 1, "unparsed is second: {t:?}");
        }
        assert_eq!(NavTool::Definitions.rank(Role::Definition), 0);
        assert_eq!(NavTool::References.rank(Role::Code), 0);
        assert_eq!(NavTool::References.rank(Role::Definition), 4);
    }

    fn args(v: Value) -> NavArgs {
        serde_json::from_value(v).unwrap()
    }

    fn code(r: Result<Checked, ToolError>) -> String {
        let e = r.unwrap_err();
        format!(
            "{}: {}",
            e.to_json()["error"]["code"],
            e.to_json()["error"]["detail"]
        )
    }

    #[test]
    fn argument_checks() {
        let ok = |v: Value| check(&args(v), false).unwrap();
        assert_eq!(ok(json!({"symbol": "x"})).scope, NavScope::Scope);
        assert_eq!(
            ok(json!({"symbol": "x", "repo": "r"})).scope,
            NavScope::Repo
        );
        assert_eq!(ok(json!({"symbol": "x"})).limit, DEFAULT_LIMIT);
        assert_eq!(
            ok(json!({"symbol": "x", "roles": ["unparsed", "definition", "unparsed"]})).roles,
            Some(vec![Role::Definition, Role::Unparsed])
        );
        for bad in [
            json!({"symbol": ""}),
            json!({"symbol": "a b"}),
            json!({"symbol": "a\tb"}),
            json!({"symbol": "a\u{7}"}),
            json!({"symbol": "x".repeat(MAX_SYMBOL_BYTES + 1)}),
            json!({"symbol": "x", "limit": 0}),
            json!({"symbol": "x", "limit": MAX_LIMIT + 1}),
            json!({"symbol": "x", "roles": []}),
            json!({"symbol": "x", "repos": []}),
            json!({"symbol": "x", "refs": []}),
            json!({"symbol": "x", "scope": "repo"}),
            json!({"symbol": "x", "repo": "r", "refs": ["main"]}),
            json!({"symbol": "x", "repo": "r", "repos": ["r"]}),
            json!({"symbol": "x", "scope": "scope", "repo": "r"}),
            json!({"symbol": "x", "ref": "main"}),
        ] {
            assert!(check(&args(bad.clone()), false).is_err(), "{bad}");
        }
        assert!(
            check(
                &args(json!({"symbol": "x".repeat(MAX_SYMBOL_BYTES)})),
                false
            )
            .is_ok()
        );
        assert!(serde_json::from_value::<NavArgs>(json!({"symbol": "x", "who": "eve"})).is_err());
    }

    #[test]
    fn graph_scopes_are_refused_with_fixed_texts() {
        for s in ["deps_of_repo", "dependents"] {
            // No graph: the fixed text, whatever else is passed.
            for v in [
                json!({"symbol": "x", "scope": s, "repo": "r"}),
                json!({"symbol": "x", "scope": s, "repo": "secret/repo", "ref": "hidden"}),
                json!({"symbol": "x", "scope": s}),
            ] {
                let e = check(&args(v.clone()), false).unwrap_err();
                assert_eq!(e.to_json()["error"]["detail"], json!(NO_GRAPH), "{v}");
            }
            // With a graph: ref, refs, repos or a missing repo.
            for v in [
                json!({"symbol": "x", "scope": s, "repo": "r", "ref": "main"}),
                json!({"symbol": "x", "scope": s, "repo": "r", "refs": ["main"]}),
                json!({"symbol": "x", "scope": s, "repo": "r", "repos": ["q"]}),
                json!({"symbol": "x", "scope": s}),
            ] {
                let e = check(&args(v.clone()), true).unwrap_err();
                assert_eq!(e.to_json()["error"]["detail"], json!(GRAPH_ARGS), "{v}");
                assert!(code(check(&args(v), true)).starts_with("\"invalid_argument\""));
            }
            assert!(check(&args(json!({"symbol": "x", "scope": s, "repo": "r"})), true).is_ok());
        }
    }

    #[test]
    fn definitions_are_closed_schemas() {
        let d = definitions();
        assert_eq!(d.len(), 2);
        for (def, name) in d.iter().zip(NAV_TOOL_NAMES) {
            assert_eq!(def["name"], json!(name));
            assert_eq!(def["inputSchema"]["additionalProperties"], json!(false));
            assert_eq!(
                def["inputSchema"]["properties"]["scope"]["enum"],
                json!(["repo", "deps_of_repo", "dependents", "scope"])
            );
        }
    }

    /// The nav grammar table agrees with `lang.rs` for every listed
    /// extension (§3.3): a path of a language with a nav grammar maps to
    /// that grammar, case-insensitively, and nothing else maps.
    #[test]
    fn grammar_table_agrees_with_lang_rs() {
        let want = |lang: &str| match lang {
            "rust" => Some(Grammar::Rust),
            "go" => Some(Grammar::Go),
            "java" => Some(Grammar::Java),
            "javascript" => Some(Grammar::JavaScript),
            "python" => Some(Grammar::Python),
            "c" => Some(Grammar::C),
            "c++" => Some(Grammar::Cpp),
            _ => None,
        };
        let mut mapped = 0;
        for l in crate::lang::LANGS {
            for ext in l.extensions {
                let expect = match (l.name, *ext) {
                    ("typescript", "tsx") => Some(Grammar::Tsx),
                    ("typescript", _) => Some(Grammar::TypeScript),
                    (n, _) => want(n),
                };
                for p in [
                    format!("a/b.{ext}"),
                    format!("x.{}", ext.to_ascii_uppercase()),
                ] {
                    assert!(l.matches(&p), "{p} is {}", l.name);
                    assert_eq!(grammar_of(&p), expect, "{p} ({})", l.name);
                }
                mapped += usize::from(expect.is_some());
            }
            for f in l.filenames {
                assert_eq!(grammar_of(f), want(l.name).filter(|_| false), "{f}");
            }
        }
        // Every nav grammar is reached through lang.rs.
        for g in Grammar::ALL {
            assert!(
                crate::lang::LANGS.iter().any(|l| l
                    .extensions
                    .iter()
                    .any(|e| grammar_of(&format!("f.{e}")) == Some(g))),
                "{g:?}"
            );
        }
        assert!(mapped >= 19, "{mapped}");
        // The last path segment only.
        assert_eq!(grammar_of("a.go/README"), None);
        assert_eq!(grammar_of("dir.rs/x.txt"), None);
    }
}
