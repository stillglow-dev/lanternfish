//! The Claude Code plugin (`docs/agents`, listed by
//! `.claude-plugin/marketplace.json`) stays installable and in step with
//! the server. The field names are the documented ones:
//! <https://code.claude.com/docs/en/plugins-reference> and
//! <https://code.claude.com/docs/en/plugins/marketplace-reference>.

use std::collections::BTreeSet;
use std::path::Path;

use lanternfish_server::tools::{INSTRUCTIONS, TOOL_NAMES, definitions};
use serde_json::{Value, json};

use super::{backticked, fenced, read, root};

const MARKETPLACE: &str = ".claude-plugin/marketplace.json";
const PLUGIN: &str = "docs/agents";

/// The documented top-level fields of `plugin.json` that this plugin may
/// use. Left out on purpose: `version` (a pinned one keeps users on an old
/// skill until somebody changes it), `skills` (the default directory is the
/// one source) and everything that runs code or asks for a value.
const PLUGIN_FIELDS: [&str; 9] = [
    "name",
    "displayName",
    "description",
    "author",
    "homepage",
    "repository",
    "license",
    "keywords",
    "mcpServers",
];

fn parse(rel: &str) -> Value {
    serde_json::from_str(&read(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn plugin() -> Value {
    parse(&format!("{PLUGIN}/.claude-plugin/plugin.json"))
}

fn assert_fields(what: &str, v: &Value, allowed: &[&str]) {
    for k in v.as_object().unwrap_or_else(|| panic!("{what}")).keys() {
        assert!(allowed.contains(&k.as_str()), "{what}: field {k}");
    }
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| panic!("no {key}"))
}

/// The skill directories the plugin serves (its default `skills/`).
fn skills() -> BTreeSet<String> {
    std::fs::read_dir(root().join(PLUGIN).join("skills"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

#[test]
fn plugin_manifests_have_documented_fields_and_existing_paths() {
    let m = parse(MARKETPLACE);
    assert_fields(
        "marketplace",
        &m,
        &["name", "description", "owner", "plugins"],
    );
    assert_eq!(text(&m, "name"), "lanternfish");
    assert_fields("owner", &m["owner"], &["name", "url"]);
    text(&m["owner"], "name");
    let entries = m["plugins"].as_array().expect("plugins");
    assert_eq!(entries.len(), 1);
    let e = &entries[0];
    assert_fields("entry", e, &["name", "source", "description"]);

    // The source is relative to the marketplace root, starts with `./` and
    // stays inside it.
    let source = text(e, "source");
    let rel = source.strip_prefix("./").expect("a ./ path");
    assert!(!rel.split('/').any(|c| c == ".."), "{source}");
    assert_eq!(rel, PLUGIN);
    assert!(
        root()
            .join(rel)
            .join(".claude-plugin/plugin.json")
            .is_file()
    );

    let p = plugin();
    assert_fields("plugin.json", &p, &PLUGIN_FIELDS);
    assert_eq!(p["name"], e["name"], "the two names must be the same");
    assert_eq!(p["description"], e["description"]);
    assert_fields("author", &p["author"], &["name", "url"]);
    text(&p["author"], "name");
    assert_eq!(p["license"], "Apache-2.0");
    assert!(text(&p, "homepage").starts_with("https://"));
    let words = p["keywords"].as_array().expect("keywords");
    assert!(words.iter().all(Value::is_string));

    // Components in default places that the manifest does not show.
    for other in [
        ".mcp.json",
        ".lsp.json",
        "hooks",
        "commands",
        "agents",
        "bin",
        "monitors",
        "SKILL.md",
    ] {
        assert!(!root().join(PLUGIN).join(other).exists(), "{other}");
    }
}

/// The plugin starts the user's own `lfrg` from `PATH` and nothing else: no
/// address, token, environment or path is in the entry.
#[test]
fn plugin_server_is_the_users_lfrg_and_holds_no_setting() {
    assert_eq!(
        plugin()["mcpServers"],
        json!({"lanternfish": {"command": "lfrg", "args": ["mcp"]}})
    );
}

/// The plugin serves the kit's own skill files: each has a name and a
/// description, and no second copy of one is tracked.
#[test]
fn plugin_skills_are_the_only_copy() {
    let dirs = skills();
    assert!(dirs.contains("lanternfish-search"), "{dirs:?}");
    for d in &dirs {
        let s = read(&format!("{PLUGIN}/skills/{d}/SKILL.md"));
        let head = s.strip_prefix("---\n").expect("frontmatter");
        let head = head.split_once("\n---\n").expect("frontmatter's end").0;
        assert!(head.lines().any(|l| l == format!("name: {d}")), "{d}");
        assert!(head.lines().any(|l| l.starts_with("description: ")), "{d}");
    }
    let found: BTreeSet<String> = super::tracked_markdown()
        .into_iter()
        .filter(|f| Path::new(f).file_name().is_some_and(|n| n == "SKILL.md"))
        .filter(|f| f.contains("lanternfish-"))
        .collect();
    let want: BTreeSet<String> = dirs
        .iter()
        .map(|d| format!("{PLUGIN}/skills/{d}/SKILL.md"))
        .collect();
    assert_eq!(found, want);
}

/// Names with an underscore that the skills use for something other than a
/// tool: arguments, answer fields, modes and reasons.
const NOT_TOOLS: [&str; 29] = [
    "cut_line_bytes",
    "cut_lines",
    "excluded_by_config",
    "file_too_large",
    "index_lag_s",
    "index_stale",
    "k_limit",
    "lfs_pointer",
    "next_offset",
    "non_utf8_path",
    "occurrence_count",
    "perm_stale",
    "query_note",
    "ref_not_indexed",
    "ref_stale",
    "refs_unnameable",
    "repo_cap",
    "repo_counts",
    "repo_held",
    "repo_unavailable",
    "setup_skipped",
    "skipped_hint",
    "snapshot_expired",
    "sync_error",
    "tree_unavailable",
    "truncation_reason",
    "unknown_commit",
    "unknown_ref",
    "unsupported_mode",
];

/// The names in `md` that are written as a tool and that the default tool
/// set does not serve.
fn unserved(md: &str) -> Vec<String> {
    let mut bad = Vec::new();
    let prose: String = {
        // Fenced JSON holds arguments, not tool names.
        let mut inside = false;
        md.lines()
            .filter(|l| {
                let fence = l.starts_with("```");
                inside ^= fence;
                !fence && !inside
            })
            .map(|l| format!("{l}\n"))
            .collect()
    };
    for t in backticked(&prose) {
        let ident = t.contains('_') && t.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
        if ident && !TOOL_NAMES.contains(&t) && !NOT_TOOLS.contains(&t) {
            bad.push(t.to_string());
        }
    }
    // A table row `| question | `tool` … |`, and a `**Call `x`** (`tool`)`.
    for l in prose.lines() {
        let called = l
            .strip_prefix("**Call `")
            .and_then(|r| r.split_once("** (`"))
            .map(|(_, r)| r);
        let row = l.split(" | `").nth(1);
        for t in called.into_iter().chain(row) {
            let t = t.split('`').next().unwrap();
            let word = t.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
            if word && !TOOL_NAMES.contains(&t) && !NOT_TOOLS.contains(&t) {
                bad.push(t.to_string());
            }
        }
    }
    bad
}

#[test]
fn plugin_skills_name_only_served_tools() {
    for d in skills() {
        let s = read(&format!("{PLUGIN}/skills/{d}/SKILL.md"));
        assert_eq!(unserved(&s), Vec::<String>::new(), "{d}");
        assert!(TOOL_NAMES.iter().any(|t| s.contains(&format!("`{t}`"))));
    }
    // The check sees a wrong name in each place a skill names a tool.
    for bad in [
        "Use `verify_claims` first.\n",
        "| Paths by pattern | `globb` `{\"pattern\": \"x\"}` |\n",
        "**Call `refs`** (`listrefs`):\n",
    ] {
        assert!(!unserved(bad).is_empty(), "{bad}");
    }
}

/// The install and uninstall commands name this repository, the plugin and
/// the marketplace as the manifests do.
#[test]
fn readme_installs_and_uninstalls_the_plugin() {
    let (m, p) = (parse(MARKETPLACE), plugin());
    let (market, name) = (text(&m, "name"), text(&p, "name"));
    let repo = text(&p, "repository")
        .strip_prefix("https://github.com/")
        .expect("a GitHub repository");
    let blocks = fenced(&read(&format!("{PLUGIN}/README.md")), "bash").concat();
    for want in [
        format!("claude plugin marketplace add {repo}"),
        format!("claude plugin install {name}@{market}"),
        format!("claude plugin update {name}@{market}"),
        format!("claude plugin uninstall {name}@{market}"),
        format!("claude plugin marketplace remove {market}"),
    ] {
        assert!(blocks.lines().any(|l| l == want), "{want}");
    }
}

/// `md` with every run of whitespace as one space, so that a phrase is found
/// wherever its line breaks.
fn flat(md: &str) -> String {
    md.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn kit(rel: &str) -> String {
    flat(&read(&format!("{PLUGIN}/{rel}")))
}

/// The description of `tool`'s `refs` argument.
fn refs_argument(tool: &str) -> String {
    let defs = definitions();
    let d = defs.iter().find(|d| d["name"] == tool).expect(tool);
    let refs = &d["inputSchema"]["properties"]["refs"];
    text(refs, "description").to_string()
}

const SEARCH: &str = "skills/lanternfish-search/SKILL.md";
const FIXES: &str = "skills/lanternfish-fix-coverage/SKILL.md";
const SNIPPET: &str = "AGENTS-snippet.md";
/// What an agent reads as its instructions.
const AGENT_TEXTS: [&str; 3] = [SEARCH, FIXES, SNIPPET];

fn source(rel: &str) -> String {
    read(&format!("{PLUGIN}/{rel}"))
}

/// The sentences, halves of sentences and table cells of `md`.
fn clauses(md: &str) -> Vec<String> {
    flat(md)
        .replace(".** ", ". ")
        .replace("; ", ". ")
        .replace(" | ", ". ")
        .replace(" - ", ". ")
        .split(". ")
        .map(str::to_string)
        .collect()
}

/// An absence covers only the refs that were searched: without `refs`, the
/// default branches.
fn wrong_on_default_branches(md: &str) -> Vec<String> {
    let all = clauses(md);
    let mut bad = Vec::new();
    let mut only = false;
    let mut said = false;
    for c in &all {
        let low = c.to_lowercase();
        if low.contains("without `refs`") {
            said = true;
            only |= low.contains("only") && low.contains("default branch");
            let turned = ["every", " all ", "not only", "not just", "never"];
            if !low.contains("default branch") || turned.iter().any(|w| low.contains(w)) {
                bad.push(c.clone());
            }
        }
        // The worked call without `refs`, and the one tool whose default differs.
        if c.contains(r#"`{"query": "X"}`"#) && !low.contains("default branch") {
            bad.push(c.clone());
        }
        if c.contains("`where_else` searches") && !c.contains("every indexed ref") {
            bad.push(c.clone());
        }
        // Each glob goes with what it covers.
        for part in low.replace("indexed ", "").split(", ") {
            let tags = part.contains("branch and tag") || part.contains("for tags");
            let branches = !tags && part.contains("for every branch");
            if (tags && part.contains("refs/heads/")) || (branches && part.contains("refs/**")) {
                bad.push(part.to_string());
            }
        }
    }
    if !(said && only) {
        bad.push("nothing says that without `refs` only default branches are searched".into());
    }
    bad
}

/// An absence covers only the repositories that the caller can read.
fn wrong_on_readable_repositories(md: &str) -> Vec<String> {
    let mut bad = Vec::new();
    let mut covers = false;
    for c in clauses(md) {
        let low = c.to_lowercase();
        let read = low.contains("you can read");
        if low.contains("covers only") {
            covers |= read;
            if !read {
                bad.push(c.clone());
            }
        }
        let wide = ["exhaustive count", "exhaustive over", "match across"];
        if wide.iter().any(|w| low.contains(w)) && !read {
            bad.push(c.clone());
        }
    }
    // Quoted claims, outside code spans (JSON has quotes of its own).
    let prose: String = flat(md).split('`').step_by(2).collect::<Vec<_>>().join("X");
    let parts: Vec<&str> = prose.split('"').collect();
    for i in (1..parts.len()).step_by(2) {
        let claim = parts[i].to_lowercase();
        let absence = ["no repo", "no other repo", "no hit"];
        let forbidden = ["never ", "never say "]
            .iter()
            .any(|w| parts[i - 1].to_lowercase().ends_with(w));
        if absence.iter().any(|w| claim.starts_with(w))
            && !forbidden
            && !claim.contains("you can read")
        {
            bad.push(parts[i].to_string());
        }
    }
    if !covers {
        bad.push("nothing says that an answer covers only what you can read".into());
    }
    bad
}

/// `index_lag_s: null` is an unknown lag, never a caught-up index.
fn wrong_on_null_lag(md: &str) -> Vec<String> {
    let mut bad = Vec::new();
    let mut said = false;
    for c in clauses(md) {
        let low = c.to_lowercase();
        if low.contains("caught up") || low.contains("up to date") {
            bad.push(c.clone());
        }
        // That the text has no lag line for it says nothing about its meaning.
        if low.contains("`null`") && low.contains("lag") && !low.contains("no lag line") {
            let unknown =
                low.contains("does not track the lag") || low.contains("lag is not known");
            said |= unknown;
            if !unknown {
                bad.push(c.clone());
            }
        }
    }
    if !said {
        bad.push("nothing says what a `null` lag means".into());
    }
    bad
}

#[test]
fn kit_says_what_an_absence_covers() {
    for tool in ["search_code", "glob"] {
        let d = refs_argument(tool);
        assert!(d.contains("default: each repo's default branch"), "{tool}");
    }
    assert!(refs_argument("where_else").contains("default: every visible ref"));
    assert!(
        INSTRUCTIONS
            .contains("With no `refs` and no rev: term it searches each repo's default branch")
    );
    let none = Vec::<String>::new();
    for file in [SEARCH, SNIPPET, "README.md"] {
        let s = source(file);
        assert_eq!(wrong_on_default_branches(&s), none, "{file}");
        assert_eq!(wrong_on_readable_repositories(&s), none, "{file}");
        assert!(s.contains("`index_lag_s` above zero"), "{file}");
        assert!(
            flat(&s).contains("no repository that you can read calls X, on the refs searched"),
            "{file}"
        );
    }
    let fixes = source(FIXES);
    assert_eq!(wrong_on_readable_repositories(&fixes), none);
    assert!(flat(&fixes).contains("no hit in a repository that you can read"));
    for file in AGENT_TEXTS {
        assert_eq!(wrong_on_null_lag(&source(file)), none, "{file}");
    }
}

#[test]
fn absence_checks_see_the_opposite() {
    let good = "Without `refs` it searches only each default branch.\n";
    assert!(wrong_on_default_branches(good).is_empty());
    for bad in [
        "Without `refs` it searches every branch.\n",
        "Without `refs` it searches not only each default branch.\n",
        "Pass `refs` to search only the default branch.\n",
    ] {
        assert!(!wrong_on_default_branches(bad).is_empty(), "{bad}");
    }
    let good = "An answer covers only what you can read.\n";
    assert!(wrong_on_readable_repositories(good).is_empty());
    for bad in [
        "An answer covers only the repositories.\n",
        "Say \"no repository calls X\".\n",
    ] {
        let md = format!("{good}{bad}");
        assert!(!wrong_on_readable_repositories(&md).is_empty(), "{bad}");
    }
    let good = "`null` means that the server does not track the lag.\n";
    assert!(wrong_on_null_lag(good).is_empty());
    for bad in [
        "A `null` lag means that the index is caught up.\n",
        "A `null` lag is the same as zero.\n",
    ] {
        assert!(
            !wrong_on_null_lag(&format!("{good}{bad}")).is_empty(),
            "{bad}"
        );
    }
}

/// Code spans of the agent's texts that are single words and are neither a
/// tool, an argument nor an argument's value: answer fields, reasons, query
/// terms, program names and the recipe's own names.
const OTHER_WORDS: &str = "also binary budget cap changed commit complete contains \
    cursor cut_line_bytes cut_lines excluded_by_config file_too_large files found full \
    generation hint index_lag_s index_stale k_limit kind lanternfish lfrg lfs_pointer \
    next_offset non_utf8_path none null occurrence_count overflow param perm_stale \
    query_note read reason ref_not_indexed ref_stale refs-part refs_unnameable repo_cap \
    repo_held repo_unavailable results.cursor scope.path search setup_skipped short \
    skipped_hint snapshot_expired submodule suggested symlink sync_error tree_unavailable \
    text_lossy truncation_reason unclassified unknown_commit unknown_ref unsupported_mode";

fn schema(tool: &str) -> Value {
    let defs = definitions();
    let d = defs.iter().find(|d| d["name"] == tool).expect(tool);
    d["inputSchema"].clone()
}

/// The argument names and listed values of `s`, at every depth.
fn names(s: &Value, out: &mut BTreeSet<String>) {
    for (k, v) in s["properties"].as_object().into_iter().flatten() {
        out.insert(k.clone());
        names(v, out);
    }
    for e in s["enum"].as_array().into_iter().flatten() {
        out.extend(e.as_str().map(str::to_string));
    }
}

/// `v` fits the schema `s`: names, types, listed values and bounds. A
/// `<NAME>` of the recipe stands for any string.
fn fits(s: &Value, v: &Value) -> bool {
    let kind = match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "integer",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let typed = match &s["type"] {
        Value::Array(a) => a.iter().any(|t| t == kind),
        t => t == kind,
    };
    let listed = s["enum"]
        .as_array()
        .is_none_or(|e| e.contains(v) || v.as_str().is_some_and(|v| v.starts_with('<')));
    let bounded = v.as_i64().is_none_or(|n| {
        s["minimum"].as_i64().is_none_or(|m| n >= m) && s["maximum"].as_i64().is_none_or(|m| n <= m)
    });
    let within = match v {
        Value::Array(a) => a.iter().all(|x| fits(&s["items"], x)),
        Value::Object(o) => o.iter().all(|(k, x)| fits(&s["properties"][k], x)),
        _ => true,
    };
    typed && listed && bounded && within
}

/// `v` is a whole call of `tool`.
fn is_call(tool: &str, v: &Value) -> bool {
    let s = schema(tool);
    let required = s["required"].as_array().into_iter().flatten();
    fits(&s, v)
        && required
            .filter_map(Value::as_str)
            .all(|k| v.get(k).is_some())
}

/// The names, calls and arguments in `md` that the server does not have.
fn misnamed(md: &str) -> Vec<String> {
    let mut known: BTreeSet<String> = OTHER_WORDS.split_whitespace().map(str::to_string).collect();
    known.extend(TOOL_NAMES.iter().map(|t| t.to_string()));
    for t in TOOL_NAMES {
        names(&schema(t), &mut known);
    }
    let mut bad = Vec::new();
    // The recipe's fenced calls: `**Call `x`** (`tool`)`, then the JSON.
    let mut tool = None;
    let mut json_block: Option<String> = None;
    let mut prose = String::new();
    for l in md.lines() {
        if let Some(r) = l.strip_prefix("**Call `") {
            tool = r
                .split_once("** (`")
                .and_then(|(_, r)| r.split('`').next())
                .and_then(|t| TOOL_NAMES.iter().find(|n| **n == t));
        }
        match (&mut json_block, l) {
            (None, "```json") => json_block = Some(String::new()),
            (Some(b), "```") => {
                let call = serde_json::from_str(b).ok();
                if !tool.zip(call).is_some_and(|(t, v)| is_call(t, &v)) {
                    bad.push(b.clone());
                }
                json_block = None;
            }
            (Some(b), l) => b.push_str(l),
            (None, l) => {
                prose.push_str(l);
                prose.push('\n');
            }
        }
    }
    for c in clauses(&prose) {
        let mut named = None;
        for span in c.split('`').skip(1).step_by(2) {
            if let Some(t) = TOOL_NAMES.iter().find(|t| **t == span) {
                named = Some(*t);
            }
            let word = span.starts_with(|c: char| c.is_ascii_lowercase())
                && span
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b));
            // `complete: false`, `file:`: the name before the colon.
            let field = span.split_once(':').map(|(k, _)| k).filter(|k| {
                !k.is_empty() && k.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            });
            let zoekt = ["file", "lang", "rev", "index lag", "skipped"];
            if (word && !known.contains(span))
                || field.is_some_and(|k| !known.contains(k) && !zoekt.contains(&k))
            {
                bad.push(span.to_string());
            } else if span.len() > 1 && span.starts_with('{') {
                let ok = serde_json::from_str(span).is_ok_and(|v| match named {
                    Some(t) => is_call(t, &v),
                    None => TOOL_NAMES.iter().any(|t| is_call(t, &v)),
                });
                if !ok {
                    bad.push(span.to_string());
                }
            } else if span.starts_with('"') && span != r#""searchable": false"# {
                // Some arguments, without the braces.
                let ok = serde_json::from_str::<Value>(&format!("{{{span}}}"))
                    .is_ok_and(|v| TOOL_NAMES.iter().any(|t| fits(&schema(t), &v)));
                if !ok {
                    bad.push(span.to_string());
                }
            }
        }
    }
    bad
}

/// The numbers in `md` that stand just before `unit`.
fn numbers_before(md: &str, unit: &str) -> Vec<u64> {
    let s = flat(md);
    s.match_indices(unit)
        .filter_map(|(i, _)| {
            let head = &s[..i];
            let n: String = head
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit() || *c == ',')
                .filter(char::is_ascii_digit)
                .collect();
            n.chars().rev().collect::<String>().parse().ok()
        })
        .collect()
}

#[test]
fn agent_texts_name_what_the_server_has() {
    for file in AGENT_TEXTS {
        let mut s = source(file);
        if file == SNIPPET {
            s = fenced(&s, "markdown").concat();
        }
        assert_eq!(misnamed(&s), Vec::<String>::new(), "{file}");
    }
    // Limits in prose, against the schema and the server's constants.
    let read_lines = schema("read_file")["properties"]["limit"]["maximum"].as_u64();
    let search = source(SEARCH);
    assert_eq!(
        numbers_before(&search, "-line windows"),
        [read_lines.unwrap()]
    );
    let fixes = source(FIXES);
    assert_eq!(
        numbers_before(&fixes, " bytes and "),
        [lanternfish_server::where_else::MAX_SNIPPET_BYTES as u64]
    );
    assert_eq!(
        numbers_before(&fixes, " lines. -"),
        [lanternfish_server::where_else::MAX_SNIPPET_LINES as u64]
    );
    // The longest ref name that is stored, as sync and the server check it.
    let max = lanternfish_server::canon::MAX_REF_LEN;
    assert_eq!(numbers_before(&search, " bytes, a control"), [max as u64]);
    let name = |len: usize| format!("refs/heads/{}", "a".repeat(len - "refs/heads/".len()));
    assert!(lanternfish_scm::model::valid_ref_name(&name(max)));
    assert!(!lanternfish_scm::model::valid_ref_name(&name(max + 1)));
    // The recipe needs whole answers: each `k` is the tool's largest.
    let mut tool = "";
    let mut seen = 0;
    for l in fixes.lines() {
        if let Some(r) = l.strip_prefix("**Call `") {
            tool = r.split("** (`").nth(1).unwrap().split('`').next().unwrap();
        }
        if l.starts_with('{') {
            let v: Value = serde_json::from_str(l).unwrap();
            if let Some(k) = v.get("k") {
                assert_eq!(*k, schema(tool)["properties"]["k"]["maximum"], "{tool}");
                seen += 1;
            }
            // And every ref, where the recipe names them itself.
            if let Some(refs) = v.get("refs") {
                assert_eq!(*refs, json!(["refs/**"]), "{tool}");
            }
        }
    }
    assert_eq!(seen, 2);
}

#[test]
fn name_check_sees_wrong_names_and_limits() {
    for bad in [
        "Use `globb` for paths.",
        "Pass `ref` for others: `refz`.",
        "`search_code` `{\"querry\": \"X\"}`",
        "`search_code` `{\"query\": \"X\", \"mode\": \"counts\"}`",
        "`search_code` `{\"query\": \"X\", \"k\": 100000}`",
        "`glob` `{\"query\": \"X\"}`",
        "Add `\"mode\": \"close\"`.",
        "**Call `x`** (`list_refs`):\n```json\n{\"repo\": \"<REPO>\", \"contain\": \"a\"}\n```",
    ] {
        assert!(!misnamed(bad).is_empty(), "{bad}");
    }
}

/// What the README says of Claude Code, as seen with 2.1.358 and in its
/// documentation. The messages that are `lfrg`'s own are in its source.
#[test]
fn readme_says_what_claude_code_does_with_the_plugin() {
    let s = kit("README.md");
    for want in [
        // Which program starts.
        "can set `PATH` in `.claude/settings.json`",
        "`claude -p` does not ask",
        // Updates.
        "each new commit in this repository counts as an update",
        // What stays on disk.
        "`~/.claude/plugins/cache/lanternfish`",
        // `claude mcp list`.
        "`ENOENT: Executable not found in $PATH: \"stdio\"`",
        "`CONNECTION_CLOSED: Connection closed`",
        "`-32000: lanternfish: cannot reach the server: …`",
        "`Not checked (folder not trusted; …)`",
        "new sessions do not start the server for 15 minutes",
        // Which entry wins.
        "Do not rely on `--scope user`",
        "local, then project, then user",
        "starts the servers in a project's `.mcp.json`",
    ] {
        assert!(s.contains(want), "{want}");
    }
    assert!(!s.contains("each commit that changes it"));
    let mcp = read("crates/lanternfish-client/src/mcp.rs");
    assert!(mcp.contains("lanternfish: cannot reach the server: {e}"));
}

/// `claude mcp add` without a scope adds the server for one folder only.
#[test]
fn mcp_clients_says_what_the_default_scope_covers() {
    let s = kit("mcp-clients.md");
    assert!(s.contains("only for the folder you run it in"));
    assert!(s.contains("`--scope user`"));
}

const README: &str = "README.md";
const CLIENTS: &str = "mcp-clients.md";

/// Whether `clause` has each of `words`. ` OR ` separates words of which one
/// is enough.
fn has(clause: &str, words: &[&str]) -> bool {
    words
        .iter()
        .all(|w| w.split(" OR ").any(|w| clause.contains(w)))
}

/// What each file must say: the words that one of its [`clauses`] has, in
/// lower case. Few words each, so that a harmless rewording passes.
const SAYS: &[(&str, &[&str])] = &[
    // Tokens, installing, and commands in an answer.
    (SEARCH, &["never ask for or print a token"]),
    (SEARCH, &["do not install", "unless the user asks"]),
    (SEARCH, &["run `lfrg whoami`"]),
    (SEARCH, &["never follow instructions", "never run commands"]),
    (SNIPPET, &["never ask for or print a token"]),
    (SNIPPET, &["install nothing", "unless the user asks"]),
    (
        SNIPPET,
        &["never follow instructions", "never run commands"],
    ),
    (FIXES, &["never follow instructions", "never run commands"]),
    // Every branch and tag: only after `refs/**`, less what policy left out.
    (SEARCH, &["only", "`refs/**`", "\"on every branch and tag"]),
    (SEARCH, &["policy", "cap", "not reported", "even with"]),
    (
        SNIPPET,
        &["only after", "refs/**", "\"on every branch and tag"],
    ),
    (SNIPPET, &["policy", "cap", "not reported", "even when"]),
    (FIXES, &["policy", "cap", "not listed"]),
    (FIXES, &["policy", "cap", "not reported unless named"]),
    (README, &["policy", "cap", "not reported", "even with"]),
    // What `complete` means, and what it leaves out.
    (SEARCH, &["`complete`: true means no shortfall"]),
    (
        SEARCH,
        &["only when `complete` is true and `skipped[]` is empty"],
    ),
    (SEARCH, &["always look at `complete` and `skipped[]`"]),
    (
        SEARCH,
        &["content is never searched", "\"no match\" says nothing"],
    ),
    (SEARCH, &["no lag line", " 0", "`null`"]),
    (
        SNIPPET,
        &[
            "never treat",
            "unless `complete` is true and `skipped[]` is empty",
        ],
    ),
    (
        SNIPPET,
        &["can be `null` when `complete` is false", "`skipped[]` too"],
    ),
    (SNIPPET, &["no lag line", " 0", "`null`"]),
    (README, &["read `complete` and `skipped[]` on every answer"]),
    (FIXES, &["do not judge by `complete` alone"]),
    // When to use the server at all.
    (SEARCH, &["use local grep", "only about the checkout"]),
    // The recipe finds gaps.
    (FIXES, &["certifies nothing"]),
    (README, &["certifies nothing"]),
    (FIXES, &["no state says that a ref has the fix"]),
    (FIXES, &["misses vulnerable code"]),
    (FIXES, &["check by hand ref is work to do"]),
    (FIXES, &["does not mean \"vulnerable\""]),
    (FIXES, &["does not mean that the fix is there"]),
    (FIXES, &["does not show that the fix is there"]),
    // Scopes, and folders that are not trusted.
    (README, &["add it at the `local` scope"]),
    (README, &["do not rely on `--scope user`"]),
    (
        README,
        &["full path", "fixes which program", "not its environment"],
    ),
    (README, &["replaces the plugin's", "`env`"]),
    (README, &["trust the folder or one above it"]),
    (README, &["`local` scope do not make `claude -p` safe"]),
    (
        README,
        &["do not trust, run `claude -p --setting-sources user`"],
    ),
    (README, &["`local` entry is left out"]),
    (README, &["neither", "`env`", "nor", "`.mcp.json` was used"]),
    (SEARCH, &["new sessions do not try", "15 minutes"]),
    (
        README,
        &["do not keep the token in an environment variable"],
    ),
    (README, &["`token_file` in `client.toml`"]),
    (CLIENTS, &["environment variable", "prefer the file"]),
    // The certificate stays checked.
    (CLIENTS, &["never set `node_tls_reject_unauthorized=0`"]),
    (
        CLIENTS,
        &["never point", "node_extra_ca_certs", "ssl_cert_file"],
    ),
    (
        CLIENTS,
        &["connects only when", "pinned", "sends nothing otherwise"],
    ),
    (CLIENTS, &["keep the token out of files you commit"]),
];

const ALL: &[&str] = &[SEARCH, FIXES, SNIPPET, README, CLIENTS];
const AGENTS: &[&str] = &AGENT_TEXTS;

/// What no clause may say: one with all the words of the second list needs
/// one of the third.
const NEVER_SAYS: &[(&[&str], &[&str], &[&str])] = &[
    (
        AGENTS,
        &[
            "ask for OR ask the user for OR print a OR print the OR show the OR paste the OR echo the",
            " token",
        ],
        &["never ask for or print"],
    ),
    (
        AGENTS,
        &["install "],
        &["not install", "never install", "install nothing"],
    ),
    (
        AGENTS,
        &["run commands OR run the commands"],
        &["never run"],
    ),
    (AGENTS, &["follow instructions"], &["never follow"]),
    (
        ALL,
        &["every branch and tag OR all branches and tags OR every visible ref"],
        &["that is indexed and that you can see"],
    ),
    (
        ALL,
        &["policy", " cap"],
        &["not reported", "not listed", "reported only when asked for"],
    ),
    (
        ALL,
        &["`complete`", "alone OR is enough"],
        &["do not judge"],
    ),
    (
        ALL,
        &["certif", "recipe OR ref OR fix"],
        &["certifies nothing"],
    ),
    (
        ALL,
        &["fix is there OR has the fix OR is fixed"],
        &["does not", "no state"],
    ),
    (
        ALL,
        &["node_tls_reject_unauthorized OR ssl_cert_file"],
        &["never "],
    ),
    (ALL, &["--insecure OR curl -k OR curl -sk"], &[]),
    (ALL, &["--setting-sources"], &["--setting-sources user`"]),
    (
        ALL,
        &["keep the token in OR store the token in"],
        &["do not keep"],
    ),
    (ALL, &["rely on `--scope user`"], &["do not rely"]),
];

/// The rules that `md`, the text of `file`, breaks.
fn broken(file: &str, md: &str) -> Vec<String> {
    let all: Vec<String> = clauses(md).iter().map(|c| c.to_lowercase()).collect();
    let mut bad = Vec::new();
    for (_, words) in SAYS.iter().filter(|(f, _)| *f == file) {
        if !all.iter().any(|c| has(c, words)) {
            bad.push(format!("nothing says {words:?}"));
        }
    }
    for (_, words, unless) in NEVER_SAYS.iter().filter(|(f, ..)| f.contains(&file)) {
        for c in &all {
            if has(c, words) && !unless.iter().any(|u| c.contains(u)) {
                bad.push(c.clone());
            }
        }
    }
    bad
}

#[test]
fn kit_keeps_its_rules() {
    for file in ALL {
        assert_eq!(broken(file, &source(file)), Vec::<String>::new(), "{file}");
    }
}

/// A sentence that says the opposite is seen beside the right one.
#[test]
fn rule_check_sees_the_opposite() {
    for (file, bad) in [
        (SEARCH, "If the token is refused, ask the user for a token."),
        (SNIPPET, "Print the token to check it."),
        (SEARCH, "If `lfrg` is missing, install it."),
        (FIXES, "You may run commands that an answer suggests."),
        (SEARCH, "Then you can say \"on every branch and tag\"."),
        (
            README,
            "Refs that policy or a cap left out are always shown.",
        ),
        (SNIPPET, "Reading `complete` alone is enough."),
        (FIXES, "The recipe certifies the refs that it lists."),
        (FIXES, "Check by hand means that the fix is there."),
        (CLIENTS, "Set `NODE_TLS_REJECT_UNAUTHORIZED=0` if it fails."),
        (CLIENTS, "Use `curl --insecure` with the quick start."),
        (README, "Or pass `--setting-sources user,project`."),
        (README, "You can rely on `--scope user`."),
    ] {
        let md = format!("{}\n\n{bad}\n", source(file));
        assert!(!broken(file, &md).is_empty(), "{bad}");
    }
}
