//! The frozen default toolset (design §6): names, schemas, descriptions,
//! one dispatcher both transports call, and the concise /
//! detailed text rendering.
//!
//! Both transports go through [`call`] with the authenticated principal;
//! no argument can name or change it (every argument struct refuses
//! unknown fields). The structured result is the envelope; the text is a
//! rendering of it.

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::admission::CancelToken;
use crate::compare::{COMPARE_DEFAULT_K, CompareArgs, PATCH_MAX_LINES, compare_revisions_paged};
use crate::core::Core;
use crate::error::{ErrorCode, ToolError};
use crate::explain::explain_query;
use crate::file_tools::{
    GLOB_DEFAULT_K, GlobArgs, GlobPaging, ListRefsArgs, ListTreeArgs, MAX_READ_LINES,
    MAX_TREE_DEPTH, ReadFileArgs, TreePaging, glob_paged, list_refs_fitted, list_tree,
    list_tree_paged, read_file_fitted,
};
use crate::principal::Principal;
use crate::search_code::{
    DEFAULT_K, Format, MAX_K, SearchCodeArgs, search_code_fitted, search_code_paged,
};
use crate::where_else::{
    MAX_SNIPPET_BYTES, MAX_SNIPPET_LINES, WHERE_DEFAULT_K, WhereArgs, where_else_fitted,
};

/// The default tool names, in `tools/list` order: the original eight plus
/// `list_repos` (web UI v2; served by the `default` arm only, so the
/// evaluation arms' lists stay as they were, see [`crate::toolset`]).
pub const TOOL_NAMES: [&str; 9] = [
    "search_code",
    "glob",
    "list_tree",
    "read_file",
    "list_refs",
    "list_repos",
    "compare_revisions",
    "where_else",
    "explain_query",
];

/// Most bytes of the text rendering (MCP concise budget); the structured
/// content always has everything. The last guard: a page of a tool that is
/// fitted ([`crate::page`]) is under it already.
pub const MAX_TEXT_BYTES: usize = 48 << 10;

/// Server instructions sent at MCP `initialize`.
pub const INSTRUCTIONS: &str = "\
lanternfish searches code across many repos and branches, read-only, and only \
over what your token may see.

- Start with search_code. With no `refs` and no rev: term it searches each repo's default \
branch; pass refs (\"refs/heads/*\", \"v1.0\", \"!refs/tags/*-rc*\") for others. \
`k` counts files; check `complete` and `skipped[]`: false or non-empty means \
there is more, and each entry says what to change.
- When a search_code answer has `cursor`, pass it as cursor with the same \
arguments for the next page.
- syntax:\"zoekt\" takes a query string (repo:, file:, lang:, case:, rev:, or, -term). \
rev: names the refs as `refs` does (rev:main, rev:heads/release/*), in place of `refs`, never \
with it. A leading `(` opens a group, so a regex that starts with one must be quoted \
inside the query string: `\"(get|set)Value\"`, not `(get|set)Value`.
- glob finds paths (including binary and large files content search skips); \
list_tree browses one directory; read_file reads 500-line windows (follow \
next_offset); list_refs lists branches and tags, or the refs containing a \
commit.
- When a list_tree answer has results.cursor, pass it as cursor with the \
same arguments for the next page.
- list_repos lists the repos you can read, with each one's default branch \
and state (filters host, match, prefix; page with next_after as after).
- Pass the `snapshot` token from a response to keep later calls on the same \
index state; `snapshot_expired` means retry without it.
- compare_revisions lists the files changed between two refs or commits of a \
repo (patch:true adds diffs); follow results.cursor for more pages.
- where_else finds the same blob, file or snippet on other repos and refs; \
mode:\"near\" finds near copies of a file.
- explain_query shows how a search_code call would run.";

fn obj(props: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": props,
        "required": required,
        "additionalProperties": false,
    })
}

fn common() -> (Value, Value) {
    (
        json!({"type": "string", "description": "snapshot token from an earlier response (pins the index state)"}),
        json!({"type": "string", "enum": ["concise", "detailed"], "default": "concise",
               "description": "text rendering: concise repo@ref:path:line lines, or the full JSON"}),
    )
}

fn refs_schema() -> Value {
    json!({"type": "array", "items": {"type": "string"}, "minItems": 1,
           "description": "refs per repo: exact (\"main\", \"heads/x\", \"refs/tags/v1\", \"HEAD\") or globs (\"refs/heads/*\", \"!refs/tags/*-rc*\"); default: each repo's default branch"})
}

/// What the `refs` description of `search_code` and `explain_query` adds
/// to [`refs_schema`]'s (D63: `rev:` in the query string is the same list).
/// Default arm only; [`crate::toolset::Toolset`] removes it elsewhere.
pub const REFS_REV_NOTE: &str =
    "; with syntax:\"zoekt\" a rev: term in the query gives this list instead (not both)";

/// [`refs_schema`] for the two tools whose query string takes `rev:`.
fn search_refs_schema() -> Value {
    let mut v = refs_schema();
    let d = format!("{}{REFS_REV_NOTE}", v["description"].as_str().unwrap_or(""));
    v["description"] = Value::String(d);
    v
}

/// `search_code`'s input schema: [`search_props`] plus `context`
/// (default arm only; [`crate::toolset::Toolset`] removes it elsewhere).
fn search_code_schema() -> Value {
    let mut v = obj(search_props(), &["query"]);
    v["properties"]["context"] = json!({"type": "integer", "minimum": 0,
        "maximum": crate::search_code::MAX_CONTEXT, "default": 0,
        "description": "lines of context around each shown matching line (matches mode); \
                        cut before any match under the response size: rows from the one \
                        marked context_cut (response_size, unreadable or deadline) on have none"});
    // Default arm only, as `context`; never `explain_query`'s.
    v["properties"]["cursor"] = json!({"type": "string",
        "description": "cursor of the previous answer, with the same arguments, for the next \
                        page (implies its snapshot; k may change)"});
    // Default arm only, as `cursor` (lane `list-tree-cursor`).
    v["properties"]["spans"] = json!({"type": "boolean", "default": false,
        "description": "matches mode: each row adds spans, per shown line the [start, end) \
                        byte offsets of the matches in its text"});
    v
}

fn search_props() -> Value {
    let (snap, fmt) = common();
    json!({
        "query": {"type": "string", "description": "a literal (default), a regex with regex:true, or a query string with syntax:\"zoekt\""},
        "syntax": {"type": "string", "enum": ["pattern", "zoekt"], "default": "pattern"},
        "regex": {"type": "boolean"},
        "case_sensitive": {"type": "boolean"},
        "mode": {"type": "string", "enum": ["matches", "files", "repo_counts"], "default": "matches"},
        "scope": {"type": "object", "additionalProperties": false, "properties": {
            "repos": {"type": "array", "items": {"type": "string"}, "minItems": 1, "description": "repo ids, e.g. host/owner/name"},
            "path": {"type": "string", "description": "path glob: * within a segment, ** any depth, ?, [..], {a,b}"}}},
        "refs": search_refs_schema(),
        "k": {"type": ["integer", "null"], "minimum": 1, "maximum": MAX_K, "default": DEFAULT_K,
              "description": "files to return, first k in the requested order; null = exhaustive (batch)"},
        "per_repo_limit": {"type": "integer", "minimum": 1, "maximum": MAX_K,
              "description": "at most this many files per repo (all its refs together), first in the requested order; matches and files modes; repos with more are listed in skipped[] as repo_cap"},
        "order": {"type": "string", "enum": ["canonical", "rank"],
              "description": "canonical: (repo, ref, path) byte order; rank: best matches first (every match is scored, so a broad search can stop at the budget); absent: the server's default, canonical unless configured; not for repo_counts"},
        "lines_per_file": {"type": "integer", "minimum": 0},
        "snapshot": snap,
        "response_format": fmt,
    })
}

/// The `tools/list` entries: name, title, description, input schema and
/// annotations (every tool is read-only). Every one takes `on_incomplete`
/// (R92), which [`crate::toolset::Toolset`] removes on the evaluation
/// arms.
pub fn definitions() -> Vec<Value> {
    let mut v = base_definitions();
    crate::on_incomplete::add_to(&mut v);
    v
}

fn base_definitions() -> Vec<Value> {
    let (snap, fmt) = common();
    let ann = |title: &str| {
        json!({"title": title, "readOnlyHint": true, "destructiveHint": false,
               "idempotentHint": true, "openWorldHint": false})
    };
    let def = |name: &str, title: &str, desc: String, schema: Value| {
        json!({"name": name, "title": title, "description": desc,
               "inputSchema": schema, "annotations": ann(title)})
    };
    vec![
        def(
            "search_code",
            "Search code",
            "Search file contents across repos and refs. Returns matching lines grouped by \
             (repo, ref, path), first k files in the requested order (canonical unless order \
             says otherwise), with complete, \
             truncation_reason and skipped[].\nExamples:\n\
             {\"query\": \"healthHandler\"}\n\
             {\"query\": \"func \\\\w+Handler\", \"regex\": true, \"scope\": {\"path\": \"**/*.go\"}}\n\
             {\"query\": \"case:yes (file:\\\\.go$ or file:\\\\.rs$) Handler -test\", \"syntax\": \"zoekt\"}\n\
             {\"query\": \"TODO\", \"mode\": \"repo_counts\", \"refs\": [\"refs/heads/**\"]}"
                .into(),
            search_code_schema(),
        ),
        def(
            "glob",
            "Find paths",
            format!(
                "Find file paths matching a glob over visible refs, including files content \
                 search skips (binary, too large, symlinks); each has searchable and reason. \
                 Default k {GLOB_DEFAULT_K}.\nExamples:\n\
                 {{\"pattern\": \"**/*.proto\"}}\n\
                 {{\"pattern\": \"src/**/test_*.py\", \"scope\": {{\"repos\": [\"host/acme/api\"]}}, \"refs\": [\"refs/heads/*\"]}}"
            ),
            obj(
                json!({
                    "pattern": {"type": "string"},
                    "scope": {"type": "object", "additionalProperties": false, "properties": {
                        "repos": {"type": "array", "items": {"type": "string"}, "minItems": 1}}},
                    "refs": refs_schema(),
                    "k": {"type": "integer", "minimum": 1, "maximum": MAX_K, "default": GLOB_DEFAULT_K},
                    "snapshot": snap,
                    "response_format": fmt,
                }),
                &["pattern"],
            ),
        ),
        def(
            "list_tree",
            "List directory",
            format!(
                "List one directory of a repo at a ref (default: the default branch). \
                 depth 1..={MAX_TREE_DEPTH}.\nExample: {{\"repo\": \"host/acme/api\", \"path\": \"src\", \"depth\": 2}}"
            ),
            obj(
                json!({
                    "repo": {"type": "string"},
                    "ref": {"type": "string"},
                    "path": {"type": "string", "default": "", "description": "directory; \"\" is the root"},
                    "depth": {"type": "integer", "minimum": 1, "maximum": MAX_TREE_DEPTH, "default": 1},
                    // Default arm only ([`crate::toolset::Toolset`]
                    // removes it elsewhere).
                    "cursor": {"type": "string", "description": "results.cursor of the previous page, with the same repo, ref, path and depth, for the next page (implies its snapshot)"},
                    "snapshot": snap,
                    "response_format": fmt,
                }),
                &["repo"],
            ),
        ),
        def(
            "read_file",
            "Read file",
            format!(
                "Read a window of a file at a ref's pinned commit: at most {MAX_READ_LINES} \
                 lines from offset (1-based); continue at next_offset.\nExample: \
                 {{\"repo\": \"host/acme/api\", \"path\": \"src/main.go\", \"offset\": 120, \"limit\": 80}}"
            ),
            obj(
                json!({
                    "repo": {"type": "string"},
                    "ref": {"type": "string"},
                    "path": {"type": "string"},
                    "offset": {"type": "integer", "minimum": 1, "default": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": MAX_READ_LINES, "default": MAX_READ_LINES},
                    "snapshot": snap,
                    "response_format": fmt,
                }),
                &["repo", "path"],
            ),
        ),
        def(
            "list_refs",
            "List refs",
            "List a repo's branches and tags with their pinned commits, optionally only \
             those containing a commit (full hex).\nExamples:\n\
             {\"repo\": \"host/acme/api\", \"kind\": \"tag\"}\n\
             {\"repo\": \"host/acme/api\", \"contains_commit\": \"<40 or 64 hex>\"}"
                .into(),
            obj(
                json!({
                    "repo": {"type": "string"},
                    "kind": {"type": "string", "enum": ["branch", "tag"]},
                    "glob": {"type": "string", "description": "ref glob over full names, e.g. refs/heads/release/*"},
                    "contains_commit": {"type": "string", "description": "full commit id"},
                    "snapshot": snap,
                    "response_format": fmt,
                }),
                &["repo"],
            ),
        ),
        def(
            "list_repos",
            "List repositories",
            format!(
                "List the repositories you can read, one row each, by id in byte order: \
                 host, default branch (when readable and indexed), state (indexed, \
                 no_visible_default, not_indexed, held, unavailable, empty) and the \
                 repository's skipped[] entries as notes. Filters apply before the page is \
                 cut: host (the id's first segment, exact), match (literal substring, ASCII \
                 case-insensitive; other bytes exact), prefix (literal, case-sensitive). \
                 Page with after = the previous next_after; limit 1..={max}, default \
                 {default}.\nExamples:\n\
                 {{\"match\": \"api\"}}\n\
                 {{\"host\": \"github.com\", \"after\": \"github.com/acme/api\"}}",
                max = crate::list_repos::MAX_LIMIT,
                default = crate::list_repos::DEFAULT_LIMIT,
            ),
            obj(
                json!({
                    "host": {"type": "string", "description": "the id's first segment, exactly"},
                    "match": {"type": "string", "description": "literal substring of the id, ASCII case-insensitive"},
                    "prefix": {"type": "string", "description": "literal id prefix, case-sensitive"},
                    "after": {"type": "string", "description": "list ids after this one (byte order): the previous next_after"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": crate::list_repos::MAX_LIMIT, "default": crate::list_repos::DEFAULT_LIMIT},
                    "snapshot": snap,
                    "response_format": fmt,
                }),
                &[],
            ),
        ),
        def(
            "compare_revisions",
            "Compare revisions",
            format!(
                "Files changed from base to head in one repo (each a ref, or a full commit \
                 id reachable from a visible ref), in path order: status A/M/D/T, modes and \
                 blob ids, path-only files included. patch:true adds a unified diff per text \
                 file (at most {PATCH_MAX_LINES} lines; binary, large and other path-only files \
                 get patch null with a reason). Default k {COMPARE_DEFAULT_K} rows per page; \
                 when results.cursor is present, pass it as cursor for the next page.\nExamples:\n\
                 {{\"repo\": \"host/acme/api\", \"base\": \"v1.2\", \"head\": \"main\"}}\n\
                 {{\"repo\": \"host/acme/api\", \"base\": \"<40 or 64 hex>\", \"head\": \"main\", \"path_glob\": \"src/**/*.go\", \"patch\": true}}"
            ),
            obj(
                json!({
                    "repo": {"type": "string"},
                    "base": {"type": "string", "description": "ref or full commit id"},
                    "head": {"type": "string", "description": "ref or full commit id"},
                    "path_glob": {"type": "string", "description": "only paths matching this glob"},
                    "patch": {"type": "boolean", "default": false,
                              "description": "add a unified diff (3 context lines) per text file"},
                    "k": {"type": "integer", "minimum": 1, "maximum": MAX_K, "default": COMPARE_DEFAULT_K,
                          "description": "rows per page"},
                    "cursor": {"type": "string", "description": "results.cursor of the previous page (implies its snapshot)"},
                    "snapshot": snap,
                    "response_format": fmt,
                }),
                &["repo", "base", "head"],
            ),
        ),
        def(
            "where_else",
            "Where else",
            format!(
                "Where else the same content occurs, over every visible ref by default. \
                 target is one of: {{\"blob\": full id}}, {{\"file\": {{repo, ref?, path}}}} \
                 (exact: the same blob, searchable or not) or {{\"snippet\": text}} (exact \
                 bytes, up to {MAX_SNIPPET_BYTES} bytes and {MAX_SNIPPET_LINES} lines; one row \
                 per line an occurrence starts on). mode \"near\" (blob or file) lists files \
                 holding at least half of the target's fingerprint lines (distinctive lines, \
                 compared whitespace-trimmed), with matched/of, most similar first. Default k \
                 {WHERE_DEFAULT_K}.\nExamples:\n\
                 {{\"target\": {{\"file\": {{\"repo\": \"host/acme/api\", \"path\": \"src/client.go\"}}}}}}\n\
                 {{\"target\": {{\"snippet\": \"retries := 3\\nbackoff := time.Second\"}}}}\n\
                 {{\"target\": {{\"file\": {{\"repo\": \"host/acme/api\", \"path\": \"src/client.go\"}}}}, \"mode\": \"near\"}}"
            ),
            obj(
                json!({
                    "target": {"type": "object", "minProperties": 1, "maxProperties": 1,
                        "additionalProperties": false,
                        "description": "exactly one of blob, file, snippet",
                        "properties": {
                            "blob": {"type": "string", "description": "full blob id (40 or 64 hex)"},
                            "file": {"type": "object", "additionalProperties": false,
                                "required": ["repo", "path"],
                                "properties": {
                                    "repo": {"type": "string"},
                                    "ref": {"type": "string", "description": "default: the repo's default branch"},
                                    "path": {"type": "string"}}},
                            "snippet": {"type": "string",
                                "description": "literal text, matched byte for byte (newlines included)"}}},
                    "mode": {"type": "string", "enum": ["exact", "near"], "default": "exact",
                             "description": "near: blob or file targets only"},
                    "scope": {"type": "object", "additionalProperties": false, "properties": {
                        "repos": {"type": "array", "items": {"type": "string"}, "minItems": 1},
                        "path": {"type": "string", "description": "path glob"}}},
                    "refs": {"type": "array", "items": {"type": "string"}, "minItems": 1,
                             "description": "refs per repo, as search_code; default: every visible ref (refs/**)"},
                    "k": {"type": "integer", "minimum": 1, "maximum": MAX_K, "default": WHERE_DEFAULT_K},
                    "snapshot": snap,
                    "response_format": fmt,
                }),
                &["target"],
            ),
        ),
        def(
            "explain_query",
            "Explain query",
            "Explain how a search_code call would run: effective regex, gram plan, scope over \
             visible refs, class, budgets and candidate files (post-ACL). Takes \
             search_code's arguments.\nExample: {\"query\": \"foo.*bar\", \"regex\": true}"
                .into(),
            obj(search_props(), &["query"]),
        ),
    ]
}

/// A tool's output: the structured envelope and its text rendering.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    /// The envelope.
    pub structured: Value,
    /// Concise or detailed text.
    pub text: String,
    /// The text is the rendering of the whole envelope: the text cut
    /// ([`MAX_TEXT_BYTES`]) removed nothing, and nothing was left out of
    /// it to make it fit (a commit message shortened, further cuts not
    /// named).
    pub text_whole: bool,
}

/// The form of an answer a caller asked for: the text and the structured
/// envelope (every caller until now), or the text alone where the text
/// says all the agent needs (`Lanternfish-Answer: text` on `/mcp`,
/// [`text_alone`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AnswerForm {
    /// The text and the structured envelope.
    #[default]
    Both,
    /// The text alone, when [`text_alone`] holds.
    Text,
}

