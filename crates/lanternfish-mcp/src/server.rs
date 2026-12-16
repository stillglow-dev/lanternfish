//! The MCP server: newline-delimited JSON-RPC 2.0 over stdio, the
//! `initialize` / `ping` / `tools/list` / `tools/call` subset, and the tool
//! handlers. Tool failures (bad pattern, unknown repo or ref) come back as
//! `isError: true` results the model can read, not as JSON-RPC errors.

use std::io::{BufRead, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use lanternfish_core::Manifest;
use lanternfish_deps::Scope as DepScope;
use lanternfish_deps::query::{self, Filters, IMPACT_DEFAULT_SCOPES, Visible, parse_coordinate};
use lanternfish_index::generation::{Generation, SegmentCache};
use lanternfish_index::manifest_fingerprint;
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::files;
use crate::scope::{Scope, canonical_path, find_repo, resolve_ref, short_ref};
use crate::search::{self, Mode, Partial, Request};

/// Protocol version answered when the client sends none.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
/// Longest tool response, in bytes; longer ones are cut and say so.
pub const MAX_RESPONSE_BYTES: usize = 48 * 1024;
/// Default and maximum files per `search_code` call.
pub const DEFAULT_K: usize = 30;
/// See [`DEFAULT_K`].
pub const MAX_K: usize = 200;
/// Longest snippet line in `search_code` output.
pub const MAX_SNIPPET_BYTES: usize = 200;
/// Search budget per call.
pub const SEARCH_BUDGET: Duration = Duration::from_secs(10);

/// The loaded corpus.
#[derive(Debug)]
pub struct Server {
    manifest: Manifest,
    /// The current generation (base plus optional overlay), pinned against
    /// GC for the server's life when the index has `CURRENT`.
    index: Generation,
    deps: Option<Connection>,
}

impl Server {
    /// Open the index's current snapshot (checked against the manifest's
    /// fingerprint) and, if given, the dependency graph read-only. A
    /// snapshot with an incremental overlay is searched through its merged
    /// generation (base docs through the catalog minus tombstones and dead
    /// refs, plus the adds and the overlay docs), with `branch:` / `file:`
    /// applied before k.
    pub fn open(manifest: &Path, index_dir: &Path, deps_db: Option<&Path>) -> Result<Server> {
        let manifest = Manifest::load(manifest)
            .with_context(|| format!("loading manifest {}", manifest.display()))?;
        let fp = manifest_fingerprint(&manifest);
        let index = if lanternfish_index::snapshot::read_record(index_dir)?.is_some() {
            // Pinned: a later update's or compaction's GC leaves it alone.
            let g = Generation::open_current(index_dir, &SegmentCache::new())
                .with_context(|| format!("opening index {}", index_dir.display()))?;
            if g.manifest_fingerprint() != fp {
                bail!(
                    "index {} answers for another manifest (generation {}: {}, not {fp}); \
                     pass the current manifest",
                    index_dir.display(),
                    g.number(),
                    g.manifest_fingerprint()
                );
            }
            g
        } else {
            Generation::open(index_dir, Some(&fp))
                .with_context(|| format!("opening index {}", index_dir.display()))?
        };
        let deps = match deps_db {
            Some(p) => Some(lanternfish_deps::store::open_read_only(p)?),
            None => None,
        };
        Ok(Server {
            manifest,
            index,
            deps,
        })
    }

    /// Whether the deps tools are exposed.
    pub fn has_deps(&self) -> bool {
        self.deps.is_some()
    }

    /// Serve until stdin closes.
    pub fn serve(&self, input: impl BufRead, mut output: impl Write) -> Result<()> {
        for line in input.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Some(resp) = self.handle_line(&line) {
                serde_json::to_writer(&mut output, &resp)?;
                output.write_all(b"\n")?;
                output.flush()?;
            }
        }
        Ok(())
    }

    /// One message in, at most one message out (notifications get none).
    pub fn handle_line(&self, line: &str) -> Option<Value> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return Some(rpc_error(Value::Null, -32700, &format!("parse error: {e}"))),
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = id else {
            return None; // notification (e.g. notifications/initialized)
        };
        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": self.tool_list() })),
            "tools/call" => Ok(self.call(&params)),
            _ => Err((-32601, format!("method not found: {method}"))),
        };
        Some(match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((code, m)) => rpc_error(id, code, &m),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let version = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_PROTOCOL_VERSION);
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "lanternfish", "version": env!("CARGO_PKG_VERSION") },
            "instructions": self.instructions(),
        })
    }

    /// Server instructions. The search-only arm must not hear about deps.
    pub fn instructions(&self) -> String {
        let mut s = format!(
            "lanternfish searches a fixed corpus of {} git repositories (tier {}), at pinned \
             commits. Repo ids look like github.com/spf13/cobra or go.googlesource.com/sync. \
             Start with list_refs() to see every repo and its default branch. search_code \
             searches every repo's default branch unless the scope names branch:. Results \
             cite repo@ref:path:line. Use mode=repo_counts to see which repos match at all, \
             mode=files to list matching paths, and read_file to read a file.",
            self.manifest.repos.len(),
            self.manifest.tier
        );
        if self.has_deps() {
            s.push_str(
                " The deps_* tools answer package-dependency questions from a static graph of \
                 the manifests and lockfiles on each repo's default branch (Maven/Gradle, npm, \
                 Go, Cargo, PyPI, NuGet): who depends on a package, what a repo depends on, \
                 what it publishes, and the transitive impact of changing a repo. Every fact \
                 cites repo@ref:path#Lline.",
            );
        }
        s
    }

    /// The tool definitions.
    pub fn tool_list(&self) -> Vec<Value> {
        let mut tools = vec![
            tool(
                "search_code",
                "Regex or literal search over file contents across the whole corpus, one \
                 line at a time (lines split on \\n; a pattern cannot span lines). Returns \
                 repo@ref:path:line: text, grouped by file, up to k files (complete=false \
                 means more matched). Files come in index order, not by relevance: narrow \
                 with scope, or use mode=repo_counts (exhaustive per-repo counts) to see \
                 every repo that matches. Examples: {pattern: \"errgroup\\\\.WithContext\", \
                 mode: \"repo_counts\"}; {pattern: \"func NewRouter\", literal: true, scope: \
                 \"repo:gin file:\\\\.go$ -file:_test\\\\.go$\"}; to list files by name, \
                 {pattern: \".\", mode: \"files\", scope: \"file:(^|/)go\\\\.mod$\"}.",
                json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string", "description": "Rust regex syntax (Unicode off, no lookaround/backreferences), or literal text with literal=true."},
                        "literal": {"type": "boolean", "description": "Treat pattern as literal text. Default false (regex)."},
                        "ignore_case": {"type": "boolean", "description": "ASCII case-insensitive. Default false."},
                        "scope": {"type": "string", "description": "Space-separated terms: repo:REGEX (ORed), -repo:REGEX, file:REGEX (path regex, ANDed), -file:REGEX, branch:NAME (short branch/tag name or full ref; branch:* = every indexed ref). Default: every repo, default branch only."},
                        "mode": {"type": "string", "enum": ["matches", "files", "repo_counts"], "description": "matches (default): lines grouped by file. files: paths only. repo_counts: exhaustive per-repo file and line counts."},
                        "k": {"type": "integer", "description": "Files to return in matches/files mode (default 30, max 200)."},
                        "lines_per_file": {"type": "integer", "description": "Matching lines shown per file in matches mode (default 5, max 50)."}
                    },
                    "required": ["pattern"]
                }),
            ),
            tool(
                "read_file",
                "Read a file of a repo at a pinned ref (default: the repo's default branch), \
                 with line numbers. Returns at most 500 lines per call; pass next_offset as \
                 offset to continue.",
                json!({
                    "type": "object",
                    "properties": {
                        "repo": {"type": "string", "description": "Repo id, e.g. github.com/spf13/cobra."},
                        "ref": {"type": "string", "description": "Branch or tag (short or full name). Default: the default branch."},
                        "path": {"type": "string", "description": "Path from the repo root, e.g. cmd/root.go."},
                        "offset": {"type": "integer", "description": "First line, 1-based (default 1)."},
                        "limit": {"type": "integer", "description": "Lines to return (default 200, max 500)."}
                    },
                    "required": ["repo", "path"]
                }),
            ),
            tool(
                "list_refs",
                "With no repo: every repo in the corpus with its default branch and number of \
                 indexed refs. With repo: that repo's indexed branches and tags, and their \
                 pinned commits.",
                json!({
                    "type": "object",
                    "properties": {
                        "repo": {"type": "string", "description": "Repo id (optional)."}
                    }
                }),
            ),
        ];
        if self.has_deps() {
            tools.extend(deps_tools());
        }
        tools
    }

    /// `tools/call`: always a result; failures set `isError`.
    pub fn call(&self, params: &Value) -> Value {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params.get("arguments").cloned().unwrap_or(json!({}));
        let out = match name {
            "search_code" => self.search_code(&args),
            "read_file" => self.read_file(&args),
            "list_refs" => self.list_refs(&args),
            n if n.starts_with("deps_") && self.has_deps() => self.deps_call(n, &args),
            n => Err(anyhow::anyhow!("unknown tool {n:?}")),
        };
        match out {
            Ok(text) => json!({"content": [{"type": "text", "text": cap(text)}], "isError": false}),
            Err(e) => {
                json!({"content": [{"type": "text", "text": format!("error: {e:#}")}], "isError": true})
            }
        }
    }

    fn search_code(&self, a: &Value) -> Result<String> {
        let pattern = str_arg(a, "pattern")?.context("pattern is required")?;
        let mode = match str_arg(a, "mode")?.unwrap_or("matches") {
            "matches" => Mode::Matches,
            "files" => Mode::Files,
            "repo_counts" => Mode::RepoCounts,
            m => bail!("unknown mode {m:?}; use matches, files or repo_counts"),
        };
        let req = Request {
            pattern: pattern.to_owned(),
            regex: !bool_arg(a, "literal")?.unwrap_or(false),
            case_sensitive: !bool_arg(a, "ignore_case")?.unwrap_or(false),
            scope: Scope::parse(str_arg(a, "scope")?.unwrap_or(""))?,
            mode,
            k: usize_arg(a, "k")?.unwrap_or(DEFAULT_K).clamp(1, MAX_K),
            lines_per_file: usize_arg(a, "lines_per_file")?.unwrap_or(5).min(50),
            budget: SEARCH_BUDGET,
        };
        let resp = search::run(&self.index, &self.manifest, &req)?;
        let mut out = String::new();
        let status = match resp.partial {
            None => "complete=true".to_owned(),
            Some(Partial::KLimit) => format!(
                "complete=false (more than k={} files matched; raise k, narrow the scope, or \
                 use mode=repo_counts)",
                req.k
            ),
            Some(Partial::Budget) => format!(
                "complete=false (search budget of {}s ran out; results so far are shown; \
                 narrow the scope or the pattern)",
                SEARCH_BUDGET.as_secs()
            ),
        };
        match mode {
            Mode::RepoCounts => {
                let files: usize = resp.repo_counts.values().map(|c| c.files).sum();
                out.push_str(&format!(
                    "{status}; {} repos, {files} files matched\n",
                    resp.repo_counts.len()
                ));
                for (repo, c) in &resp.repo_counts {
                    out.push_str(&format!("{repo}  files={} lines={}\n", c.files, c.lines));
                }
            }
            Mode::Files | Mode::Matches => {
                out.push_str(&format!("{status}; {} files shown\n", resp.files.len()));
                for f in &resp.files {
                    let at = format!("{}@{}:{}", f.repo, short_ref(&f.ref_name), f.path);
                    if mode == Mode::Files {
                        out.push_str(&format!("{at}  ({} matching lines)\n", f.match_count));
                        continue;
                    }
                    for (n, text) in &f.lines {
                        out.push_str(&format!("{at}:{n}: {}\n", snippet(text)));
                    }
                    if f.match_count > f.lines.len() {
                        out.push_str(&format!(
                            "{at}: … {} more matching lines in this file\n",
                            f.match_count - f.lines.len()
                        ));
                    }
                }
            }
        }
        Ok(out)
    }

    fn read_file(&self, a: &Value) -> Result<String> {
        let repo = find_repo(
            &self.manifest,
            str_arg(a, "repo")?.context("repo is required")?,
        )?;
        let r = resolve_ref(repo, str_arg(a, "ref")?)?;
        let path = canonical_path(str_arg(a, "path")?.context("path is required")?)?;
        let offset = usize_arg(a, "offset")?.unwrap_or(1);
        let limit = usize_arg(a, "limit")?.unwrap_or(200);
        // The index's own rules for this path (review LOW): content it
        // never indexed is not served here either.
        let w = files::read(repo, r, path, offset, limit, self.index.content_rules())?;
        let mut out = format!(
            "{}@{}:{path}  lines {}-{} of {}{}\n",
            repo.repo_id,
            short_ref(&r.name),
            w.lines.first().map_or(0, |l| l.0),
            w.lines.last().map_or(0, |l| l.0),
            w.total_lines,
            match w.next_offset {
                Some(n) => format!("  next_offset={n}"),
                None => String::new(),
            }
        );
        for (n, text) in &w.lines {
            out.push_str(&format!("{n:>6}\t{text}\n"));
        }
        Ok(out)
    }

    fn list_refs(&self, a: &Value) -> Result<String> {
        let mut out = String::new();
        match str_arg(a, "repo")? {
            None => {
                out.push_str(&format!("{} repos\n", self.manifest.repos.len()));
                for r in &self.manifest.repos {
                    out.push_str(&format!(
                        "{}  default={}  refs={}\n",
                        r.repo_id,
                        short_ref(&r.default_branch),
                        r.refs.len()
                    ));
                }
            }
            Some(g) => {
                let r = find_repo(&self.manifest, g)?;
                out.push_str(&format!(
                    "{}  default={}\n",
                    r.repo_id,
                    short_ref(&r.default_branch)
                ));
                for rf in &r.refs {
                    out.push_str(&format!(
                        "{}  {}\n",
                        short_ref(&rf.name),
                        &rf.commit[..rf.commit.len().min(12)]
                    ));
                }
            }
        }
        Ok(out)
    }

    fn deps_call(&self, name: &str, a: &Value) -> Result<String> {
        let conn = self.deps.as_ref().context("deps are disabled")?;
        // Single user, no auth: every repo is visible. A multi-user server
        // passes the caller's grants here (D18).
        let vis = Visible::All;
        let mut f = Filters {
            limit: usize_arg(a, "limit")?.unwrap_or(50).clamp(1, 500),
            include_nonprimary: bool_arg(a, "include_nonprimary")?.unwrap_or(false),
            include_transitive: bool_arg(a, "include_transitive")?.unwrap_or(false),
            include_internal: false,
            scopes: Vec::new(),
        };
        let v = match name {
            "deps_dependents" => {
                let c =
                    parse_coordinate(str_arg(a, "coordinate")?.context("coordinate is required")?)?;
                serde_json::to_value(query::dependents(
                    conn,
                    &c,
                    str_arg(a, "version_range")?,
                    &f,
                    &vis,
                )?)?
            }
            "deps_dependencies" => {
                f.include_internal = bool_arg(a, "include_internal")?.unwrap_or(false);
                let repo = find_repo(
                    &self.manifest,
                    str_arg(a, "repo")?.context("repo is required")?,
                )?;
                serde_json::to_value(query::dependencies(conn, &repo.repo_id, &f, &vis)?)?
            }
            "deps_publishes" => {
                let repo = find_repo(
                    &self.manifest,
                    str_arg(a, "repo")?.context("repo is required")?,
                )?;
                serde_json::to_value(query::publishes(conn, &repo.repo_id, &f, &vis)?)?
            }
            "deps_resolve" => {
                let c =
                    parse_coordinate(str_arg(a, "coordinate")?.context("coordinate is required")?)?;
                serde_json::to_value(query::resolve(conn, &c, &vis)?)?
            }
            "deps_impact" => {
                let repo = find_repo(
                    &self.manifest,
                    str_arg(a, "repo")?.context("repo is required")?,
                )?;
                let mut follow = IMPACT_DEFAULT_SCOPES.to_vec();
                if bool_arg(a, "include_test")?.unwrap_or(false) {
                    follow.extend([DepScope::Test, DepScope::Dev, DepScope::Import]);
                }
                if bool_arg(a, "include_build_plugin")?.unwrap_or(false) {
                    follow.push(DepScope::BuildPlugin);
                }
                if bool_arg(a, "include_other")?.unwrap_or(false) {
                    follow.push(DepScope::Other);
                }
                follow.sort();
                follow.dedup();
                let depth = usize_arg(a, "max_depth")?.unwrap_or(8);
                serde_json::to_value(query::impact(
                    conn,
                    &repo.repo_id,
                    &follow,
                    depth,
                    &f,
                    &vis,
                )?)?
            }
            n => bail!("unknown tool {n:?}"),
        };
        Ok(serde_json::to_string(&v)?)
    }
}