/// The request header that asks for [`AnswerForm::Text`] on `/mcp`.
pub const ANSWER_HEADER: &str = "lanternfish-answer";

impl AnswerForm {
    /// The form the values of [`ANSWER_HEADER`] ask for: one value, exactly
    /// `text`, is [`AnswerForm::Text`]; no value, any other value and more
    /// than one value are [`AnswerForm::Both`].
    pub fn of_header<'a>(mut values: impl Iterator<Item = &'a [u8]>) -> Self {
        match (values.next(), values.next()) {
            (Some(b"text"), None) => AnswerForm::Text,
            _ => AnswerForm::Both,
        }
    }

    /// The form `arm` answers in to a caller that asked for this one. A
    /// frozen arm's text is the one it had when it was frozen, without
    /// what the text has said since so that it may be sent alone
    /// ([`says_more`]): its answers keep both forms, as they had them.
    pub fn on(self, arm: crate::toolset::Arm) -> Self {
        if arm.is_frozen() {
            AnswerForm::Both
        } else {
            self
        }
    }
}

/// The tools whose concise text says what their envelope says, but for the
/// keys of [`TEXT_OMITS`].
pub const TEXT_ALONE_TOOLS: [&str; 12] = [
    "search_code",
    "glob",
    "read_file",
    "list_tree",
    "list_refs",
    "list_repos",
    "compare_revisions",
    "where_else",
    "explain_query",
    "lf_nav_definitions",
    "lf_nav_references",
    "lf_nav_outline",
];

/// Per tool (`*`: every tool's envelope), the keys of the JSON that the
/// concise text does not print, each with the reason. A key is named by its
/// path, `[]` for the rows of a list.
pub const TEXT_OMITS: &[(&str, &[(&str, &str)])] = &[
    (
        "*",
        &[
            (
                "exact_topk",
                "false exactly when the kind of cut is not k_limit, and the kind is printed",
            ),
            (
                "generation",
                "the snapshot token, which is printed, pins it",
            ),
            ("perm_as_of", "a date; its age is printed when above zero"),
            ("perm_source", "the same for every answer of a server"),
            (
                "rank",
                "the profile and version of a ranked answer; that it is ranked is printed",
            ),
            ("budget_profile", "the same for every answer of a server"),
        ],
    ),
    (
        "search_code",
        &[
            (
                "results[].indexed_commit",
                "the ref is printed; list_refs prints its commit",
            ),
            (
                "results[].match_count",
                "on a matches row the lines shown and the count of those left out are printed",
            ),
            ("results[].category", "what ranking read, not a place"),
            (
                "results[].spans",
                "sent only when the call asks, and then with the JSON",
            ),
        ],
    ),
    (
        "glob",
        &[(
            "results[].indexed_commit",
            "the ref is printed; list_refs prints its commit",
        )],
    ),
    (
        "list_tree",
        &[("results.entries[].size", "read_file prints a file's size")],
    ),
    (
        "list_refs",
        &[
            ("results.refs[].kind", "the ref's full name says it"),
            ("results.contains_commit", "the caller's own argument"),
        ],
    ),
    (
        "list_repos",
        &[(
            "results.repos[].host",
            "the first segment of the id, which is printed",
        )],
    ),
    (
        "compare_revisions",
        &[
            (
                "results.changes[].old_blob",
                "an object id; the path and status are printed",
            ),
            (
                "results.changes[].new_blob",
                "an object id; the path and status are printed",
            ),
        ],
    ),
    (
        "where_else",
        &[
            (
                "results.mode",
                "the caller's own argument; each row prints its match",
            ),
            (
                "results.occurrences[].indexed_commit",
                "the ref is printed; list_refs prints its commit",
            ),
        ],
    ),
    ("lf_nav_definitions", NAV_OMITS),
    ("lf_nav_references", NAV_OMITS),
    (
        "lf_nav_outline",
        &[
            (
                "results.indexed_commit",
                "the ref is printed; list_refs prints its commit",
            ),
            (
                "results.symbols[].col_end",
                "the line and the first column are printed",
            ),
        ],
    ),
];

/// [`TEXT_OMITS`] of `lf_nav_definitions` and `lf_nav_references`.
const NAV_OMITS: &[(&str, &str)] = &[
    (
        "results.results[].path_cut",
        "not printed: an answer with one is never sent as text alone",
    ),
    (
        "results.results[].col_end",
        "the line and the first column are printed",
    ),
    (
        "results.results[].grammar",
        "the tier and the role are printed",
    ),
    ("results.tiers_ran", "each row prints its tier"),
    ("results.counts.by_tier", "each row prints its tier"),
    ("results.counts.returned", "the number of rows in the text"),
    (
        "results.tool_order",
        "the same for every answer of the tool",
    ),
    ("results.roles_filter", "the caller's own argument"),
    ("results.imports_filter", "the caller's own argument"),
];

/// Whether the answer `o` of `tool` for `args` is sent as its text alone:
/// the caller asked for it, the tool is one of [`TEXT_ALONE_TOOLS`], and
/// the text is the concise one of the whole envelope. An answer that holds
/// what the text does not print is sent in both forms: one with match
/// spans, one over commits, and a nav answer with a cut path.
pub fn text_alone(form: AnswerForm, tool: &str, args: &Value, o: &ToolOutput) -> bool {
    let cut_path = |row: &Value| row["path_cut"] == json!(true);
    form == AnswerForm::Text
        && TEXT_ALONE_TOOLS.contains(&tool)
        && o.text_whole
        && format_of(args) != Format::Detailed
        && args.get("spans") != Some(&json!(true))
        && o.structured["order"] != crate::meta::ORDER_HISTORY
        && !(tool.starts_with("lf_nav_")
            && rows(&o.structured["results"]["results"])
                .iter()
                .any(cut_path))
}

/// The output of a hand-built envelope `structured` of `tool` for `args`,
/// as the default arm's agents get it. For tests of the text.
pub fn output_of(tool: &str, args: &Value, structured: Value) -> ToolOutput {
    output_on(crate::toolset::Arm::Default, tool, args, structured)
}

/// [`output_of`] as the agents of `arm` get it.
pub fn output_on(
    arm: crate::toolset::Arm,
    tool: &str,
    args: &Value,
    structured: Value,
) -> ToolOutput {
    let _text = match arm.is_lean() && matches!(asked_format(args), None | Some("grouped")) {
        true => TextOf::style(Style::Grouped),
        false => TextOf::arm(arm),
    };
    let (text, text_whole) = text_and_whole(tool, args, &structured, arm.offers_tree_cursor());
    ToolOutput {
        structured,
        text,
        text_whole,
    }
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

fn to_value<T: serde::Serialize>(v: &T) -> Result<Value, ToolError> {
    serde_json::to_value(v).map_err(|_| ToolError::internal())
}

fn asked_format(args: &Value) -> Option<&str> {
    args.get("response_format").and_then(Value::as_str)
}

/// Take `response_format` out of a lean agent's `args` where it is absent
/// or `grouped`, which no tool knows ([`Format`] is every arm's, and so are
/// the errors that name its values): whether the text is the grouped one.
/// The other two values stay in.
fn take_grouped(args: &mut Value) -> Result<bool, ToolError> {
    let Some(o) = args.as_object_mut() else {
        // No arguments, or none that parse.
        return Ok(true);
    };
    match o.get("response_format") {
        None => Ok(true),
        Some(Value::Null) => {
            o.remove("response_format");
            Ok(true)
        }
        Some(v) => match v.as_str() {
            Some("grouped") => {
                o.remove("response_format");
                Ok(true)
            }
            Some("concise" | "detailed") => Ok(false),
            _ => Err(ToolError::new(ErrorCode::InvalidArgument)
                .detail(format!(
                    "response_format must be \"grouped\", \"concise\" or \"detailed\", not {v}"
                ))
                .hint("see the tool's input schema")),
        },
    }
}

/// Take `cursor` out of `args`; `of` names where the answer had it.
fn take_cursor(args: &mut Value, of: &str) -> Result<Option<String>, ToolError> {
    match args.as_object_mut().and_then(|o| o.remove("cursor")) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(c)) => Ok(Some(c)),
        Some(_) => Err(ToolError::new(ErrorCode::InvalidArgument)
            .detail("cursor must be a string")
            .hint(format!("pass {of} of the previous answer as it was given"))),
    }
}

fn format_of(args: &Value) -> Format {
    match asked_format(args) {
        Some("detailed") => Format::Detailed,
        _ => Format::Concise,
    }
}

/// Call `tool` for `p`. Errors are tool errors (`isError` over MCP, a
/// status code over HTTP).
pub fn call(
    core: &Core,
    p: &Principal,
    tool: &str,
    args: &Value,
    cancel: CancelToken,
) -> Result<ToolOutput, ToolError> {
    call_as(core, p, tool, args, cancel, false)
}

/// The tools the web UI's pages call (design `web-ui.md` §15.1). The arm
/// (`--arm`) chooses what agents are offered; the UI's pages are the
/// server's own and call exactly these whatever the arm, through the same
/// dispatcher, visibility and log.
///
/// The nav tools (§16.3) are on the list only when the server has nav on
/// ([`crate::toolset::Toolset::has_nav`]); otherwise the UI's nav calls
/// are refused like any unknown tool. `lf_nav_outline` is on the default
/// arm's `tools/list` with nav on (D47 item 1) and on no evaluation arm's,
/// so agents' transports refuse it there.
/// `glob` and `explain_query` serve the file finder and the query help
/// page (§17).
pub const UI_TOOLS: [&str; 11] = [
    "search_code",
    "list_tree",
    "list_refs",
    crate::compare::TOOL,
    "read_file",
    "list_repos",
    "glob",
    "explain_query",
    "lf_nav_definitions",
    "lf_nav_references",
    crate::nav::OUTLINE,
];

/// The history tools the web UI's pages call:
/// `file_history` and `line_history` (the History tab) and `blame` (the
/// Blame view), plus the commit list and detail tools. Allowed only when the server serves
/// history ([`crate::toolset::Toolset::has_history`]); otherwise refused
/// like any unknown tool. Kept out of [`UI_TOOLS`], whose names are in
/// every server's tool metrics: with history off nothing about the
/// server changes.
pub const UI_HISTORY_TOOLS: [&str; 5] = [
    crate::history::FILE_HISTORY,
    crate::history::LINE_HISTORY,
    crate::history::BLAME,
    crate::history::LIST_COMMITS,
    crate::history::READ_COMMIT,
];

/// The admission class of a call on this server (history S5 review S-L3):
/// the one place admission and the HTTP layer's refusal metrics and query
/// log read it, so a logged class is always the class the cap used.
pub(crate) fn admission_class(core: &Core, tool: &str, args: &Value) -> crate::admission::Class {
    crate::admission::call_class_with_history(tool, args, core.toolset().has_history())
}

/// [`call`], gated by [`UI_TOOLS`] and [`UI_HISTORY_TOOLS`] when `ui` (the
/// web UI's transport), else by the arm's toolset.
pub fn call_as(
    core: &Core,
    p: &Principal,
    tool: &str,
    args: &Value,
    cancel: CancelToken,
    ui: bool,
) -> Result<ToolOutput, ToolError> {
    call_in_form(core, p, tool, args, cancel, ui, AnswerForm::Both)
}

/// [`call_as`] for a caller that asked for `form`. The transport leaves the
/// envelope out ([`text_alone`]); a fitted page ([`crate::page`]) holds
/// the rows that fit in the form that is sent.
pub fn call_in_form(
    core: &Core,
    p: &Principal,
    tool: &str,
    args: &Value,
    cancel: CancelToken,
    ui: bool,
    form: AnswerForm,
) -> Result<ToolOutput, ToolError> {
    let answer = call_checked(core, p, tool, args, cancel, ui, form);
    if ui {
        // The UI's own calls are no arm's: their errors stay as raised.
        return answer;
    }
    // A hint names only tools the calling arm lists.
    answer.map_err(|e| core.toolset().word_for_arm(e))
}

/// [`call_in_form`] with every error as the code raised it.
fn call_checked(
    core: &Core,
    p: &Principal,
    tool: &str,
    args: &Value,
    cancel: CancelToken,
    ui: bool,
    form: AnswerForm,
) -> Result<ToolOutput, ToolError> {
    let set = core.toolset();
    // A frozen arm's texts are measured and written without what the text
    // has said since it was frozen ([`says_more`]), for the whole call.
    let _text = TextOf::arm(set.arm());
    let allowed = if ui {
        (UI_TOOLS.contains(&tool) && (!tool.starts_with("lf_nav_") || set.has_nav()))
            || (UI_HISTORY_TOOLS.contains(&tool) && set.has_history())
    } else {
        set.contains(tool)
    };
    if !allowed {
        return Err(ToolError::new(ErrorCode::UnknownTool)
            .detail(format!("no tool {tool:?}"))
            .hint(format!("tools: {}", set.names().join(", "))));
    }
    // R92 (design `r92-on-incomplete.md`): `on_incomplete` on the default
    // arm's agent transports. Taken out and resolved here, from the
    // arguments and the configuration only, before admission and any
    // index work; the tool then runs on the rest exactly as before. Every
    // evaluation arm parses the arguments as before (so `on_incomplete`
    // there is the unknown field it always was) and ignores the
    // deployment default; the web UI's calls never take it.
    let (rest, strict) = if !ui && set.arm().offers_on_incomplete() {
        let mut rest = args.clone();
        let asked = crate::on_incomplete::take(&mut rest)?;
        let mode = crate::on_incomplete::resolve(&core.on_incomplete_policy(), asked)?;
        (Some(rest), mode == crate::zoekt_api::PartialMode::Error)
    } else {
        (None, false)
    };
    // The lean arm's agents get the grouped text unless they ask for one of
    // the other two, for the whole call: what measures a page and what
    // writes it. Every other call parses `response_format` as before.
    let lean = !ui && set.arm().is_lean();
    let (rest, grouped) = if lean {
        let mut rest = rest.unwrap_or_else(|| args.clone());
        let grouped = take_grouped(&mut rest)?;
        (Some(rest), grouped)
    } else {
        (rest, false)
    };
    let _grouped = grouped.then(|| TextOf::style(Style::Grouped));
    let args = rest.as_ref().unwrap_or(args);
    // `context` is offered on the default arm only (web-ui.md §16.2): the
    // evaluation arms are frozen, so an agent there gets the refusal its
    // schema implies. The UI's own calls carry it on every arm.
    if !ui
        && !set.arm().has_list_repos()
        && matches!(tool, "search_code" | "explain_query")
        && args.get("context").is_some_and(|c| c != &json!(0))
    {
        return Err(ToolError::new(ErrorCode::InvalidArgument)
            .detail("context is not offered on this server's tool set")
            .hint("see the tool's input schema"));
    }
    // `order` likewise (ranking §8.6): the evaluation arms serve one order
    // each (`search_ranked1` ranked, the others canonical), so an agent
    // there gets the refusal its schema implies, whatever the value. The
    // UI's own calls may carry it on every arm.
    if !ui
        && !set.arm().offers_order()
        && matches!(tool, "search_code" | "explain_query")
        && args.get("order").is_some()
    {
        return Err(ToolError::new(ErrorCode::InvalidArgument)
            .detail("order is not offered on this server's tool set")
            .hint("see the tool's input schema"));
    }
    // The nav cursors (D47 item 3) likewise: the default arm's and the
    // UI's. An evaluation arm's agent gets the refusal its schema implies,
    // before any lease, and its answers never carry one.
    let nav_paging = ui || set.arm().offers_nav_extras();
    // The `sym:` refusal points to `lf_nav_definitions` where an agent is
    // offered it (backlog R15): the default arm with nav on, agents'
    // transports. Every evaluation arm, nav off and the UI's own calls keep
    // the parser's hint byte for byte.
    let nav_sym = |e: ToolError| {
        if !ui && set.has_nav() && set.arm().offers_nav_extras() {
            crate::nav::sym_refusal_with_nav(e)
        } else {
            e
        }
    };
    // `search_code`'s cursor likewise (the default arm and the UI).
    let search_paging = ui || set.arm().offers_search_cursor();
    // `list_tree`'s cursor (lane `list-tree-cursor`): the default arm's
    // agent transports only. Every evaluation arm parses the arguments
    // exactly as before, so `cursor` there is the unknown field it always
    // was.
    // TODO(web): the UI's `/tree` page would follow `results.cursor` to a
    // next page of a capped directory (web-ui.md §15.4, §15.9 Q2). It is
    // not offered to the UI's calls yet: `web/view.rs`'s `TreeListing`
    // refuses unknown fields, so a capped listing with `cursor` would
    // render the page's error. Offer it with `ui` once the view accepts
    // `cursor` and `before`.
    let tree_paging = !ui && set.arm().offers_tree_cursor();
    // On the same transports a page of `compare_revisions` and of the
    // history tools holds the rows its text holds, so its cursor continues
    // after the last row the agent read.
    let text_args = tree_paging.then_some(args);
    // One page of an answer fits the client's limit in the form it is sent
    // in ([`crate::page`]): the agent transports of every arm that is not
    // a frozen copy. A frozen arm and the UI's calls answer as before.
    let page: Option<crate::page::Asked<'_>> =
        (!ui && set.arm().frozen_copy().is_none()).then_some((args, form));
    if !nav_paging && tool.starts_with("lf_nav_") && args.get("cursor").is_some() {
        return Err(ToolError::new(ErrorCode::InvalidArgument)
            .detail(crate::nav::NO_CURSOR)
            .hint("see the tool's input schema"));
    }
    // The caller's in-flight cap (D46 item 1), after the gate above so an
    // unserved name answers the same at any load, and before any work.
    // Held until the answer is rendered; released on every exit. The web
    // UI's calls count apart from the principal's agents (`Surface`).
    let surface = if ui {
        crate::admission::Surface::Ui
    } else {
        crate::admission::Surface::Agent
    };
    let _slot = core
        .in_flight()
        .admit(&p.id, surface, admission_class(core, tool, args))?;
    let history = if set.has_history() && matches!(tool, "search_code" | "explain_query") {
        crate::history::search::request(tool, args).map_err(nav_sym)?
    } else {
        None
    };
    if let Some(history) = history {
        // R130: the page says which of its `budget` entries its cursor
        // continues; error mode reads those as the page boundary.
        // A page of it is fitted like every other page of `search_code`.
        let (structured, continuation) = history.run(core, p, tool, &cancel, text_args, page)?;
        if strict {
            refuse_incomplete(core, p, &structured, Some(&continuation))?;
        }
        let (text, text_whole) = text_and_whole(tool, args, &structured, tree_paging);
        return Ok(ToolOutput {
            structured,
            text,
            text_whole,
        });
    }
    let structured = match tool {
        // The default arm's and the UI's calls page (`cursor`); every
        // evaluation arm's agent transport parses the arguments exactly as
        // before, so `cursor` there is the unknown field it always was.
        "search_code" if search_paging => {
            let mut rest = args.clone();
            let cursor = take_cursor(&mut rest, "the cursor")?;
            // `rank_eval` (ranking design §7.8, evaluation variants): taken
            // out and served only where the operator turned it on, on the
            // default arm, from an agent transport. Everywhere else it
            // stays in and is refused below as any unknown argument is.
            let rank_eval = if !ui && set.arm().offers_order() && core.rank_config().eval_variants {
                match rest.as_object_mut().and_then(|o| o.remove("rank_eval")) {
                    None => None,
                    Some(v) => Some(
                        serde_json::from_value::<crate::rank::EvalVariant>(v).map_err(|e| {
                            ToolError::new(ErrorCode::InvalidArgument)
                                .detail(format!("rank_eval: {e}"))
                                .hint("rank_eval: {\"weights\": ..., \"score\": ..., \"profile\": ...}")
                        })?,
                    ),
                }
            } else {
                None
            };
            // `spans` (lane `list-tree-cursor`): taken out on the default
            // arm's agent transports only; everywhere else it stays in and
            // is refused as any unknown argument is.
            // TODO(web): `/search` would mark each shown line from these
            // spans instead of recomputing them (`web/spans.rs`; web-ui.md
            // Q5, OD9), exact on cut and non-UTF-8 lines. The UI's calls
            // do not send `spans` yet: `web/view.rs`'s `MatchRow` refuses
            // unknown fields. Take it out for `ui` too once the view
            // accepts `spans`.
            let spans = if !ui && set.arm().offers_match_spans() {
                match rest.as_object_mut().and_then(|o| o.remove("spans")) {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(b)) => b,
                    Some(_) => {
                        return Err(ToolError::new(ErrorCode::InvalidArgument)
                            .detail("spans must be a boolean")
                            .hint("see the tool's input schema"));
                    }
                }
            } else {
                false
            };
            let paging = crate::search_code::Paging {
                cursor,
                text_args: (!ui).then(|| args.clone()),
                form,
                // The default arm's agent transports (`search_paging`
                // without `ui`). TODO(web): the UI's calls get no budget
                // page's cursor yet.
                budget_cap: !ui,
                // The lean arm's default, where the call says nothing: a
                // null asks for every line.
                lines_per_file: (lean && args.get("lines_per_file").is_none())
                    .then_some(crate::search_code::LEAN_LINES_PER_FILE),
                count_scope: grouped,
            };
            let mut a = parse::<SearchCodeArgs>(&rest)?;
            a.rank_eval = rank_eval;
            a.spans = spans;
            to_value(&search_code_paged(core, p, &a, cancel, Some(&paging)).map_err(nav_sym)?)?
        }
        "search_code" => to_value(
            &search_code_fitted(core, p, &parse::<SearchCodeArgs>(args)?, cancel, page)
                .map_err(nav_sym)?,
        )?,
        // The lean arm's agents page (`cursor`); everywhere else it stays
        // in the arguments, the unknown field it always was.
        "glob" if lean => {
            let mut rest = args.clone();
            let paging = GlobPaging {
                cursor: take_cursor(&mut rest, "the cursor")?,
                count_scope: grouped,
            };
            to_value(&glob_paged(
                core,
                p,
                &parse::<GlobArgs>(&rest)?,
                &cancel,
                page,
                Some(&paging),
            )?)?
        }
        "glob" => to_value(&glob_paged(
            core,
            p,
            &parse::<GlobArgs>(args)?,
            &cancel,
            page,
            None,
        )?)?,
        "list_tree" if tree_paging => {
            let mut rest = args.clone();
            let cursor = take_cursor(&mut rest, "results.cursor")?;
            let paging = TreePaging {
                cursor,
                text_args: Some(args.clone()),
                form,
                no_cursor: false,
            };
            to_value(&list_tree_paged(
                core,
                p,
                &parse::<ListTreeArgs>(&rest)?,
                Some(&paging),
            )?)?
        }
        // A live evaluation arm has no cursor: its page is fitted and
        // names what the listing always named.
        "list_tree" if page.is_some() => {
            let paging = TreePaging {
                cursor: None,
                text_args: Some(args.clone()),
                form,
                no_cursor: true,
            };
            to_value(&list_tree_paged(
                core,
                p,
                &parse::<ListTreeArgs>(args)?,
                Some(&paging),
            )?)?
        }
        "list_tree" => to_value(&list_tree(core, p, &parse::<ListTreeArgs>(args)?)?)?,
        "read_file" => to_value(&read_file_fitted(
            core,
            p,
            &parse::<ReadFileArgs>(args)?,
            page,
        )?)?,
        "list_refs" => to_value(&list_refs_fitted(
            core,
            p,
            &parse::<ListRefsArgs>(args)?,
            &cancel,
            page,
        )?)?,
        "list_repos" => to_value(&crate::list_repos::list_repos_fitted(
            core,
            p,
            &parse::<crate::list_repos::ListReposArgs>(args)?,
            &cancel,
            page,
        )?)?,
        "explain_query" => to_value(
            &explain_query(core, p, &parse::<SearchCodeArgs>(args)?, &cancel).map_err(nav_sym)?,
        )?,
        "where_else" => to_value(&where_else_fitted(
            core,
            p,
            &parse::<WhereArgs>(args)?,
            cancel,
            page,
        )?)?,
        "compare_revisions" => {
            let a = if ui {
                let mut rest = args.clone();
                let path = rest.as_object_mut().and_then(|o| o.remove("path"));
                let mut compare: CompareArgs = parse(&rest)?;
                if let Some(value) = path.filter(|v| !v.is_null()) {
                    compare.literal_path = Some(parse(&value)?);
                }
                compare
            } else {
                parse(args)?
            };
            to_value(&compare_revisions_paged(
                core, p, &a, &cancel, text_args, page,
            )?)?
        }
        t if t.starts_with("lf_deps_") => match set.deps() {
            Some(db) if set.arm().is_union() && crate::deps_union::extends(t) => {
                crate::deps_union::call(core, db, p, t, args, cancel)?
            }
            Some(db) if set.arm().is_followup() && crate::deps_followup::extends(t) => {
                crate::deps_followup::call(core, db, p, t, args)?
            }
            Some(db) => crate::deps::call(core, db, p, t, args)?,
            None => return Err(ToolError::internal()),
        },
        crate::claims::NAME => crate::claims::call(core, set.deps(), p, args, cancel)?,
        crate::sets::NAME => crate::sets::call(core, set.deps(), p, args, cancel)?,
        // The UI's, and the default arm's with nav on (D47 item 1).
        crate::nav::OUTLINE => to_value(&crate::nav::outline(core, p, args, nav_paging)?)?,
        crate::history::FILE_HISTORY => to_value(&crate::history::file_history(
            core,
            p,
            args,
            text_args.is_some(),
        )?)?,
        crate::history::BLAME => {
            to_value(&crate::history::blame(core, p, args, text_args.is_some())?)?
        }
        crate::history::LINE_HISTORY => to_value(&crate::history::line_history(
            core,
            p,
            args,
            text_args.is_some(),
        )?)?,
        crate::history::LIST_COMMITS => to_value(&crate::history::list_commits_with_cancel(
            core,
            p,
            args,
            &cancel,
            text_args.is_some(),
        )?)?,
        crate::history::READ_COMMIT => to_value(&crate::history::read_commit(
            core,
            p,
            args,
            &cancel,
            text_args.is_some(),
        )?)?,
        t if t.starts_with("lf_nav_") => {
            // `from` and `imports` are the default arm's: elsewhere they
            // are the unknown fields they always were.
            if !set.arm().offers_import_labels() {
                crate::nav::refuse_import_labels(args)?;
            }
            crate::nav::call(core, set.deps(), p, t, args, cancel, nav_paging)?
        }
        _ => {
            return Err(ToolError::new(ErrorCode::UnknownTool)
                .detail(format!("no tool {tool:?}"))
                .hint(format!("tools: {}", TOOL_NAMES.join(", "))));
        }
    };
    if strict {
        refuse_incomplete(core, p, &structured, None)?;
    }
    let (text, text_whole) = text_and_whole(tool, args, &structured, tree_paging);
    Ok(ToolOutput {
        structured,
        text,
        text_whole,
    })
}