fn deps_tools() -> Vec<Value> {
    let coord = "Package coordinate as ecosystem:name, e.g. go:golang.org/x/sync, \
                 maven:com.squareup.okhttp3:okhttp, npm:express, cargo:serde, pypi:requests, \
                 nuget:Newtonsoft.Json. A Go package path resolves to its module by prefix.";
    let common = json!({
        "limit": {"type": "integer", "description": "Most entries returned (default 50, max 500)."},
        "include_nonprimary": {"type": "boolean", "description": "Also count fixture, example, vendored and build-logic modules. Default false."},
        "include_transitive": {"type": "boolean", "description": "Also count lockfile-only / Go // indirect pins. Default false."}
    });
    let with = |extra: Value, required: &[&str]| {
        let mut props = common.as_object().cloned().unwrap_or_default();
        if let Value::Object(e) = extra {
            props.extend(e);
        }
        json!({"type": "object", "properties": props, "required": required})
    };
    vec![
        tool(
            "deps_dependents",
            "Which repos and modules in the corpus depend on a package coordinate, with the \
             declared/locked version and a citation for each edge. Hidden counts say what the \
             default filters left out.",
            with(
                json!({
                    "coordinate": {"type": "string", "description": coord},
                    "version_range": {"type": "string", "description": "Keep only dependents whose version is in this range (the ecosystem's grammar)."}
                }),
                &["coordinate"],
            ),
        ),
        tool(
            "deps_dependencies",
            "Everything a repo's modules depend on, and how each edge resolved (cross-repo to \
             another corpus repo, external, unresolved), with citations.",
            with(
                json!({
                    "repo": {"type": "string", "description": "Repo id, e.g. github.com/spf13/cobra."},
                    "include_internal": {"type": "boolean", "description": "Also list same-repo edges. Default false."}
                }),
                &["repo"],
            ),
        ),
        tool(
            "deps_publishes",
            "The package coordinates a repo publishes (from its manifests), with how many \
             other repos use each.",
            with(
                json!({"repo": {"type": "string", "description": "Repo id."}}),
                &["repo"],
            ),
        ),
        tool(
            "deps_resolve",
            "Which corpus repo (if any) publishes a coordinate, with confidence and citation.",
            with(
                json!({"coordinate": {"type": "string", "description": coord}}),
                &["coordinate"],
            ),
        ),
        tool(
            "deps_impact",
            "Transitive dependents of a repo (takes a repo id, e.g. go.googlesource.com/sync, \
             not a coordinate): a breadth-first walk over reverse cross-repo edges with depth \
             and one cited witness path per dependent. By default follows compile/runtime-like \
             scopes only; set include_test for test/dev/BOM-import edges.",
            with(
                json!({
                    "repo": {"type": "string", "description": "Repo id of the changed repo."},
                    "max_depth": {"type": "integer", "description": "Depth cap (default 8)."},
                    "include_test": {"type": "boolean", "description": "Follow test, dev and BOM-import edges too."},
                    "include_build_plugin": {"type": "boolean", "description": "Follow build-plugin edges too."},
                    "include_other": {"type": "boolean", "description": "Follow unmapped Gradle configurations too."}
                }),
                &["repo"],
            ),
        ),
    ]
}