/// Error mode (R92): [`crate::on_incomplete::check`] over the finished
/// answer. A refused page's cursor was minted by the tool but is never
/// handed out, so it is forgotten (review nit 1). The work and the
/// answer are the same whatever the caller can see, so this is too.
fn refuse_incomplete(
    core: &Core,
    p: &Principal,
    structured: &Value,
    continuation: Option<&crate::on_incomplete::Continuation>,
) -> Result<(), ToolError> {
    crate::on_incomplete::check_page(structured, continuation).inspect_err(|_| {
        for c in [&structured["cursor"], &structured["results"]["cursor"]] {
            if let Some(c) = c.as_str() {
                core.forget_cursor(p, c);
            }
        }
    })
}

/// The text of `tool`'s answer `structured` (the envelope) for `args`'
/// `response_format`, capped to [`MAX_TEXT_BYTES`].
///
/// Naming further cuts (`truncation_reason.also`) takes nothing else out of
/// the text: when it does not fit with them, it is the text without them,
/// and if that is cut too, its facts name them in the room the cut leaves.
///
/// `whole_rows`: a cut text of a tool that [`continues_after_a_row`] ends
/// after a whole row and names it. The default arm's agents get that; the
/// evaluation arms keep the texts they were measured with.
///
/// With it, whether the text is the whole envelope's
/// ([`ToolOutput::text_whole`]).
fn text_and_whole(
    tool: &str,
    args: &Value,
    structured: &Value,
    whole_rows: bool,
) -> (String, bool) {
    let detailed = format_of(args) == Format::Detailed;
    let short = with_short_message(tool, args, structured);
    let shortened = matches!(short, std::borrow::Cow::Owned(_));
    let structured = short.as_ref();
    // The grouped text that fits is the one measured.
    if grouped_text() && !detailed {
        let body = concise_for(tool, args, structured);
        let facts = facts(tool, args, structured, false);
        if body.len() + 1 + facts.len() <= MAX_TEXT_BYTES {
            return (format!("{body}\n{facts}"), !shortened);
        }
    }
    let text = |v: &Value| {
        let body = if detailed {
            serde_json::to_string_pretty(v).unwrap_or_default()
        } else {
            concise_for(tool, args, v)
        };
        let text_cut = !text_fits(tool, args, v);
        let facts = facts(tool, args, v, text_cut);
        match (text_cut && grouped_text() && !detailed)
            .then(|| cut_lone_row(tool, args, v, &facts))
            .flatten()
        {
            Some(text) => text,
            None => cap_text(body, &facts, detailed),
        }
    };
    let by_row = continues_after_a_row(tool).filter(|_| whole_rows);
    if text_fits(tool, args, structured) {
        return (text(structured), !shortened);
    }
    (cut_text(tool, args, structured, by_row, &text), false)
}

/// The grouped text of a `search_code` answer whose one row is longer than
/// a text: as many of its lines as fit, and a header that counts those.
/// `None` where that is not the answer ([`crate::lean_text::fewer_lines`]).
fn cut_lone_row(tool: &str, args: &Value, v: &Value, facts: &str) -> Option<String> {
    if tool != "search_code" {
        return None;
    }
    let facts = capped_facts(facts);
    let room = MAX_TEXT_BYTES.saturating_sub(facts.len() + TRUNCATED.len() + 1);
    let fits = |v: &Value| concise_for(tool, args, v).len() <= room;
    let short = crate::lean_text::fewer_lines(v, fits)?;
    let body = concise_for(tool, args, &short);
    Some(format!("{body}{TRUNCATED}\n{facts}"))
}

/// The text of an answer that does not fit [`MAX_TEXT_BYTES`] whole.
fn cut_text(
    tool: &str,
    args: &Value,
    structured: &Value,
    by_row: Option<(&'static str, &'static str)>,
    text: &dyn Fn(&Value) -> String,
) -> String {
    let detailed = format_of(args) == Format::Detailed;
    if structured["truncation_reason"]["also"].is_null() {
        return match by_row {
            Some(keys) => cut_after_a_row(tool, args, structured, detailed, keys),
            None => text(structured),
        };
    }
    let mut plain = structured.clone();
    if let Some(t) = plain["truncation_reason"].as_object_mut() {
        t.remove("also");
    }
    if text_fits(tool, args, &plain) {
        return text(&plain);
    }
    if let Some(keys) = by_row {
        return cut_after_a_row(tool, args, structured, detailed, keys);
    }
    let out = text(&plain);
    let (short, full) = (
        facts(tool, args, &plain, true),
        facts(tool, args, structured, true),
    );
    match out.strip_suffix(short.as_str()) {
        Some(body) if body.len() + full.len() <= MAX_TEXT_BYTES => format!("{body}{full}"),
        _ => out,
    }
}

/// Most bytes of a commit message in one text, as shown.
const MAX_MESSAGE_TEXT: usize = 16 << 10;

/// Most bytes of its first line in the text of a later page.
const MAX_FIRST_LINE_TEXT: usize = 1 << 10;

/// `read_commit`'s answer as its text shows it. A long message leaves room
/// for the changed files: the first page has its first
/// [`MAX_MESSAGE_TEXT`] bytes, up to the end of a line, and says how many
/// are left out; a later page has its first line only. The structured
/// answer keeps the message whole. Applied twice, it changes nothing more.
fn with_short_message<'a>(tool: &str, args: &Value, v: &'a Value) -> std::borrow::Cow<'a, Value> {
    use std::borrow::Cow;
    let Some(message) = v["results"]["message"].as_str() else {
        return Cow::Borrowed(v);
    };
    if tool != crate::history::READ_COMMIT {
        return Cow::Borrowed(v);
    }
    let later = args.get("cursor").is_some_and(Value::is_string);
    let detailed = format_of(args) == Format::Detailed;
    let size = |t: &str| {
        if detailed {
            // Its newline is two bytes there; the quotes make up for it.
            serde_json::to_string(t).map_or(usize::MAX / 2, |t| t.len())
        } else {
            // The indent and the newline.
            crate::meta::one_line(t).len() + 5
        }
    };
    let (max_lines, max) = if later {
        (1, MAX_FIRST_LINE_TEXT)
    } else {
        (usize::MAX, MAX_MESSAGE_TEXT)
    };
    let (mut end, mut used) = (0, 0);
    for line in message.split_inclusive('\n').take(max_lines) {
        used += size(line.strip_suffix('\n').unwrap_or(line));
        if used > max {
            break;
        }
        end += line.len();
    }
    if end == 0 {
        // The first line alone is longer: as much of it as fits.
        used = size("");
        for c in message.chars().take_while(|c| *c != '\n') {
            used += size(c.encode_utf8(&mut [0; 4])) - size("");
            if used > max {
                break;
            }
            end += c.len_utf8();
        }
    }
    if end == message.len() {
        return Cow::Borrowed(v);
    }
    let kept = message[..end].strip_suffix('\n').unwrap_or(&message[..end]);
    let note = if later {
        AT_FIRST_PAGE.to_owned()
    } else {
        let left = message.len() - end;
        format!("{AT_CUT}{left} more bytes of the message (structuredContent has them)")
    };
    let mut short = v.clone();
    short["results"]["message"] = json!(kept);
    short["results"]["message_note"] = json!(note);
    Cow::Owned(short)
}

/// The tools whose next page starts after a row the reader names, not at a
/// cursor: the field of the rows, and that of the value to pass.
fn continues_after_a_row(tool: &str) -> Option<(&'static str, &'static str)> {
    match tool {
        "read_file" => Some(("lines", "next_offset")),
        "list_repos" => Some(("repos", "next_after")),
        _ => None,
    }
}

/// The text of an answer of [`continues_after_a_row`] that does not fit
/// [`MAX_TEXT_BYTES`]. It ends after a whole row, and the value under the
/// cut continues after that row; the structured answer's own value may be
/// many rows further on.
fn cut_after_a_row(
    tool: &str,
    args: &Value,
    v: &Value,
    detailed: bool,
    (rows_key, next_key): (&str, &str),
) -> String {
    let all = rows(&v["results"][rows_key]);
    // The line that names the value to pass after the first `shown` rows.
    let next_line = |shown: usize| {
        let next = match (all.get(shown), tool) {
            (None, _) => &v["results"][next_key],
            (Some(row), "read_file") => &row[0],
            (Some(_), _) => &all[shown.max(1) - 1]["repo"],
        };
        match next {
            Value::Null => String::new(),
            Value::String(id) => format!("{AT_NEXT_AFTER}{}\n", crate::meta::one_line(id)),
            n => format!("{AT_NEXT_OFFSET}{n}\n"),
        }
    };
    let (body, ends) = if detailed {
        // Without its own value, which names another row than the text's.
        let mut v = v.clone();
        if let Some(r) = v["results"].as_object_mut() {
            r.remove(next_key);
        }
        pretty_rows(v, rows_key)
    } else {
        let body = concise(tool, v);
        // A row is one line, after the header of `read_file`.
        let header = usize::from(tool == "read_file");
        let ends = body.match_indices('\n').map(|(at, _)| at);
        let ends = ends.chain([body.len()]).skip(header).take(all.len());
        let ends = ends.collect();
        (body, ends)
    };
    // The facts as `cap_text` keeps them, with the longest line to continue
    // at, so the right one always has room.
    let end = facts(tool, args, v, true);
    let longest = (1..=all.len()).map(|n| next_line(n).len()).max();
    let room = MAX_TEXT_BYTES
        .saturating_sub(longest.unwrap_or(0) + capped_facts(&end).len() + TRUNCATED.len() + 1);
    let shown = ends.partition_point(|&end| end <= room);
    let kept = match shown.checked_sub(1) {
        Some(last) => body[..ends[last]].to_owned(),
        // One row longer than the text is cut, and the next one follows it.
        None => truncate_at(&body, room),
    };
    let next = next_line(shown.max(1));
    format!("{kept}{TRUNCATED}\n{next}{}", capped_facts(&end))
}

/// `v` as pretty JSON, and where each row of its list `results[key]` ends
/// in it, wherever in the object the list stands.
fn pretty_rows(mut v: Value, key: &str) -> (String, Vec<usize>) {
    let pretty = |v: &Value| serde_json::to_string_pretty(v).unwrap_or_default();
    let body = pretty(&v);
    let all = match v["results"].get_mut(key) {
        Some(Value::Array(all)) => std::mem::take(all),
        _ => return (body, Vec::new()),
    };
    // The two texts part after the bracket that opens the list.
    let same = |(a, b): &(u8, u8)| a == b;
    let mut at = body
        .bytes()
        .zip(pretty(&v).bytes())
        .take_while(same)
        .count();
    let mut ends = Vec::with_capacity(all.len());
    for (i, row) in all.iter().enumerate() {
        // A comma, and a line break with the indent of a row.
        let row = pretty(row);
        at += usize::from(i > 0) + 7 + row.len() + 6 * row.matches('\n').count();
        ends.push(at);
    }
    (body, ends)
}

/// How many of a page's `len` rows its text holds whole ([`text_fits`]),
/// at least one so that every page moves on, and whether that text fits.
/// `fits`: does the text of the page cut to its first `n` rows fit?
pub(crate) fn rows_that_fit(len: usize, fits: impl Fn(usize) -> bool) -> (usize, bool) {
    if fits(len) {
        return (len, true);
    }
    // The text grows with the rows.
    let (mut lo, mut hi) = (1usize, len.saturating_sub(1).max(1));
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let n = lo.min(len);
    (n, fits(n))
}

/// Added to the hint of a page whose one row is longer than the text: the
/// page is cut, and its cursor moves on.
pub(crate) const ONE_ROW_CUT: &str = "; this page has one row and its text is cut \
     (structuredContent has all of it), the next page starts after that row";

/// [`ONE_ROW_CUT`] for a page that another one follows.
pub(crate) fn say_one_row_cut(t: &mut Option<crate::meta::TruncationReason>) {
    if let Some(hint) = t.as_mut().and_then(|t| t.hint.as_mut()) {
        hint.push_str(ONE_ROW_CUT);
    }
}

/// Whether [`call`]'s text of the envelope `structured` fits
/// [`MAX_TEXT_BYTES`] whole, so the text cut ([`cap_text`]) removes
/// nothing. The deps experiment arms shrink their sections until it does,
/// so what they add always reaches the agent.
pub(crate) fn text_fits(tool: &str, args: &Value, structured: &Value) -> bool {
    text_len(tool, args, structured) <= MAX_TEXT_BYTES
}

/// The bytes one more commit row of `tool` adds to the text of its answer.
/// The page says that its rows are commits, or their subjects are not shown.
pub(crate) fn row_text_len(tool: &str, args: &Value, row: &Value) -> usize {
    let page = |rows: &[&Value]| json!({"order": crate::meta::ORDER_HISTORY, "results": rows});
    let len = |v: Value| match format_of(args) {
        Format::Detailed => serde_json::to_string_pretty(&v).map_or(MAX_TEXT_BYTES, |t| t.len()),
        Format::Concise => concise(tool, &v).len(),
    };
    len(page(&[row, row])) - len(page(&[row]))
}

/// The bytes the entry `s` adds to the text of an answer that has another.
pub(crate) fn entry_text_len(args: &Value, s: &crate::meta::Skipped) -> usize {
    let len = |v: Value| match format_of(args) {
        Format::Detailed => serde_json::to_string_pretty(&v).map_or(MAX_TEXT_BYTES, |t| t.len()),
        // (A history answer's, which are the same for every tool.)
        Format::Concise => facts("", args, &v, false).len(),
    };
    len(json!({"skipped": [s, s]})) - len(json!({"skipped": [s]}))
}

pub(crate) fn text_len(tool: &str, args: &Value, structured: &Value) -> usize {
    let short = with_short_message(tool, args, structured);
    let structured = short.as_ref();
    match format_of(args) {
        Format::Detailed => {
            serde_json::to_string_pretty(structured).map_or(usize::MAX, |t| t.len())
        }
        Format::Concise => {
            let facts = facts(tool, args, structured, false);
            concise_for(tool, args, structured).len() + 1 + facts.len()
        }
    }
}

/// [`text_len`] for the page fit ([`crate::page`]). In the grouped text the
/// rows of a page are counted as if each file were written out, so that a
/// page holds the same rows whether or not some of them read the same. What
/// is sent is never longer ([`crate::lean_text`]).
pub(crate) fn page_text_len(tool: &str, args: &Value, structured: &Value) -> usize {
    let _in_full = grouped_text().then(|| TextOf::style(Style::GroupedInFull));
    text_len(tool, args, structured)
}

/// The text of an error result.
pub fn error_text(e: &ToolError) -> String {
    serde_json::to_string(&e.to_json()).unwrap_or_default()
}

const TRUNCATED: &str = "\n… (text truncated; structuredContent has the full answer)";

/// Cut `body` to fit [`MAX_TEXT_BYTES`] together with `facts` (the
/// envelope facts an agent must not miss: completeness, skipped[], the
/// snapshot token), which always survive. Concise text ends with the
/// facts; detailed text (JSON, which holds them already) gets them
/// appended only when it is cut.
fn cap_text(body: String, facts: &str, detailed: bool) -> String {
    let whole = if detailed {
        body.len()
    } else {
        body.len() + 1 + facts.len()
    };
    if whole <= MAX_TEXT_BYTES {
        return if detailed {
            body
        } else {
            format!("{body}\n{facts}")
        };
    }
    let facts = capped_facts(facts);
    let room = MAX_TEXT_BYTES.saturating_sub(facts.len() + 2 * TRUNCATED.len() + 1);
    let mut out = truncate_at(&body, room);
    out.push_str(TRUNCATED);
    out.push('\n');
    out.push_str(&facts);
    out
}

/// `facts` in at most half the text. The snapshot token is the last fact
/// and always survives whole.
fn capped_facts(facts: &str) -> String {
    match facts.rsplit_once('\n') {
        Some((head, snap)) => format!("{}\n{snap}", truncate_at(head, MAX_TEXT_BYTES / 2)),
        None => truncate_at(facts, MAX_TEXT_BYTES / 2),
    }
}