fn tool(name: &str, description: &str, schema: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": schema,
        "annotations": {"readOnlyHint": true, "openWorldHint": false},
    })
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn str_arg<'a>(a: &'a Value, k: &str) -> Result<Option<&'a str>> {
    match a.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(v) => bail!("{k} must be a string, got {v}"),
    }
}

fn bool_arg(a: &Value, k: &str) -> Result<Option<bool>> {
    match a.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(Value::String(s)) if s == "true" || s == "false" => Ok(Some(s == "true")),
        Some(v) => bail!("{k} must be a boolean, got {v}"),
    }
}

fn usize_arg(a: &Value, k: &str) -> Result<Option<usize>> {
    match a.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(|n| Some(usize::try_from(n).unwrap_or(usize::MAX)))
            .with_context(|| format!("{k} must be a non-negative integer")),
        Some(Value::String(s)) => {
            Ok(Some(s.parse().with_context(|| {
                format!("{k} must be a non-negative integer")
            })?))
        }
        Some(v) => bail!("{k} must be an integer, got {v}"),
    }
}

/// Cut a snippet to [`MAX_SNIPPET_BYTES`] on a char boundary, trimming
/// leading indentation.
pub fn snippet(s: &str) -> String {
    let t = s.trim_start();
    if t.len() <= MAX_SNIPPET_BYTES {
        return t.to_owned();
    }
    let mut end = MAX_SNIPPET_BYTES;
    while !t.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &t[..end])
}