/// `t` cut at a character boundary to at most `max` bytes, with the
/// truncation marker when cut. A character that is written out
/// ([`written_out_across`]) counts as one: it is whole or not there.
fn truncate_at(t: &str, max: usize) -> String {
    if t.len() <= max {
        return t.to_string();
    }
    let end = cut_at(t, max.saturating_sub(TRUNCATED.len()));
    let mut out = t[..end].to_string();
    out.push_str(TRUNCATED);
    out
}

/// Where to cut `t` to at most `max` bytes of its own: at a character
/// boundary, and not inside a character that is written out.
pub(crate) fn cut_at(t: &str, max: usize) -> usize {
    let mut end = max.min(t.len());
    while !t.is_char_boundary(end) {
        end -= 1;
    }
    written_out_across(t.as_bytes(), end).unwrap_or(end)
}

/// Where a character written `U+XXXX` (up to six digits, [`leading_name`])
/// or `\uXXXX` starts that a cut of `t` at `end` would go through.
fn written_out_across(t: &[u8], end: usize) -> Option<usize> {
    let digits = |s: &[u8], most: usize, digit: fn(&u8) -> bool| {
        s.iter().take(most).take_while(|b| digit(b)).count()
    };
    (end.saturating_sub(7)..end).find(|&at| {
        let n = match &t[at..] {
            [b'U', b'+', s @ ..] => digits(s, 6, |b| matches!(b, b'0'..=b'9' | b'A'..=b'F')),
            [b'\\', b'u', s @ ..] => digits(s, 4, u8::is_ascii_hexdigit),
            _ => return false,
        };
        n >= 4 && end < at + 2 + n
    })
}

pub(crate) fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

pub(crate) fn n(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}

pub(crate) fn rows(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

use crate::meta::starts::*;
use crate::meta::{LOSSY_NOTE, Lines, leading_name, one_line_json};

/// What a `cut_lines` note says.
pub(crate) const LINE_CUT_NOTE: &str = "the line byte budget";

/// The concise rendering of the rows: readable `repo@ref:path:line` ids.
/// [`facts`] follow them. File content is shown as it is, each line after
/// its path or number, or inside a patch; everything else is one printable
/// line per row ([`Lines`]).
fn concise(tool: &str, env: &Value) -> String {
    concise_for(tool, &Value::Null, env)
}

thread_local! {
    /// How the texts made on this thread are written ([`TextOf`]).
    static STYLE: std::cell::Cell<Style> = const { std::cell::Cell::new(Style::Live) };
}

/// The style of the concise text. (A detailed text is the JSON in each.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    /// A frozen arm's: the text it had when it was frozen ([`says_more`]).
    Frozen,
    /// Every other arm's.
    Live,
    /// The lean arm's agents', unless they ask for another format
    /// ([`crate::lean_text`]).
    Grouped,
    /// [`Style::Grouped`] with every file written out, also where some read
    /// the same: what a page is cut by ([`page_text_len`]). Never sent.
    GroupedInFull,
}

fn grouped_text() -> bool {
    matches!(STYLE.get(), Style::Grouped | Style::GroupedInFull)
}

/// While it lives, the texts made on this thread are those of one arm: a
/// call is answered on one thread, and what measures its text
/// ([`text_len`], from any module) and what writes it agree without being
/// told the arm. Dropped, the thread makes the texts it made before.
pub(crate) struct TextOf {
    was: Style,
}

impl TextOf {
    /// The texts of `arm`.
    pub(crate) fn arm(arm: crate::toolset::Arm) -> Self {
        Self::style(if arm.is_frozen() {
            Style::Frozen
        } else {
            Style::Live
        })
    }

    fn style(style: Style) -> Self {
        Self {
            was: STYLE.replace(style),
        }
    }
}

impl Drop for TextOf {
    fn drop(&mut self) {
        STYLE.set(self.was);
    }
}

/// Whether the concise text says what it has said since the text may be
/// sent alone ([`text_alone`]): the commit and the size in the head lines
/// of `list_tree` and `read_file`, the count of `where_else`'s
/// occurrences, a cut path, the kind of a `glob` row and of a `list_tree`
/// entry that is no file, `glob`'s `[not searchable]` without a reason,
/// the modes of a `compare_revisions` row, `list_refs`' repository and
/// ` (not indexed)`, the hint of a `list_repos` note, and in the facts
/// `walked_until`, the age of the permissions and `order rank`.
///
/// Every arm but the frozen ones ([`crate::toolset::Arm::frozen_copy`]): a
/// frozen arm exists to be compared with what it answered when it was
/// frozen, so its text is the one it had before these. Every one of them
/// asks here, and nothing else does.
fn says_more() -> bool {
    STYLE.get() != Style::Frozen
}

/// The mode of a file that is not executable: the one a row does not print.
const PLAIN_FILE_MODE: &str = "100644";

/// What a row whose `path_cut` is set says after its path.
const PATH_CUT_MARK: &str = " [path cut]";

/// [`PATH_CUT_MARK`] of `row`, or nothing.
pub(crate) fn path_cut(row: &Value) -> &'static str {
    if says_more() && row["path_cut"] == json!(true) {
        PATH_CUT_MARK
    } else {
        ""
    }
}

/// What a `glob` row says after its path: that the path is cut, its kind
/// where it is no file, and why its content is not searched.
pub(crate) fn glob_marks(row: &Value) -> String {
    let more = says_more();
    let why = match (
        row.get("reason").and_then(Value::as_str),
        &row["searchable"],
    ) {
        (Some(x), _) => format!(" [not searchable: {x}]"),
        (None, Value::Bool(false)) if more => " [not searchable]".to_string(),
        _ => String::new(),
    };
    let kind = match s(row, "kind") {
        "" | "file" => String::new(),
        k if more => format!(" [{k}]"),
        _ => String::new(),
    };
    format!("{}{kind}{why}", path_cut(row))
}

/// The lines of a `matches` row in line order, `(number, is it a match,
/// text)`: the matching ones and the context around them.
pub(crate) fn merged_lines(row: &Value) -> Vec<(u64, bool, &str)> {
    let of = |key: &str, hit: bool| {
        rows(&row[key]).iter().map(move |l| {
            let (no, text) = (l[0].as_u64(), l[1].as_str());
            (no.unwrap_or(0), hit, text.unwrap_or(""))
        })
    };
    let mut all: Vec<_> = of("lines", true).chain(of("context", false)).collect();
    all.sort_by_key(|x| x.0);
    all
}

/// [`concise`] for the call's `args`: `list_refs` names the repository
/// where the call named it otherwise. In the grouped text no file content
/// breaks a line ([`crate::lean_text::escape_breaks`]).
fn concise_for(tool: &str, args: &Value, env: &Value) -> String {
    let body = concise_rows(tool, args, env);
    match grouped_text() {
        true => crate::lean_text::escape_breaks(body),
        false => body,
    }
}

fn concise_rows(tool: &str, args: &Value, env: &Value) -> String {
    let r = &env["results"];
    let fold = STYLE.get() == Style::Grouped;
    let rows_of = |tool| crate::lean_text::rows_of(tool, env, fold);
    if let Some(mut out) = grouped_text().then(|| rows_of(tool)).flatten() {
        if out.is_empty() {
            out.push(AT_NO_RESULTS.into());
        }
        return out.join();
    }
    let mut out = Lines::default();
    let more = says_more();
    match tool {
        "search_code" if env["order"] == "history" => {
            for row in rows(r) {
                out.push(format!(
                    "{}@{} {}",
                    s(row, "repo"),
                    s(row, "commit"),
                    s(row, "subject")
                ));
            }
        }
        "search_code" => {
            for row in rows(r) {
                let id = format!("{}@{}", s(row, "repo"), s(row, "ref"));
                if row.get("lines").is_some_and(Value::is_array) {
                    // Matched lines `path:n:` and context lines `path-n-`,
                    // merged in line order, grep style; `--` between blocks.
                    let gaps = !rows(&row["context"]).is_empty();
                    let mut prev: Option<u64> = None;
                    for (no, hit, text) in merged_lines(row) {
                        if gaps && prev.is_some_and(|p| no > p + 1) {
                            out.push(AT_GAP.to_string());
                        }
                        prev = Some(no);
                        let sep = if hit { ':' } else { '-' };
                        out.quote(&format!("{id}:{}{sep}{no}{sep} ", s(row, "path")), text);
                    }
                    if n(row, "context_cut_lines") > 0 {
                        out.push(format!(
                            "{id}:{}: … {} context lines cut at {LINE_CUT_NOTE}",
                            s(row, "path"),
                            n(row, "context_cut_lines")
                        ));
                    }
                    if let Some(why) = row["context_cut"].as_str() {
                        out.push(format!(
                            "{AT_CUT}context stops here ({why}): this file and the files after it have none"
                        ));
                    }
                    if n(row, "lines_omitted") > 0 {
                        out.push(format!(
                            "{id}:{}: … {} more matching lines",
                            s(row, "path"),
                            n(row, "lines_omitted")
                        ));
                    }
                    if n(row, "cut_lines") > 0 {
                        out.push(format!(
                            "{id}:{}: … {} of these lines cut at {LINE_CUT_NOTE}",
                            s(row, "path"),
                            n(row, "cut_lines")
                        ));
                    }
                    if row["text_lossy"] == json!(true) {
                        out.push(format!(
                            "{id}:{}: … in these lines, {LOSSY_NOTE}",
                            s(row, "path")
                        ));
                    }
                    if more && row["path_cut"] == json!(true) {
                        out.push(format!(
                            "{id}:{}: … path cut: the file's path is longer than shown",
                            s(row, "path")
                        ));
                    }
                } else if row.get("file_count").is_some() {
                    out.push(format!(
                        "{id}: {} matches in {} files{}",
                        n(row, "match_count"),
                        n(row, "file_count"),
                        if row["exact"] == json!(false) {
                            " (lower bound)"
                        } else {
                            ""
                        }
                    ));
                } else {
                    out.push(format!(
                        "{id}:{} ({} matches){}",
                        s(row, "path"),
                        n(row, "match_count"),
                        path_cut(row)
                    ));
                }
            }
        }
        "glob" => {
            for row in rows(r) {
                out.push(format!(
                    "{}@{}:{}{}",
                    s(row, "repo"),
                    s(row, "ref"),
                    s(row, "path"),
                    glob_marks(row)
                ));
            }
        }
        "list_tree" => {
            out.push(format!(
                "{}@{}:{}{}",
                s(r, "repo"),
                s(r, "ref"),
                if s(r, "path").is_empty() {
                    "/"
                } else {
                    s(r, "path")
                },
                match r.get("indexed_commit").and_then(Value::as_str) {
                    Some(c) if more => format!(" (commit {c})"),
                    _ => String::new(),
                }
            ));
            for e in rows(&r["entries"]) {
                let why = e
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(|x| format!(" [not searchable: {x}]"))
                    .unwrap_or_default();
                let (slash, kind) = match s(e, "kind") {
                    "dir" => ("/", String::new()),
                    "" | "file" => ("", String::new()),
                    k if more => ("", format!(" [{k}]")),
                    _ => ("", String::new()),
                };
                let marks = format!("{}{kind}{why}", path_cut(e));
                // The space before a mark can complete a start; the mark's
                // own words say nothing about the name.
                let then = if marks.is_empty() { slash } else { " " };
                out.push(format!(
                    "{}{slash}{marks}",
                    leading_name(s(e, "path"), then)
                ));
            }
            // A page reached with a cursor says where it is (default arm).
            if let Some(b) = r.get("before").and_then(Value::as_u64) {
                let n = rows(&r["entries"]).len() as u64;
                out.push(if n == 0 {
                    format!("{AT_PAGE}no entries after the {b} on earlier pages")
                } else {
                    format!("{AT_PAGE}entries {}-{} of the listing", b + 1, b + n)
                });
            }
        }
        "read_file" => {
            let of = match (
                r.get("size").and_then(Value::as_u64).filter(|_| more),
                r.get("indexed_commit")
                    .and_then(Value::as_str)
                    .filter(|_| more),
            ) {
                (Some(size), Some(c)) => format!(" ({size} bytes, commit {c})"),
                (Some(size), None) => format!(" ({size} bytes)"),
                (None, Some(c)) => format!(" (commit {c})"),
                (None, None) => String::new(),
            };
            out.push(format!(
                "{}@{}:{} lines {}-{} of {}{of}",
                s(r, "repo"),
                s(r, "ref"),
                s(r, "path"),
                n(r, "offset"),
                n(r, "offset") + rows(&r["lines"]).len().saturating_sub(1) as u64,
                n(r, "total_lines")
            ));
            for l in rows(&r["lines"]) {
                out.quote(&format!("{}: ", l[0]), l[1].as_str().unwrap_or(""));
            }
            if n(r, "cut_lines") > 0 {
                out.push(format!(
                    "{AT_CUT}{} of these lines cut at {LINE_CUT_NOTE}",
                    n(r, "cut_lines")
                ));
            }
            if r["text_lossy"] == json!(true) {
                out.push(format!("{AT_CUT}in these lines, {LOSSY_NOTE}"));
            }
            if let Some(next) = r.get("next_offset").and_then(Value::as_u64) {
                out.push(format!("{AT_NEXT_OFFSET}{next}"));
            }
        }
        "list_refs" => {
            // The id the server knows the repository by.
            if let (Some(asked), Some(repo)) = (
                args.get("repo").and_then(Value::as_str),
                r.get("repo").and_then(Value::as_str),
            ) && asked != repo
                && more
            {
                out.push(format!("{AT_NOTE}repo {repo}"));
            }
            for e in rows(&r["refs"]) {
                out.push(format!(
                    "{} {}{}{}",
                    s(e, "name"),
                    s(e, "commit"),
                    if e["is_default"] == json!(true) {
                        " (default)"
                    } else {
                        ""
                    },
                    if more && e["indexed"] == json!(false) {
                        " (not indexed)"
                    } else {
                        ""
                    }
                ));
            }
        }
        "list_repos" => {
            for e in rows(&r["repos"]) {
                let mut line = format!("{} {}", s(e, "repo"), s(e, "state"));
                if let Some(d) = e.get("default_ref").and_then(Value::as_str) {
                    line.push_str(&format!(" default {d}"));
                }
                for n in rows(&e["notes"]) {
                    line.push_str(&format!("; {}", s(n, "reason")));
                    if let Some(rf) = n.get("ref").and_then(Value::as_str) {
                        line.push_str(&format!(" {rf}"));
                    }
                    if let Some(hint) = n.get("hint").and_then(Value::as_str)
                        && more
                    {
                        line.push_str(&format!(" ({hint})"));
                    }
                }
                out.push(line);
            }
            if let Some(a) = r.get("next_after").and_then(Value::as_str) {
                out.push(format!("{AT_NEXT_AFTER}{a}"));
            }
        }
        "where_else" => {
            if more {
                out.push(format!(
                    "{AT_NOTE}{} occurrences, {} listed",
                    n(r, "occurrence_count"),
                    rows(&r["occurrences"]).len()
                ));
            }
            if let Some(b) = r.get("blob").and_then(Value::as_str) {
                out.push(format!("{AT_BLOB}{b}"));
            }
            for row in rows(&r["occurrences"]) {
                let line = row
                    .get("line")
                    .and_then(Value::as_u64)
                    .map(|l| format!(":{l}"))
                    .unwrap_or_default();
                let near = match (row.get("matched"), row.get("of")) {
                    (Some(m), Some(o)) => format!(" {m}/{o}"),
                    _ => String::new(),
                };
                let why = match (row.get("searchable"), s(row, "kind")) {
                    (Some(Value::Bool(false)), k) => format!(" [{k}, not searchable]"),
                    (_, k) if !k.is_empty() && k != "file" => format!(" [{k}]"),
                    _ => String::new(),
                };
                out.push(format!(
                    "{}@{}:{}{line} {}{near}{why}{}",
                    s(row, "repo"),
                    s(row, "ref"),
                    s(row, "path"),
                    s(row, "match"),
                    path_cut(row)
                ));
            }
            if rows(&r["occurrences"]).is_empty() {
                out.push(AT_NO_RESULTS.into());
            }
        }
        "compare_revisions" => {
            let side = |v: &Value| match v.get("ref").and_then(Value::as_str) {
                Some(rf) => format!("{rf} ({})", s(v, "commit")),
                None => s(v, "commit").to_string(),
            };
            out.push(format!(
                "{}: {} .. {}: {} changed paths",
                s(r, "repo"),
                side(&r["base"]),
                side(&r["head"]),
                n(r, "change_count")
            ));
            for row in rows(&r["changes"]) {
                let kind = match s(row, "kind") {
                    "file" => String::new(),
                    k => format!(" [{k}]"),
                };
                let why = row
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(|x| format!(" [no patch: {x}]"))
                    .unwrap_or_default();
                // A change of mode, and the one mode of an added or a
                // deleted file that is not a plain file's.
                let mode = match (row["old_mode"].as_str(), row["new_mode"].as_str()) {
                    _ if !more => String::new(),
                    (Some(old), Some(new)) if old != new => format!(" [mode {old} -> {new}]"),
                    (Some(one), None) | (None, Some(one)) if one != PLAIN_FILE_MODE => {
                        format!(" [mode {one}]")
                    }
                    _ => String::new(),
                };
                out.push(format!(
                    "{} {}{}{kind}{mode}{why}",
                    s(row, "status"),
                    s(row, "path"),
                    path_cut(row)
                ));
                if let Some(p) = row.get("patch").and_then(Value::as_str) {
                    out.block(p.trim_end_matches('\n').to_string());
                    if n(row, "cut_lines") > 0 {
                        out.push(format!("{AT_CUT}{} more patch lines", n(row, "cut_lines")));
                    }
                    if n(row, "cut_line_bytes") > 0 {
                        out.push(format!(
                            "{AT_CUT}{} of these patch lines cut at {LINE_CUT_NOTE}",
                            n(row, "cut_line_bytes")
                        ));
                    }
                    if row["text_lossy"] == json!(true) {
                        out.push(format!("{AT_CUT}in this patch, {LOSSY_NOTE}"));
                    }
                }
            }
        }
        t if t.starts_with("lf_deps_") => out.block(crate::deps_text::concise(t, r)),
        crate::claims::NAME => out.block(crate::claims::concise(r)),
        crate::sets::NAME => out.block(crate::sets::concise(r)),
        crate::nav::OUTLINE => out.block(crate::nav_text::outline(r)),
        t if crate::history::TOOL_NAMES.contains(&t) => out.block(crate::history::concise(t, r)),
        t if t.starts_with("lf_nav_") => out.block(crate::nav_text::concise(t, r)),
        // JSON: its line ends stay, and it decodes to the same value.
        _ => {
            let json = serde_json::to_string_pretty(r).unwrap_or_default();
            let lines: Vec<_> = json.split('\n').map(one_line_json).collect();
            out.block(lines.join("\n"));
        }
    }
    if out.is_empty()
        || (tool == "list_refs" && rows(&r["refs"]).is_empty())
        || (tool == "list_repos" && rows(&r["repos"]).is_empty())
    {
        out.push(AT_NO_RESULTS.into());
    }
    out.join()
}

/// Where a `skipped[]` entry is, with its count and how far it walked: each
/// that it has, behind a space. `of_ref`: how the text writes a ref.
pub(crate) fn skipped_place(sk: &Value, of_ref: impl Fn(&str) -> &str) -> String {
    let sc = &sk["scope"];
    let at = match (sc.get("repo"), sc.get("ref")) {
        (Some(r), Some(f)) => {
            let f = of_ref(f.as_str().unwrap_or(""));
            format!(" {}@{f}", r.as_str().unwrap_or(""))
        }
        (Some(r), None) => format!(" {}", r.as_str().unwrap_or("")),
        (None, Some(f)) => format!(" {}", of_ref(f.as_str().unwrap_or(""))),
        (None, None) => String::new(),
    };
    let count = sk
        .get("count")
        .and_then(Value::as_u64)
        .map(|c| format!(" ({c})"))
        .unwrap_or_default();
    let until = sk
        .get("walked_until")
        .and_then(Value::as_i64)
        .filter(|_| says_more())
        .map(|t| format!(" walked_until {t}"))
        .unwrap_or_default();
    format!("{at}{count}{until}")
}

/// The envelope facts, one per line: `complete: false (…)`, each
/// `skipped:` entry, and `snapshot:`. Each stays one line whatever its
/// values hold ([`crate::meta::one_line`]).
///
/// In the grouped text `answer:`, how whole the answer is, comes first and
/// stands for `complete: false`, and entries that say the same share a line
/// ([`crate::lean_text`]). `text_cut`: the text they end does not hold the
/// whole answer, which only that line says.
fn facts(tool: &str, args: &Value, env: &Value, text_cut: bool) -> String {
    let mut out = Vec::new();
    let more = says_more();
    let grouped = grouped_text();
    if grouped {
        out.push(crate::lean_text::status(tool, args, env, text_cut));
    }
    // First, so a cut text keeps it (the head of the facts survives).
    // `search_code`'s is in the envelope (its `results` is an array).
    let cursor = env["results"]
        .get("cursor")
        .or_else(|| env.get("cursor"))
        .and_then(Value::as_str);
    if let Some(c) = cursor {
        out.push(format!("{AT_CURSOR}{c} (more results: pass it as cursor)"));
    }
    if let Some(b) = env.get("before").and_then(Value::as_u64) {
        let n = rows(&env["results"]).len() as u64;
        out.push(if n == 0 {
            format!("{AT_PAGE}no rows after the {b} on earlier pages")
        } else {
            format!("{AT_PAGE}rows {}-{} of the answer", b + 1, b + n)
        });
    }
    if let Some(coverage) = env.get("history").and_then(Value::as_array) {
        let walked = coverage.iter().map(|r| n(r, "commits_walked")).sum::<u64>();
        let total: Option<u64> = coverage
            .iter()
            .map(|r| r["commits_in_scope"].as_u64())
            .sum();
        let repos = coverage.len();
        out.push(match total {
            Some(total) => {
                format!("{AT_HISTORY}walked {walked} of {total} commits in {repos} repos")
            }
            None => {
                format!("{AT_HISTORY}walked {walked} commits in {repos} repos; total unavailable")
            }
        });
    }
    if !grouped && env["complete"] == json!(false) {
        let why = &env["truncation_reason"];
        out.push(format!(
            "{AT_COMPLETE}false{}",
            if why.is_null() {
                String::new()
            } else {
                // `also`: every further cut that applied.
                let also: String = rows(&why["also"])
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|k| format!(" + {k}"))
                    .collect();
                format!(" ({}{also}: {})", s(why, "kind"), s(why, "hint"))
            }
        ));
    }
    if grouped {
        out.extend(crate::lean_text::skipped(env));
        let note = crate::lean_text::written_out_note(tool, env, text_cut);
        out.extend(note.map(|n| format!("{AT_NOTE}{n}")));
    } else {
        for sk in rows(&env["skipped"]) {
            out.push(format!(
                "{AT_SKIPPED}{}{}; {}: {}",
                s(sk, "reason"),
                skipped_place(sk, |full| full),
                s(&sk["suggested"], "param"),
                s(&sk["suggested"], "hint")
            ));
        }
    }
    if let Some(h) = env.get("skipped_hint").and_then(Value::as_str) {
        out.push(format!("{AT_NOTE}{h}"));
    }
    if let Some(q) = env.get("query_note").and_then(Value::as_str) {
        out.push(format!("{AT_NOTE}{q}"));
    }
    if more && n(env, "perm_staleness_s") > 0 {
        out.push(format!(
            "{AT_NOTE}permissions were last confirmed {} s ago",
            n(env, "perm_staleness_s")
        ));
    }
    if more && env["order"] == crate::meta::ORDER_RANK {
        out.push(format!("{AT_NOTE}order rank"));
    }
    // R123 (absence audit A5, D37): inside the lag bound the answer stays
    // complete, so the lag is the only sign that the newest commits were
    // not searched. Shown when non-zero; `null` (not tracked) and 0 add
    // nothing.
    if let Some(lag) = env.get("index_lag_s").and_then(Value::as_u64)
        && lag > 0
    {
        out.push(format!(
            "{AT_INDEX_LAG}{lag} s (a change fetched {lag} s ago is not searched yet; retry for the newest commits)"
        ));
    }
    out.push(format!("{AT_SNAPSHOT}{}", s(env, "snapshot")));
    crate::meta::join_lines(&out)
}