/// Cut a response to [`MAX_RESPONSE_BYTES`] at a line boundary, and say so.
pub fn cap(s: String) -> String {
    if s.len() <= MAX_RESPONSE_BYTES {
        return s;
    }
    let mut end = MAX_RESPONSE_BYTES;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let end = s[..end].rfind('\n').map_or(end, |i| i + 1);
    format!(
        "{}\n[response truncated at {} of {} bytes; narrow the request (scope, k, limit)]\n",
        &s[..end],
        end,
        s.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_responses_on_a_line() {
        let s = "abc\n".repeat(MAX_RESPONSE_BYTES / 2);
        let c = cap(s);
        assert!(c.len() < MAX_RESPONSE_BYTES + 200);
        assert!(c.contains("[response truncated"));
        assert_eq!(cap("short".into()), "short");
    }

    #[test]
    fn snippets() {
        assert_eq!(snippet("   x"), "x");
        let long = "é".repeat(200);
        let s = snippet(&long);
        assert!(s.ends_with('…'));
        assert!(s.len() <= MAX_SNIPPET_BYTES + '…'.len_utf8());
    }

    #[test]
    fn args() {
        let a = json!({"s": "x", "b": "true", "n": 3, "bad": [1]});
        assert_eq!(str_arg(&a, "s").unwrap(), Some("x"));
        assert_eq!(str_arg(&a, "missing").unwrap(), None);
        assert!(str_arg(&a, "n").is_err());
        assert_eq!(bool_arg(&a, "b").unwrap(), Some(true));
        assert_eq!(usize_arg(&a, "n").unwrap(), Some(3));
        assert!(usize_arg(&a, "bad").is_err());
    }
}