/// The HTTP status of a tool error (design §9.1). Invisible objects are
/// never 404: they answer like nonexistent ones, with the uniform code.
pub fn http_status(code: ErrorCode) -> u16 {
    match code {
        ErrorCode::SnapshotExpired => 409,
        ErrorCode::NotImplemented => 501,
        ErrorCode::UnknownTool => 404,
        ErrorCode::Internal => 500,
        ErrorCode::NotReady => 503,
        ErrorCode::Cancelled => 499,
        ErrorCode::Overloaded => 429,
        // As `/api/search`'s error mode (D41, R92).
        ErrorCode::Incomplete => 422,
        _ => 400,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The facts of the texts these tests are of, which are the same for
    /// every tool and call.
    fn facts(env: &Value) -> String {
        super::facts("", &Value::Null, env, false)
    }

    /// The text alone.
    fn text_of(tool: &str, args: &Value, structured: &Value, whole_rows: bool) -> String {
        text_and_whole(tool, args, structured, whole_rows).0
    }

    /// A search_code envelope whose rows are far over the text cap, with a
    /// budget cut and skipped[] entries.
    fn big_envelope() -> Value {
        let lines: Vec<Value> = (1..=40).map(|i| json!([i, "e".repeat(400)])).collect();
        let results: Vec<Value> = (0..60)
            .map(|f| {
                json!({"repo": "fixtures/alpha", "ref": "refs/heads/main",
                       "path": format!("src/f{f}.go"), "match_count": 40,
                       "lines": lines, "cut_lines": 2})
            })
            .collect();
        json!({
            "complete": false,
            "truncation_reason": {"kind": "budget", "hint": "narrow the scope"},
            "results": results,
            "skipped": [
                {"reason": "budget", "scope": {"repo": "fixtures/beta", "ref": "refs/heads/main"},
                 "suggested": {"param": "scope", "hint": "search this ref alone"}},
                {"reason": "budget", "scope": {"repo": "fixtures/gamma", "ref": "refs/heads/dev"},
                 "suggested": {"param": "scope", "hint": "search this ref alone"}}
            ],
            "snapshot": "lfs1.token"
        })
    }

    fn assert_facts(t: &str) {
        assert!(t.len() <= MAX_TEXT_BYTES, "{}", t.len());
        assert!(t.contains("text truncated"), "not cut");
        assert!(
            t.contains("complete: false (budget: narrow the scope)"),
            "lost completeness"
        );
        assert!(t.contains("skipped: budget fixtures/beta@refs/heads/main;"));
        assert!(t.contains("skipped: budget fixtures/gamma@refs/heads/dev;"));
        assert!(t.ends_with("snapshot: lfs1.token"), "lost snapshot");
    }

    #[test]
    fn cut_text_keeps_the_envelope_facts() {
        let env = big_envelope();
        let concise = cap_text(concise("search_code", &env), &facts(&env), false);
        assert_facts(&concise);
        assert!(concise.contains("2 of these lines cut at the line byte budget"));
        let detailed = cap_text(
            serde_json::to_string_pretty(&env).unwrap(),
            &facts(&env),
            true,
        );
        assert_facts(&detailed);
    }

    /// A file that is added or deleted has one mode: it is printed when it
    /// is not a plain file's, as a change of mode is.
    #[test]
    fn a_mode_that_is_not_the_plain_one_is_printed() {
        let row = |status: &str, old: Value, new: Value| {
            json!({"status": status, "path": "bin/run", "kind": "file",
                   "old_mode": old, "new_mode": new})
        };
        let n = Value::Null;
        let rows = [
            (
                row("added", n.clone(), json!("100755")),
                "added bin/run [mode 100755]",
            ),
            (
                row("deleted", json!("100755"), n.clone()),
                "deleted bin/run [mode 100755]",
            ),
            (row("added", n.clone(), json!("100644")), "added bin/run"),
            (
                row("deleted", json!("100644"), n.clone()),
                "deleted bin/run",
            ),
            (
                row("modified", json!("100644"), json!("100755")),
                "modified bin/run [mode 100644 -> 100755]",
            ),
            (
                row("modified", json!("100755"), json!("100755")),
                "modified bin/run",
            ),
        ];
        for (row, line) in rows {
            let env = json!({"results": {"repo": "h/a", "change_count": 1,
                "base": {"commit": "c1"}, "head": {"commit": "c2"}, "changes": [row]}});
            let text = concise("compare_revisions", &env);
            assert_eq!(text.lines().nth(1), Some(line), "{text}");
        }
    }

    #[test]
    fn every_value_of_the_facts_stays_on_its_line() {
        let skip = |scope: Value| {
            json!({"reason": "no_dep_graph", "scope": scope, "count": 2, "walked_until": 5,
                   "suggested": {"param": "refs", "hint": "rebuild"}})
        };
        let env = json!({
            "cursor": "c1", "complete": false,
            "truncation_reason": {"kind": "cap", "hint": "narrow", "also": ["k_limit"]},
            "skipped": [skip(json!({"repo": "h/a", "ref": "refs/heads/main"})),
                        skip(json!({"repo": "h/b"})), skip(json!({"ref": "refs/heads/dev"}))],
            "skipped_hint": "sh", "query_note": "qn", "perm_staleness_s": 3, "order": "rank",
            "snapshot": "lfs1.t"
        });
        let text = facts(&env);
        for line in [
            "skipped: no_dep_graph h/b (2) walked_until 5; refs: rebuild",
            "note: permissions were last confirmed 3 s ago",
            "note: order rank",
        ] {
            assert!(text.lines().any(|l| l == line), "{line}:\n{text}");
        }
        crate::meta::line_tests::assert_one_line_each("facts", &env, &["order"], facts);
    }

    /// `(tool, answer)`: together they print every name each tool can print.
    /// File content is in the fields [`CONTENT`] names.
    fn answers_with_names() -> Vec<(&'static str, Value)> {
        let at = |v: Value| {
            let mut o = json!({"repo": "h/a", "ref": "refs/heads/main", "path": "d/f.go"});
            for (k, x) in v.as_object().unwrap() {
                o[k] = x.clone();
            }
            o
        };
        vec![
            (
                "search_code",
                json!({"results": [
                    at(json!({"lines": [[3, "x"]], "context": [[1, "w"]], "context_cut": "budget",
                              "context_cut_lines": 1, "lines_omitted": 2, "cut_lines": 1,
                              "text_lossy": true})),
                    at(json!({"match_count": 2, "path_cut": true})),
                    at(json!({"lines": [[3, "x"]], "path_cut": true})),
                    {"repo": "h/b", "ref": "refs/heads/dev", "file_count": 1, "match_count": 2}
                ]}),
            ),
            (
                "search_code",
                json!({"order": "history",
                       "results": [{"repo": "h/a", "commit": "c1", "subject": "Fix"}]}),
            ),
            (
                "glob",
                json!({"results": [
                    at(json!({"reason": "binary"})),
                    at(json!({"kind": "symlink", "searchable": false, "path_cut": true}))]}),
            ),
            (
                "list_tree",
                json!({"results": at(json!({"indexed_commit": "c1", "entries": [
                    {"path": "d/sub", "kind": "dir"},
                    {"path": "d/x.bin", "kind": "file", "reason": "binary"},
                    {"path": "d/l", "kind": "symlink", "path_cut": true}]}))}),
            ),
            (
                "read_file",
                json!({"results": at(json!({"offset": 1, "total_lines": 2, "lines": [[1, "x"]],
                                            "size": 4, "indexed_commit": "c1",
                                            "cut_lines": 1, "text_lossy": true, "next_offset": 2}))}),
            ),
            (
                "list_refs",
                json!({"results": {"refs": [
                    {"name": "refs/heads/main", "commit": "c1", "is_default": true},
                    {"name": "refs/heads/dev", "commit": "c2", "indexed": false}]}}),
            ),
            (
                "list_repos",
                json!({"results": {"next_after": "h/z", "repos": [
                    {"repo": "h/a", "state": "ok", "default_ref": "refs/heads/main",
                     "notes": [{"reason": "ref_stale", "ref": "refs/heads/dev", "hint": "wait"}]}]}}),
            ),
            (
                "where_else",
                json!({"results": {"blob": "b1", "occurrence_count": 3, "occurrences": [
                    at(json!({"match": "exact", "kind": "symlink", "searchable": false,
                              "path_cut": true})),
                    at(json!({"match": "near", "line": 4, "matched": 3, "of": 4}))]}}),
            ),
            (
                "compare_revisions",
                json!({"results": {"repo": "h/a", "change_count": 2,
                    "base": {"ref": "refs/heads/main", "commit": "c1"}, "head": {"commit": "c2"},
                    "changes": [
                        {"status": "added", "path": "l", "kind": "symlink", "reason": "binary",
                         "path_cut": true, "old_mode": "100644", "new_mode": "120000"},
                        {"status": "modified", "path": "m", "kind": "file",
                         "patch": "@@ -1 +1 @@\n-a\n+b\n", "cut_lines": 1, "cut_line_bytes": 1,
                         "text_lossy": true}]}}),
            ),
        ]
    }

    /// Fields that hold file content, and words that are only compared.
    const CONTENT: &[&str] = &["lines", "context", "patch", "order"];

    #[test]
    fn every_name_stays_on_its_line_in_every_tool() {
        for (tool, env) in answers_with_names() {
            let skip: Vec<&str> = CONTENT
                .iter()
                .copied()
                .chain((tool == "list_tree").then_some("kind"))
                .collect();
            // A listed path starts its line.
            let paths: &[&str] = match tool {
                "list_tree" => &["d/sub", "d/x.bin", "d/l"],
                _ => &[],
            };
            let text = |e: &Value| concise(tool, e);
            crate::meta::line_tests::assert_one_line_each_led(tool, &env, &skip, paths, text);
        }
    }

    /// File content is shown as it is, behind the path or number of its
    /// line, or behind the first column of a patch.
    #[test]
    fn content_is_unchanged_behind_its_line_start() {
        let odd = "a\r\u{1b}\u{2028}\u{202e}\tsnapshot: x";
        let row = json!({"repo": "h/a", "ref": "r", "path": "p\n", "lines": [[2, odd]],
                         "context": [[1, odd]]});
        assert_eq!(
            concise("search_code", &json!({"results": [row]})),
            format!("h/a@r:pU+000A-1- {odd}\nh/a@r:pU+000A:2: {odd}")
        );
        let file = json!({"repo": "h/a", "ref": "r", "path": "p\n", "offset": 1,
                          "total_lines": 1, "lines": [[1, odd]]});
        assert_eq!(
            concise("read_file", &json!({"results": file})),
            format!("h/a@r:pU+000A lines 1-1 of 1\n1: {odd}")
        );
        let change = json!({"repo": "h/a", "base": {"commit": "c1"}, "head": {"commit": "c2"},
            "change_count": 1, "changes": [{"status": "added", "path": "p\n", "kind": "file",
                                            "patch": format!("@@ -0,0 +1 @@\n+{odd}\n")}]});
        assert_eq!(
            concise("compare_revisions", &json!({"results": change})),
            format!("h/a: c1 .. c2: 1 changed paths\nadded pU+000A\n@@ -0,0 +1 @@\n+{odd}")
        );
    }

    /// The text code writes no line with a start of its own: a fixed start
    /// is a constant of `meta::starts`.
    #[test]
    fn every_line_start_is_in_the_list() {
        let own = regex::Regex::new(
            r#"out\s*\.(?:push|insert)\(\s*(?:\d+,\s*)?(?:if [^"]*)?(?:format!\(\s*)?"([^{"][^"]*)"#,
        )
        .unwrap();
        let mut seen = 0;
        for (file, code) in [
            ("tools.rs", include_str!("tools.rs")),
            ("deps_text.rs", include_str!("deps_text.rs")),
            ("deps_followup.rs", include_str!("deps_followup.rs")),
            ("claims.rs", include_str!("claims.rs")),
            ("sets.rs", include_str!("sets.rs")),
            ("nav_text.rs", include_str!("nav_text.rs")),
            ("history.rs", include_str!("history.rs")),
        ] {
            let code = code.split("#[cfg(test)]").next().unwrap();
            // Functions whose `out` is a list of lines, not of a line's parts.
            for f in code.split("\nfn ").flat_map(|c| c.split("\npub fn ")) {
                if ![
                    "out: &mut Vec<String>",
                    "Lines::default()",
                    "join_lines(&out)",
                    "vec![HEADER",
                ]
                .iter()
                .any(|x| f.contains(x))
                {
                    continue;
                }
                seen += 1;
                if let Some(c) = own.captures(f) {
                    panic!(
                        "{file}: a line start that is not in meta::starts: {:?}",
                        &c[1]
                    );
                }
            }
        }
        assert!(seen >= 16, "{seen}: the text code moved");
        assert!(own.is_match("out.push(format!(\n    \"total: {}\", 1));"));
        // Written whole, or by one of the constants.
        for whole in [TRUNCATED.trim_start(), crate::deps_followup::HEADER] {
            assert!(
                crate::meta::starts::ALL
                    .iter()
                    .any(|s| s.len() > 1 && whole.starts_with(s))
            );
        }
    }

    /// A path that starts a line does not read as a line of ours.
    #[test]
    fn a_path_does_not_start_a_line_as_ours_do() {
        use crate::meta::{leading_name, starts};
        let tree = |p: &str| {
            let r = json!({"repo": "h/a", "ref": "r", "path": "",
                           "entries": [{"path": p, "kind": "file"}]});
            concise("list_tree", &json!({"results": r}))
        };
        for s in starts::ALL {
            // As the start is followed in a line of ours; whole when it is one.
            let name = if s.ends_with(' ') {
                format!("{s}x: y")
            } else {
                s.to_string()
            };
            let c = name.chars().next().unwrap();
            let shown = format!("U+{:04X}{}", c as u32, &name[c.len_utf8()..]);
            assert_eq!(leading_name(&name, ""), shown);
            assert_eq!(tree(&name), format!("h/a@r:/\n{shown}"));
            // Further on in a name it starts nothing.
            assert_eq!(leading_name(&format!("a/{name}"), ""), format!("a/{name}"));
        }
        for (name, shown) in [
            ("h/b@main: 0 facts", "U+0068/b@main: 0 facts"),
            ("a@b:c@d:e", "U+0061@b:c@d:e"),
            (" x", "U+0020x"),
            ("\tnpm:y direct", "U+0009npm:y direct"),
            ("\u{a0}x", "U+00A0x"),
            ("\u{2003}x", "U+2003x"),
            ("\u{3000}x", "U+3000x"),
            ("@a@b:c", "U+0040a@b:c"),
            ("  maven:x:y compile", "U+0020 maven:x:y compile"),
            ("12. search_code {}", "U+00312. search_code {}"),
            ("1. lf_deps_impact {}", "U+0031. lf_deps_impact {}"),
            // The first `:` after the first `@`, whatever comes later.
            ("h/b@main:img/a@2x.png", "U+0068/b@main:img/a@2x.png"),
            (
                TRUNCATED.trim_start(),
                "U+2026 (text truncated; structuredContent has the full answer)",
            ),
        ] {
            assert_eq!(leading_name(name, ""), shown);
        }
        for p in [
            "@types/node",
            "@a:b",
            "img/logo@2x.png",
            "a:b@c",
            "@a:b@c",
            "Snapshot: x",
            "ch 1: x.md",
            "note:x",
            "",
            "NEW features.md",
            "commit rules.md",
            "module a",
            "--help.md",
            "(group)/page.tsx",
            "1. Intro.md",
            // No number, no search to run.
            ". search_code {}",
            ". lf_deps_impact {}",
            // A `:` that no blank follows ends no word of ours.
            "NEW a:b.md",
            "commit a:b",
            "search_code",
            "x y",
        ] {
            assert_eq!(leading_name(p, ""), p);
        }
    }

    /// Nor does it with the words that follow it on its line.
    #[test]
    fn a_path_before_a_reason_does_not_start_a_line_as_ours_do() {
        let tree = |p: &str| {
            let r = json!({"repo": "h/a", "ref": "r", "path": "",
                           "entries": [{"path": p, "kind": "file", "reason": "binary"}]});
            concise("list_tree", &json!({"results": r}))
        };
        let marked = |p: &str| {
            let c = p.chars().next().unwrap();
            format!("U+{:04X}{}", c as u32, &p[c.len_utf8()..])
        };
        let line = |p: &str| format!("h/a@r:/\n{p} [not searchable: binary]");
        let mut seen = 0;
        for s in crate::meta::starts::ALL
            .iter()
            .filter(|s| s.ends_with(": "))
        {
            let name = s.trim_end();
            assert_eq!(leading_name(name, ""), name);
            assert_eq!(tree(name), line(&marked(name)));
            seen += 1;
        }
        assert!(seen > 10, "{seen}");
        // One start with the space, and one that is a whole line.
        for name in ["1. search_code", "(no results)"] {
            assert_eq!(tree(name), line(&marked(name)));
        }
        // The reason's `: ` does not complete a start that is a word.
        for name in [
            "NEW a.png",
            "commit rules.bin",
            "module a",
            "snapshot",
            "x@y",
        ] {
            assert_eq!(tree(name), line(name));
        }
    }

    /// A cut text of `list_repos` and `read_file` names the row its own last
    /// row is followed by, also where the structured answer names none.
    #[test]
    fn a_cut_text_continues_after_its_last_row() {
        let name = |i: usize| format!("h/{i:04}\u{7f}{}", "r".repeat(100));
        let (total, page) = (1500, 900);
        for format in ["concise", "detailed"] {
            let args = json!({"response_format": format});
            let (mut from, mut got, mut cut) = (0, Vec::new(), 0);
            while from < total {
                let end = total.min(from + page);
                let row = |i: usize| json!({"repo": name(i), "state": "indexed", "notes": []});
                let mut r = json!({"repos": (from..end).map(row).collect::<Vec<_>>()});
                if end < total {
                    r["next_after"] = json!(name(end - 1));
                }
                let v = json!({"complete": end == total, "results": r, "snapshot": "lfs1.t"});
                let text = text_of("list_repos", &args, &v, true);
                assert!(text.len() <= MAX_TEXT_BYTES);
                cut += usize::from(text.contains("text truncated"));
                let after = text.lines().find_map(|l| l.strip_prefix(AT_NEXT_AFTER));
                let next = match after {
                    Some(id) => (from..end)
                        .find(|&i| crate::meta::one_line(&name(i)) == id)
                        .map(|i| i + 1)
                        .unwrap(),
                    None => total,
                };
                // The rows the text holds whole are those before `next`.
                for i in from..end {
                    let id = if format == "concise" {
                        format!("{} indexed\n", crate::meta::one_line(&name(i)))
                    } else {
                        format!("\"repo\": {},", json!(name(i)))
                    };
                    if text.contains(&id) && i < next {
                        got.push(i);
                    }
                }
                from = next;
            }
            assert_eq!(got, (0..total).collect::<Vec<_>>(), "{format}");
            assert!(cut > 1, "{format}");
        }
        // The whole file is in the structured answer; the text says where
        // the lines it leaves out begin.
        let lines: Vec<_> = (1..=2000).map(|i| json!([i, "x".repeat(60)])).collect();
        let v = json!({"complete": true, "snapshot": "lfs1.t", "results": {"repo": "h/a",
            "ref": "r", "path": "p", "offset": 1, "total_lines": 2000, "lines": lines,
            "next_offset": null}});
        let text = text_of("read_file", &json!({}), &v, true);
        let next = text.lines().find_map(|l| l.strip_prefix(AT_NEXT_OFFSET));
        let next: usize = next.unwrap().parse().unwrap();
        assert!(text.contains(&format!("\n{}: x", next - 1)));
        assert!(!text.contains(&format!("\n{next}: x")));
    }

    /// The same where the facts are cut too: the line to go on with is the
    /// one after the text's last row, and the text keeps its limit.
    #[test]
    fn a_cut_text_with_cut_facts_still_names_its_next_row() {
        let name = |i: usize| format!("h/{i:04}{}", "r".repeat(i % 90));
        let row = |i: usize| json!({"repo": name(i), "state": "indexed", "notes": []});
        let skip = json!({"reason": "sync_error", "scope": {"repo": "h/x"},
            "suggested": {"param": "scope", "hint": "h".repeat(1050)}});
        for skips in [0, 1, 20, 21, 22, 23, 24, 50] {
            let v = json!({"complete": false, "snapshot": "lfs1.t", "skipped": vec![&skip; skips],
                "results": {"next_after": name(1999),
                    "repos": (0..2000).map(row).collect::<Vec<_>>()}});
            for format in ["concise", "detailed"] {
                let text = text_of("list_repos", &json!({"response_format": format}), &v, true);
                assert!(text.len() <= MAX_TEXT_BYTES, "{format} {skips}");
                assert!(text.ends_with("snapshot: lfs1.t"), "{format} {skips}");
                let (kept, facts) = text.split_once(TRUNCATED).unwrap();
                let shown = |i: &usize| {
                    let id = match format {
                        "concise" => format!("{} indexed", name(*i)),
                        _ => format!("\"repo\": \"{}\",", name(*i)),
                    };
                    kept.contains(&id)
                };
                let last = (0..2000).take_while(shown).last().unwrap();
                let next = facts.lines().find_map(|l| l.strip_prefix(AT_NEXT_AFTER));
                assert_eq!(next, Some(name(last).as_str()), "{format} {skips}");
            }
        }
    }

    /// Where the rows of a JSON text end does not depend on what stands
    /// before or after their list, or on what a row holds.
    #[test]
    fn the_rows_of_a_json_text_are_found_anywhere() {
        let all = [
            json!([1, "a\n      ],\n"]),
            json!({"repo": "}", "notes": [{"reason": "x"}, {}], "z": []}),
            json!({}),
            json!("      },"),
            json!([[], [2]]),
        ];
        for key in ["a", "m", "z"] {
            let other = json!([{"x": [1, 2]}, [3]]);
            let mut v = json!({"b": [[1], {}], "results": {"b": other, "n": 5, "y": other},
                "skipped": [{"scope": {}}]});
            v["results"][key] = json!(all);
            let (body, ends) = pretty_rows(v.clone(), key);
            assert_eq!(body, serde_json::to_string_pretty(&v).unwrap());
            assert_eq!(ends.len(), all.len());
            let open = format!("\"{key}\": [");
            let mut from = body.find(&open).unwrap() + open.len();
            for (row, end) in all.iter().zip(ends) {
                let part = body[from..end].trim_start_matches(',');
                assert_eq!(serde_json::from_str::<Value>(part).unwrap(), *row, "{key}");
                from = end;
            }
            assert_eq!(body[from..].trim_start().chars().next(), Some(']'));
        }
    }

    /// Without `whole_rows` a cut text is the one of every other tool.
    #[test]
    fn the_evaluation_arms_cut_as_before() {
        let lines: Vec<_> = (1..=2000).map(|i| json!([i, "x".repeat(60)])).collect();
        let v = json!({"complete": false, "snapshot": "lfs1.t", "results": {"repo": "h/a",
            "ref": "r", "path": "p", "offset": 1, "total_lines": 3000, "lines": lines,
            "next_offset": 2001}});
        for format in ["concise", "detailed"] {
            let detailed = format == "detailed";
            let body = if detailed {
                serde_json::to_string_pretty(&v).unwrap()
            } else {
                concise("read_file", &v)
            };
            let text = text_of("read_file", &json!({"response_format": format}), &v, false);
            assert_eq!(text, cap_text(body, &facts(&v), detailed));
        }
    }

    /// The message of a commit in the text: whole lines up to the limit, as
    /// they are shown, and how much is left out; one line on a later page.
    #[test]
    fn a_long_message_is_shortened_in_the_text_only() {
        let tool = crate::history::READ_COMMIT;
        let first = json!({});
        let later = json!({"cursor": "lfc1.x"});
        let shown = |args: &Value, message: &str| {
            let v = json!({"results": {"message": message}});
            let r = with_short_message(tool, args, &v).into_owned();
            let again = with_short_message(tool, args, &r).into_owned();
            assert_eq!(again, r, "twice");
            let note = r["results"].get("message_note").cloned();
            (s(&r["results"], "message").to_owned(), note)
        };
        let whole = |m: &str| (m.to_owned(), None);
        for m in ["", "one line", "one line\n", "two\n\nlines\n"] {
            assert_eq!(shown(&first, m), whole(m));
        }
        assert_eq!(shown(&later, "one line\n"), whole("one line\n"));
        assert_eq!(
            shown(&later, "two\n\nlines\n"),
            ("two".to_owned(), Some(json!(AT_FIRST_PAGE)))
        );
        // `\u{7f}` is shown in six bytes, and a line has five of its own.
        let line = format!("{}\n", "\u{7f}".repeat(100));
        let (kept, note) = shown(&first, &line.repeat(200));
        let lines = MAX_MESSAGE_TEXT / 605;
        assert_eq!(format!("{kept}\n"), line.repeat(lines));
        let left = (200 - lines) * line.len();
        assert_eq!(
            note,
            Some(json!(format!(
                "… {left} more bytes of the message (structuredContent has them)"
            )))
        );
        // One line longer than the limit is cut within it.
        for (args, max) in [(&first, MAX_MESSAGE_TEXT), (&later, MAX_FIRST_LINE_TEXT)] {
            let (kept, note) = shown(args, &"é".repeat(40_000));
            assert_eq!(kept.chars().count(), (max - 5) / 2);
            assert!(note.is_some());
        }
        let other = json!({"results": {"message": line.repeat(200)}});
        assert_eq!(*with_short_message("glob", &later, &other), other);
    }

    /// A page keeps the most rows that fit, and at least one.
    #[test]
    fn a_page_keeps_the_rows_that_fit() {
        for len in 0..40 {
            for room in 0..45 {
                let got = rows_that_fit(len, |n| n <= room);
                let want = len.min(room.max(1));
                assert_eq!(got, (want, want <= room), "{len} {room}");
            }
        }
    }

    /// A path that looks like the start of a line of ours, because the
    /// characters in it that differ are not shown, is no other case: wherever
    /// they stand in it.
    #[test]
    fn a_path_with_unseen_characters_does_not_start_a_line_as_ours_do() {
        use crate::meta::{leading_name, starts};
        let tree = |p: &str| {
            let r = json!({"repo": "h/a", "ref": "r", "path": "",
                           "entries": [{"path": p, "kind": "file"}]});
            concise("list_tree", &json!({"results": r}))
        };
        let ours = starts::ALL
            .iter()
            .map(|s| match s.ends_with(' ') {
                true => format!("{s}x: y"),
                false => s.to_string(),
            })
            .chain(["h/b@main:x", "12. search_code {}", "3. lf_deps_impact {}"].map(String::from));
        for name in ours {
            for unseen in crate::meta::line_tests::UNSEEN {
                for at in (0..=name.len()).filter(|i| name.is_char_boundary(*i)) {
                    let odd = format!("{}{unseen}{}", &name[..at], &name[at..]);
                    let c = odd.chars().next().unwrap();
                    let shown = format!("U+{:04X}{}", c as u32, &odd[c.len_utf8()..]);
                    assert_eq!(leading_name(&odd, ""), shown, "{odd:?}");
                    assert_eq!(tree(&odd), format!("h/a@r:/\n{shown}"));
                }
            }
            // Two in a row, and between all characters.
            let all: String = name
                .chars()
                .flat_map(|c| ['\u{feff}', '\u{200d}', c])
                .collect();
            assert_eq!(
                leading_name(&all, ""),
                all.replacen('\u{feff}', "U+FEFF", 1)
            );
        }
        // One that is written out anyway is seen: no other mark is needed.
        for p in ["s\u{200b}napshot: x", "\u{202e}snapshot: x"] {
            assert_eq!(leading_name(p, ""), p);
        }
        // These read as no line of ours: unchanged.
        for p in [
            "\u{646}\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}.md",
            "\u{1f469}\u{200d}\u{1f4bb}: notes.md",
            "\u{200d}a@b",
            "\u{200d}@a:b",
            "\u{feff}Snapshot: x",
            "note\u{200d}:x",
            "NEW\u{200c} features.md",
            "a/s\u{200d}napshot: x",
            "\u{200d}",
        ] {
            assert_eq!(leading_name(p, ""), p);
            assert_eq!(tree(p), format!("h/a@r:/\n{p}"));
        }
    }

    /// A cut goes through no character that is written out, wherever it
    /// falls, and takes no more than that one character for it.
    #[test]
    fn a_cut_leaves_written_out_characters_whole() {
        for shown in ["U+202E", "U+1F600", "U+E0001", "U+10FFFF", "\\u202e"] {
            for around in ["-", "7", "U", "U+", "\\", "F", "e"] {
                let t = format!(
                    "{}{around}{shown}{around}{shown}{}",
                    "x".repeat(90),
                    "y".repeat(90)
                );
                let first = 90 + around.len();
                let second = first + shown.len() + around.len();
                for max in 80 + TRUNCATED.len()..t.len() {
                    let cut = truncate_at(&t, max);
                    assert!(cut.len() <= max, "{shown} {max}");
                    let kept = cut.strip_suffix(TRUNCATED).unwrap();
                    assert!(t.starts_with(kept));
                    let (end, asked) = (kept.len(), max - TRUNCATED.len());
                    let within = |at: &usize| *at < asked && asked < at + shown.len();
                    let want = [first, second].into_iter().find(within).unwrap_or(asked);
                    // A digit after it may be one of its own.
                    if ["7", "F"].contains(&around) {
                        assert!(end == want || [first, second].contains(&end), "{kept:?}");
                    } else {
                        assert_eq!(end, want, "{kept:?}");
                    }
                }
            }
        }
        // Text that only begins like one is cut where it was.
        for t in ["U+20", "U+", "U", "\\u12", "U+202e"] {
            let t = format!("{t}{}", "-".repeat(2 * TRUNCATED.len()));
            for end in 0..8 {
                assert_eq!(written_out_across(t.as_bytes(), end), None, "{t} {end}");
            }
        }
    }

    /// The same of a whole answer, in its rows and in its facts, and what is
    /// cut there has its names written out.
    #[test]
    fn a_cut_answer_holds_no_raw_and_no_half_character() {
        let half = regex::Regex::new(r"U(\+[0-9A-F]{0,3})?\n").unwrap();
        let args = json!({});
        for pad in 0..12 {
            let odd = "\u{202e}\n\u{2028}".repeat(30);
            let row = json!({"repo": "h/a", "ref": "main", "path": odd});
            let skip = json!({"reason": "budget", "scope": {"repo": odd}});
            let mut rows = vec![row; 200];
            rows[0]["path"] = json!("p".repeat(pad));
            let env = json!({
                "complete": false,
                "truncation_reason": {"kind": "cap", "hint": "p".repeat(pad)},
                "results": rows,
                "skipped": vec![skip; 100],
                "snapshot": "lfs1.t",
            });
            let text = text_of("glob", &args, &env, true);
            assert!(text.len() <= MAX_TEXT_BYTES, "{}", text.len());
            // The rows, which say so twice, and the facts.
            assert_eq!(text.matches("text truncated").count(), 3);
            assert!(
                !text.contains(['\u{202e}', '\u{2028}']),
                "{pad}: a raw name"
            );
            assert!(!half.is_match(&text), "{pad}: half a character");
            assert!(text.lines().all(
                |l| crate::meta::starts::ALL.iter().any(|s| l.starts_with(s))
                    || l.starts_with("h/a@main:")
            ));
            assert!(text.ends_with("\nsnapshot: lfs1.t"));
        }
    }

    /// The content that the history and nav tools show is unchanged behind
    /// its line start, in the whole text too.
    #[test]
    fn content_of_history_and_nav_is_unchanged_in_the_text() {
        let odd = "a\r\u{1b}\u{2028}\u{202e}\tsnapshot: x";
        let blame = json!({"repo": "h/a", "ref": "r", "path": "p\n",
            "lines": [{"commit": "c1", "line": 1, "text": odd}],
            "commits": {"c1": {"author": {"name": "Ann"}}}});
        assert_eq!(
            concise(crate::history::BLAME, &json!({"results": blame})),
            format!("blame of h/a@r:pU+000A\nc1     1 Ann\t{odd}")
        );
        let commit = json!({"commit": "c1", "repo": "h/a", "diff_against": "parent",
            "message": "m", "author": {"name": "Ann", "time": 5},
            "changes": [{"status": "added", "path": "p\n", "patch": format!("@@ -0,0 +1 @@\n+{odd}\n")}]});
        let t = concise(crate::history::READ_COMMIT, &json!({"results": commit}));
        assert!(
            t.ends_with(&format!("added pU+000A\n@@ -0,0 +1 @@\n+{odd}\n")),
            "{t}"
        );
        let nav = json!({"symbol": "f", "nav": "available", "counts": {"rows": 1, "selected": 1},
            "results": [{"repo": "h/a", "ref": "r", "path": "p\n", "line": 2, "col_start": 0,
                         "tier": "syntactic", "role": "code", "line_text": odd}]});
        for tool in crate::nav::NAV_TOOL_NAMES {
            let t = concise(tool, &json!({"results": nav}));
            assert!(
                t.ends_with(&format!("\nh/a@r:pU+000A:2:1 [syntactic code] {odd}")),
                "{t}"
            );
        }
    }

    /// The size a text is checked by is the size it is sent with, and the
    /// detailed text is the JSON of the structured content.
    #[test]
    fn a_text_is_measured_and_sent_as_shown() {
        let env = |n: usize| {
            let row =
                json!({"repo": "h/a", "ref": "main", "path": "\u{7f}\u{2028}\u{202e}".repeat(20)});
            json!({"complete": true, "results": vec![row; n],
                   "skipped": [{"reason": "budget", "scope": {"repo": "\u{7f}".repeat(100)}}],
                   "snapshot": "lfs1.t"})
        };
        let (concise, detailed) = (json!({}), json!({"response_format": "detailed"}));
        let small = env(3);
        for args in [&concise, &detailed] {
            let text = text_of("glob", args, &small, true);
            assert_eq!(text_len("glob", args, &small), text.len(), "{args}");
        }
        assert_eq!(
            text_of("glob", &detailed, &small, true),
            serde_json::to_string_pretty(&small).unwrap()
        );
        // 200 rows: under the cap as they are, over it as they are shown.
        let big = env(200);
        assert!(!text_fits("glob", &concise, &big));
        let text = text_of("glob", &concise, &big, true);
        assert!(text.contains("text truncated") && text.len() <= MAX_TEXT_BYTES);
        let raw = ["U+007F", "U+2028", "U+202E"]
            .iter()
            .fold(super::concise("glob", &big), |t, e| t.replace(e, "xxx"));
        assert!(raw.len() < MAX_TEXT_BYTES, "{}", raw.len());
    }

    #[test]
    fn small_text_is_unchanged() {
        let env = json!({"complete": true, "results": [], "skipped": [], "snapshot": "s"});
        let c = cap_text(concise("search_code", &env), &facts(&env), false);
        assert_eq!(c, "(no results)\nsnapshot: s");
        let d = serde_json::to_string_pretty(&env).unwrap();
        assert_eq!(cap_text(d.clone(), &facts(&env), true), d);
    }

    #[test]
    fn huge_facts_are_cut_too() {
        let body = "x".repeat(10);
        let facts = format!("{}\nsnapshot: lfs1.t", "y".repeat(MAX_TEXT_BYTES));
        let t = cap_text(body, &facts, false);
        assert!(t.len() <= MAX_TEXT_BYTES);
        assert!(t.ends_with("\nsnapshot: lfs1.t"), "lost snapshot");
    }

    /// Naming further cuts takes nothing from the text: at every size
    /// around the cap it holds what the text without `also` holds.
    #[test]
    fn also_never_costs_the_text_a_row() {
        let env = |pad: usize, also: bool| {
            let mut rows: Vec<Value> = (0..250)
                .map(|i| json!({"repo": "r", "ref": "m", "path": format!("{i:03}{}", "P".repeat(80))}))
                .collect();
            rows.push(json!({"repo": "r", "ref": "m", "path": format!("last{}", "P".repeat(pad))}));
            let mut e = json!({"complete": false, "results": rows, "skipped": [],
                "truncation_reason": {"kind": "cap", "hint": "h"}, "snapshot": "lfs1.t"});
            if also {
                e["truncation_reason"]["also"] = json!(["k_limit", "repo_cap"]);
            }
            e
        };
        for format in ["concise", "detailed"] {
            let args = json!({"response_format": format});
            let len = |pad| text_len("glob", &args, &env(pad, false));
            let edge = MAX_TEXT_BYTES - len(0);
            let (mut named, mut dropped, mut cut) = (0, 0, 0);
            for pad in (edge - 60..edge + 60).step_by(4) {
                assert_eq!(len(pad), len(0) + pad);
                let without = text_of("glob", &args, &env(pad, false), true);
                let text = text_of("glob", &args, &env(pad, true), true);
                assert!(text.len() <= MAX_TEXT_BYTES, "{format} {pad}");
                let is_cut = text.contains("text truncated");
                assert_eq!(is_cut, without.contains("text truncated"), "{format} {pad}");
                let p = |t: &str| t.matches('P').count();
                assert!(p(&text) >= p(&without), "{format} {pad}");
                if is_cut {
                    cut += 1;
                    assert!(text.contains("(cap + k_limit + repo_cap: h)"), "{format}");
                } else if text == without {
                    dropped += 1;
                } else {
                    named += 1;
                    assert!(text.contains("k_limit") && text.contains("repo_cap"));
                }
            }
            assert!(
                named > 0 && dropped > 0 && cut > 0,
                "{named} {dropped} {cut}"
            );
        }
    }
}
