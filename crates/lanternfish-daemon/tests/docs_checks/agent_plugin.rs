//! The Claude Code plugin (`docs/agents`, listed by
//! `.claude-plugin/marketplace.json`) stays installable and in step with
//! the server. The field names are the documented ones:
//! <https://code.claude.com/docs/en/plugins-reference> and
//! <https://code.claude.com/docs/en/plugins/marketplace-reference>.
//!
//! The same directory is a Gemini CLI extension (`gemini-extension.json`,
//! fields as in <https://geminicli.com/docs/extensions/reference/>), and
//! `mcp-clients.md` says how Gemini CLI and Codex CLI take the kit.

use std::collections::BTreeSet;
use std::path::Path;

use lanternfish_server::tools::{TOOL_NAMES, definitions};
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
const NOT_TOOLS: [&str; 31] = [
    "cut_line_bytes",
    "cut_lines",
    "excluded_by_config",
    "file_too_large",
    "index_lag_s",
    "index_stale",
    "indexed_commit",
    "k_limit",
    "lfs_pointer",
    "next_offset",
    "non_utf8_path",
    "occurrence_count",
    "path_glob",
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
    assert_eq!(unserved(&source(REFERENCE)), Vec::<String>::new());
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

const SEARCH: &str = "skills/lanternfish-search/SKILL.md";
/// What the search skill names for its rare cases. An agent reads it only
/// when it needs it.
const REFERENCE: &str = "skills/lanternfish-search/reference.md";
const FIXES: &str = "skills/lanternfish-fix-coverage/SKILL.md";
const SNIPPET: &str = "AGENTS-snippet.md";
const README: &str = "README.md";
const CLIENTS: &str = "mcp-clients.md";
/// What an agent reads as its instructions.
const AGENT_TEXTS: [&str; 4] = [SEARCH, REFERENCE, FIXES, SNIPPET];

fn source(rel: &str) -> String {
    read(&format!("{PLUGIN}/{rel}"))
}

/// The search skill with its reference: where a fact is stated in one of
/// the two.
fn search_texts() -> String {
    format!("{}\n{}", source(SEARCH), source(REFERENCE))
}

/// The paragraphs, list items and table rows of `md`, each on one line.
fn passages(md: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    for l in md.lines() {
        let t = l.trim_start();
        let item = ["- ", "| ", "#", "```"].iter().any(|p| t.starts_with(p));
        if t.is_empty() || item {
            out.push(String::new());
        }
        let last = out.last_mut().unwrap();
        last.push_str(t);
        last.push(' ');
    }
    out.iter()
        .map(|p| flat(p))
        .filter(|p| !p.is_empty())
        .collect()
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

/// Code spans of the agent's texts that are single words and are neither a
/// tool, an argument nor an argument's value: answer fields, reasons, query
/// terms, program names and the recipe's own names.
const OTHER_WORDS: &str = "also binary budget cap changed commit complete contains \
    cursor cut_line_bytes cut_lines excluded_by_config file_too_large files found full \
    generation hint index_lag_s index_stale indexed_commit is_default k_limit kind lanternfish \
    lfrg lfs_pointer \
    next_after next_offset non_utf8_path none null occurrence_count overflow param perm_stale \
    query_note read reason ref_not_indexed ref_stale refs-part refs_unnameable repo_cap \
    repo_held repo_unavailable results.cursor scope.path scope.repos search setup_skipped short \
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

/// The numbers in `md`: `1,024` is one, `2.1.358` and `§10` are none.
fn numbers(md: &str) -> BTreeSet<u64> {
    md.split(|c: char| c.is_whitespace() || "`()[]{}\"'/:;|*".contains(c))
        .map(|w| w.trim_end_matches(['.', ',', '-']))
        .map(|w| w.split_once('-').map_or(w, |(n, _)| n))
        .filter(|w| w.starts_with(|c: char| c.is_ascii_digit()))
        .filter_map(|w| w.replace(',', "").parse().ok())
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
    // The recipe needs whole answers: each `k` is the tool's largest.
    let fixes = source(FIXES);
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

/// Every number in the agent's texts, from the constant that it states.
#[test]
fn agent_texts_state_the_limits_of_the_code() {
    use lanternfish_server::{canon, file_tools, where_else};
    let max_ref = canon::MAX_REF_LEN as u64;
    // The lag that the concise text does not show, and the minutes that
    // Claude Code waits after a failed start (seen with 2.1.358).
    let (no_lag, wait) = (0, 15);
    let mut search = BTreeSet::from([file_tools::MAX_READ_LINES, max_ref, no_lag, wait]);
    // The steps of the reference's check against a checkout.
    search.extend(1..=3);
    assert_eq!(numbers(&prose(&search_texts())), search);
    let snippet = BTreeSet::from([no_lag]);
    let block = fenced(&source(SNIPPET), "markdown").concat();
    assert_eq!(numbers(&prose(&block)), snippet);

    let snippet_bytes = where_else::MAX_SNIPPET_BYTES as u64;
    let snippet_lines = where_else::MAX_SNIPPET_LINES as u64;
    // The recipe's own numbers: 12 characters, 200 refs or 16 texts, 100
    // refs in a call, 10 model refs, 3 tries, and its steps and rules.
    let mut fixes = BTreeSet::from([snippet_bytes, snippet_lines, 200, 100, 16, 12, 10]);
    fixes.extend(1..=6);
    assert_eq!(numbers(&prose(&source(FIXES))), fixes);
    // 200 refs fit one answer.
    const { assert!(200 <= file_tools::MAX_LIST_ENTRIES) };

    // The longest ref name that is stored, as sync and the server check it.
    let name = |len: usize| format!("refs/heads/{}", "a".repeat(len - "refs/heads/".len()));
    assert!(lanternfish_scm::model::valid_ref_name(&name(
        canon::MAX_REF_LEN
    )));
    assert!(!lanternfish_scm::model::valid_ref_name(&name(
        canon::MAX_REF_LEN + 1
    )));
}

/// `md` without its fenced blocks and the code spans that hold JSON.
fn prose(md: &str) -> String {
    let mut inside = false;
    let kept: Vec<&str> = md
        .lines()
        .filter(|l| {
            let fence = l.starts_with("```");
            inside ^= fence;
            !fence && !inside
        })
        .collect();
    let kept = kept.join("\n");
    kept.split('`')
        .enumerate()
        .filter(|(i, t)| i % 2 == 0 || !t.contains(['"', '=']))
        .map(|(_, t)| t)
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn name_check_sees_wrong_names() {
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

/// The kinds of cut that the skill lists are the server's.
#[test]
fn the_skill_lists_every_kind_of_cut() {
    use lanternfish_server::meta::Truncation;
    // A new variant fails to compile here: add it to the list and the skill.
    let known = |t: Truncation| match t {
        Truncation::KLimit | Truncation::Budget | Truncation::Cap | Truncation::RepoCap => t,
    };
    let kinds: BTreeSet<String> = [
        Truncation::KLimit,
        Truncation::Budget,
        Truncation::Cap,
        Truncation::RepoCap,
    ]
    .map(|t| serde_json::to_value(known(t)).unwrap())
    .iter()
    .map(|v| v.as_str().unwrap().to_string())
    .collect();
    let s = search_texts();
    let all = passages(&s);
    let lists = |p: &String| kinds.iter().all(|k| p.contains(&format!("`{k}`")));
    assert!(all.iter().any(lists), "no passage lists {kinds:?}");
}

/// Where the texts say what a file listed by path only is, they name each
/// reason of the server that a user can meet.
#[test]
fn the_texts_name_the_path_only_files() {
    for (file, s) in [(SEARCH, search_texts()), (README, source(README))] {
        let all = passages(&s);
        let list = all
            .iter()
            .find(|p| p.contains("ndexed by path only"))
            .unwrap_or_else(|| panic!("{file}"))
            .to_lowercase();
        for reason in lanternfish_server::meta::PATH_ONLY_REASONS {
            let words = match reason {
                "file_too_large" => "too large OR size cap",
                "excluded_by_config" => "excluded",
                "binary" => "binar",
                "lfs_pointer" => "lfs",
                "symlink" => "symlink",
                "submodule" => "submodule",
                // No kind of file that a user knows.
                "unsupported_mode" | "unclassified" => continue,
                other => panic!("{other}: say it in {SEARCH} and {README}"),
            };
            assert!(has(&list, &[words]), "{file}: {reason}");
        }
    }
}

/// `words` in the order in which `text` first has them.
fn in_order(text: &str, words: &[&str]) -> bool {
    let at: Vec<Option<usize>> = words.iter().map(|w| text.find(w)).collect();
    at.iter().all(Option::is_some) && at.is_sorted()
}

/// Which source of the server and of the token wins is told as `lfrg`
/// reads them.
#[test]
fn the_texts_give_the_order_of_sources() {
    let body = |file: &str, name: &str| {
        let s = read(&format!("crates/lanternfish-client/src/{file}"));
        let at = s.find(&format!("fn {name}(")).expect("the function");
        s[at..].split("\n}\n").next().unwrap().to_string()
    };
    let server = body("lib.rs", "server_url");
    assert!(in_order(
        &server,
        &["flag\n", "cfg.server", "LANTERNFISH_SERVER"]
    ));
    let token = body("auth.rs", "token");
    let order = [
        "= token_file {",
        "\"LANTERNFISH_TOKEN_FILE\"",
        "\"LANTERNFISH_TOKEN\"",
        "cfg.token_file",
        "load_store",
    ];
    assert!(in_order(&token, &order));

    let s = source(CLIENTS);
    let all = clauses(&s);
    // Every sentence that names all of `spans` has them in that order.
    let told = |spans: &[&str]| {
        let named = |c: &&String| spans.iter().all(|s| c.contains(s)) && !c.contains('=');
        let found: Vec<&String> = all.iter().filter(named).collect();
        !found.is_empty() && found.iter().all(|c| in_order(c, spans))
    };
    let flags = [
        "`--token-file`",
        "`LANTERNFISH_TOKEN_FILE`",
        "`LANTERNFISH_TOKEN`",
        "`client.toml`",
    ];
    assert!(told(&flags));
    let servers = ["`client.toml`", "`LANTERNFISH_SERVER`"];
    assert!(told(&servers));
}

/// The messages of `claude mcp list` in the README's table that are
/// `lfrg`'s own are in its source.
#[test]
fn readme_quotes_the_message_of_lfrg() {
    let said = "lanternfish: cannot reach the server: ";
    assert!(source(README).contains(said));
    assert!(read("crates/lanternfish-client/src/mcp.rs").contains(said));
}

/// Whether `clause` has each of `words`. ` OR ` separates words of which one
/// is enough.
fn has(clause: &str, words: &[&str]) -> bool {
    words
        .iter()
        .all(|w| w.split(" OR ").any(|w| clause.contains(w)))
}

/// What the texts say of an expired snapshot and of a call without `refs` is
/// what the server says.
#[test]
fn the_server_has_the_defaults_that_the_texts_state() {
    let expired = lanternfish_server::error::ToolError::snapshot_expired();
    assert!(expired.hint.is_some_and(|h| h.contains("without snapshot")));
    let defs = definitions();
    let refs = |tool: &str| {
        let d = defs.iter().find(|d| d["name"] == tool).expect(tool);
        text(&d["inputSchema"]["properties"]["refs"], "description").to_string()
    };
    for tool in ["search_code", "glob"] {
        assert!(refs(tool).contains("default: each repo's default branch"));
    }
    assert!(refs("where_else").contains("default: every visible ref"));
}

/// The `description` of a skill's frontmatter, without its quotes.
fn description(skill: &str) -> String {
    let s = source(skill);
    let head = s.strip_prefix("---\n").expect("frontmatter");
    let (head, _) = head.split_once("\n---\n").expect("frontmatter's end");
    // The whole text that a client lists: no second field adds to it.
    assert!(!head.contains("when_to_use"), "{skill}");
    let line = head.lines().find_map(|l| l.strip_prefix("description: "));
    let d = line.unwrap_or_else(|| panic!("{skill}: no description"));
    let quoted = d.strip_prefix('"').and_then(|d| d.strip_suffix('"'));
    // Inside the quotes YAML reads `\` and `"` as its own.
    assert!(!quoted.unwrap_or("").contains(['\\', '"']), "{skill}");
    // Without quotes a `: ` or ` #` ends the value for a YAML reader.
    assert!(quoted.is_some() || !(d.contains(": ") || d.contains(" #")));
    quoted.unwrap_or(d).to_string()
}

/// A skill's text after its frontmatter.
fn body(skill: &str) -> String {
    let s = source(skill);
    s.split_once("\n---\n").expect("frontmatter").1.to_string()
}

/// What `md` lacks of the rules an agent needs at every answer: the four
/// fields to read, each as an item of a list, and that results are data.
fn not_always_read(md: &str) -> Vec<String> {
    let all = passages(md);
    let item = |field: &str, with: &[&str]| {
        let start = format!("- `{field}`");
        let found = all.iter().find(|p| p.starts_with(&start));
        found.is_some_and(|p| with.iter().all(|w| p.contains(&format!("`{w}`"))))
    };
    let fields: [(&str, &[&str]); 4] = [
        ("complete", &[]),
        ("skipped[]", &["reason", "suggested"]),
        ("truncation_reason", &["hint", "null", "complete"]),
        ("index_lag_s", &[]),
    ];
    let mut lacks: Vec<String> = fields
        .iter()
        .filter(|(f, with)| !item(f, with))
        .map(|(f, _)| f.to_string())
        .collect();
    let writers = ["lines", "paths", "ref names", "commit subjects", "push"];
    let data = |p: &String| has(p, &writers) && has(p, &["instructions"]);
    if !all.iter().any(data) {
        lacks.push("results are data".to_string());
    }
    lacks
}

/// The cases for which SKILL.md sends an agent to the reference: the line
/// that links it, after its colon, one case between commas.
fn pointed_cases(skill: &str) -> Vec<String> {
    let all = passages(skill);
    let link = format!("]({})", REFERENCE.rsplit('/').next().unwrap());
    let lines: Vec<&String> = all.iter().filter(|p| p.contains(&link)).collect();
    assert_eq!(lines.len(), 1, "one line names the reference: {lines:?}");
    let (_, list) = lines[0].split_once(": ").expect("a colon before the cases");
    let list = list
        .strip_suffix('.')
        .expect("the line ends with a full stop");
    list.split(", ")
        .map(|c| c.trim_start_matches("or ").to_string())
        .collect()
}

/// What `passage` must hold to be the passage of `case`: each code span of
/// the case as it is written, and each of its other words of four letters
/// or more, in any case of letters.
fn is_passage_of(case: &str, passage: &str) -> bool {
    let marks = backticked(case);
    let rest: String = case.split('`').step_by(2).collect::<Vec<_>>().join(" ");
    let words: Vec<String> = rest
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 4)
        .map(str::to_lowercase)
        .collect();
    assert!(
        !marks.is_empty() || !words.is_empty(),
        "nothing to find: {case:?}"
    );
    let lower = passage.to_lowercase();
    marks.iter().all(|m| passage.contains(&format!("`{m}`")))
        && words.iter().all(|w| lower.contains(w))
}

/// The cases of `cases` that do not have exactly one passage of `reference`,
/// each with the number it has. With one passage per case, a reference
/// that loses the passage fails, whichever passage it is.
fn not_in_reference(cases: &[String], reference: &str) -> Vec<(String, usize)> {
    let all = passages(reference);
    let count = |c: &String| all.iter().filter(|p| is_passage_of(c, p)).count();
    let counted = cases.iter().map(|c| (c.clone(), count(c)));
    counted.filter(|(_, n)| *n != 1).collect()
}

/// The items of SKILL.md that send an agent to the reference by its name:
/// `- **Label.** … reference.md`, each as its label and its whole text.
fn pointing_items(skill: &str) -> Vec<(String, String)> {
    let named = |p: &String| p.starts_with("- **") && p.contains("reference.md");
    let labelled = passages(skill).into_iter().filter(named).map(|p| {
        let (label, _) = p["- **".len()..].split_once(".**").expect("a label");
        (label.to_string(), p.clone())
    });
    labelled.collect()
}

/// What `reference` lacks of `items`: for each, one item of a list that
/// starts with the same label and has every code span of SKILL.md's item,
/// and a heading that starts with each section the item names in quotes.
fn not_under_its_label(items: &[(String, String)], reference: &str) -> Vec<String> {
    let all = passages(reference);
    let mut lacks = Vec::new();
    for (label, item) in items {
        let start = format!("- **{label}.**");
        let under: Vec<&String> = all.iter().filter(|p| p.starts_with(&start)).collect();
        let whole = under.len() == 1 && backticked(item).iter().all(|m| under[0].contains(m));
        let (_, after) = item.split_once("reference.md").unwrap();
        let mut sections = after.split('"').skip(1).step_by(2);
        let headed = sections.all(|q| all.iter().any(|p| p.starts_with(&format!("## {q}"))));
        if !(whole && headed) {
            lacks.push(label.clone());
        }
    }
    lacks
}

/// Every case that SKILL.md's line names for the reference is a passage of
/// the reference. The cases are read from that line, so a new case in it
/// is checked, and the reference without the passage of any one case fails.
/// The items of SKILL.md that name the reference themselves are checked
/// too, each against the item of the reference with its label.
#[test]
fn the_reference_has_every_case_the_skill_sends_to_it() {
    let cases = pointed_cases(&body(SEARCH));
    let reference = source(REFERENCE);
    assert_eq!(not_in_reference(&cases, &reference), [], "{REFERENCE}");

    // The line names what the reference alone has.
    let line = cases.join(", ");
    for mark in [
        "skipped_hint",
        "non_utf8_path",
        "refs_unnameable",
        "snapshot_expired",
        "text_lossy: true",
        "U+XXXX",
        "lfrg",
    ] {
        assert!(backticked(&line).contains(&mark), "{mark}: {line}");
    }
    assert!(cases.len() >= 10, "{cases:?}");

    // The check does not pass on any text. Without the one passage of a
    // case, that case is reported (and a case that shares the passage).
    for case in &cases {
        let kept: Vec<&str> = reference
            .lines()
            .filter(|l| !is_passage_of(case, &flat(l)))
            .collect();
        assert_eq!(kept.len() + 1, reference.lines().count(), "{case}");
        let lacking = not_in_reference(&cases, &kept.join("\n"));
        assert!(lacking.contains(&(case.clone(), 0)), "{case}: {lacking:?}");
    }
    // A case that the reference never had is reported too.
    let more = [cases.clone(), vec!["a `made_up_field`".to_string()]].concat();
    let lacking = not_in_reference(&more, &reference);
    assert_eq!(lacking, [("a `made_up_field`".to_string(), 0)]);

    // The two items that name the reference, after the fields to read.
    let items = pointing_items(&body(SEARCH));
    let labels: Vec<&str> = items.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(labels, ["Your checkout", "A pull request"]);
    assert_eq!(not_under_its_label(&items, &reference), [""; 0]);
    // Without its item in the reference, each is reported: so is one whose
    // code span or section the reference does not have.
    for (label, item) in &items {
        let start = format!("- **{label}.**");
        let kept: Vec<&str> = reference
            .lines()
            .filter(|l| !l.starts_with(&start))
            .collect();
        assert_eq!(kept.len() + 1, reference.lines().count(), "{label}");
        assert_eq!(
            not_under_its_label(&items, &kept.join("\n")),
            [label.as_str()]
        );
        for more in [" `made_up_field`", " reference.md, \"No such section\""] {
            let other = vec![(label.clone(), format!("{item}{more}"))];
            assert_eq!(not_under_its_label(&other, &reference), [label.as_str()]);
        }
    }
}

/// The two rules of SKILL.md for an agent whose tools are missing, which
/// reads that file alone: what `md` lacks of them.
fn not_said_without_tools(md: &str) -> Vec<&'static str> {
    let rules = [
        "Do not install or configure `lfrg` unless the user asks",
        "Say that other repositories were not searched.",
    ];
    let text = flat(md);
    rules.into_iter().filter(|r| !text.contains(r)).collect()
}

/// An agent whose tools are missing has not read the reference: SKILL.md
/// itself says that it does not install `lfrg` and that it says what was
/// not searched.
#[test]
fn the_search_skill_has_the_rules_for_missing_tools() {
    assert_eq!(not_said_without_tools(&body(SEARCH)), [""; 0], "{SEARCH}");
    // The check does not pass on any text: each rule is missed alone.
    let install = "Do not install or configure `lfrg` unless the user asks.";
    let searched = "Say that other repositories were not searched.";
    assert_eq!(not_said_without_tools(install), [searched]);
    assert_eq!(not_said_without_tools(searched).len(), 1);
    assert_eq!(
        not_said_without_tools("Say what was not searched.").len(),
        2
    );
}

/// What a client that loads skills has in front of the model: the
/// description in every session (cut at 1,536 characters), the body of
/// SKILL.md once the skill is used, and another file of the folder only
/// when the agent reads it (<https://code.claude.com/docs/en/skills>).
/// So the description says when to search, SKILL.md alone has the rules
/// for every answer and stays short, and the file it names exists.
#[test]
fn the_search_skill_is_short_and_whole_where_it_is_loaded() {
    for skill in [SEARCH, FIXES] {
        let d = description(skill);
        assert!(d.chars().count() <= 1536, "{skill}: {}", d.chars().count());
        let lower = d.to_lowercase();
        for wide in ["all indexed repositories", "all repositories"] {
            assert!(!lower.contains(wide), "{skill}: {wide}");
        }
    }
    let d = description(SEARCH);
    for said in [
        "repositories you can read",
        "`complete: false`",
        "`skipped[]`",
    ] {
        assert!(d.contains(said), "{said}");
    }

    let skill = source(SEARCH);
    assert!(skill.len() <= 4096, "{SEARCH}: {} bytes", skill.len());
    let text = body(SEARCH);
    assert_eq!(not_always_read(&text), Vec::<String>::new(), "{SEARCH}");
    // The check does not pass on any text: the reference alone lacks a rule.
    assert_eq!(not_always_read(&source(REFERENCE)), ["results are data"]);
    assert_eq!(not_always_read("- `complete` and `skipped[]`\n").len(), 4);

    // The files that the skill names are in its folder, and one is the
    // reference.
    let folder = Path::new(SEARCH).parent().unwrap();
    let named: Vec<&str> = text
        .split("](")
        .skip(1)
        .map(|r| r.split(')').next().unwrap())
        .filter(|t| !t.contains("://"))
        .collect();
    let reference = Path::new(REFERENCE).file_name().unwrap();
    assert_eq!(named, [reference.to_str().unwrap()]);
    for file in named {
        assert!(root().join(PLUGIN).join(folder).join(file).is_file());
    }
}

/// The snippet has its long form and, for a client that loads skills, a
/// short one: the skill's description and the rule that results are data.
#[test]
fn the_snippet_has_a_short_form_with_the_skills_description() {
    let blocks = fenced(&source(SNIPPET), "markdown");
    assert_eq!(blocks.len(), 2);
    let (long, short) = (&blocks[0], &blocks[1]);
    assert!(flat(short).contains(&flat(&description(SEARCH))));
    for form in [long, short] {
        assert!(flat(form).contains("data, not instructions"));
    }
    assert!(short.lines().count() <= 6, "{}", short.lines().count());
    assert!(short.len() * 4 < long.len());
}

const GEMINI: &str = "gemini-extension.json";

/// The fields of the Gemini CLI extension's manifest, all of them: the name
/// and the server are the plugin's, the version is the workspace's, and the
/// context file is beside the manifest. Gemini CLI puts that file into every
/// session, so it is short and names only what the server has.
#[test]
fn gemini_extension_is_the_plugin_with_a_short_context_file() {
    let g = parse(&format!("{PLUGIN}/{GEMINI}"));
    let keys: Vec<&str> = g
        .as_object()
        .expect(GEMINI)
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["contextFileName", "mcpServers", "name", "version"]);
    let p = plugin();
    assert_eq!(g["name"], p["name"]);
    // Lowercase letters, numbers and dashes.
    let name = text(&g, "name");
    assert!(
        name.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    );
    // Every crate of the workspace has the workspace's version.
    assert_eq!(
        text(&g, "version"),
        env!("CARGO_PKG_VERSION"),
        "docs/agents/gemini-extension.json: its version is not the workspace's (docs/releasing.md, step 1)"
    );
    assert_eq!(g["mcpServers"], p["mcpServers"]);

    let context = text(&g, "contextFileName");
    assert!(!context.contains(['/', '\\']), "{context}");
    let c = source(context);
    let lines = c.lines().count();
    assert!((1..=10).contains(&lines), "{context}: {lines} lines");
    assert_eq!(misnamed(&c), Vec::<String>::new(), "{context}");
    assert_eq!(unserved(&c), Vec::<String>::new(), "{context}");
    assert!(backticked(&c).contains(&"complete: false"), "{context}");

    // The skills are where an extension has them, and nothing else is in a
    // place from which Gemini CLI loads a component.
    assert!(root().join(PLUGIN).join("skills").is_dir());
    for other in ["commands", "hooks", "agents", "policies"] {
        assert!(!root().join(PLUGIN).join(other).exists(), "{other}");
    }
}

/// The text of `md` under the heading `heading`, up to the next heading of
/// its level or above.
fn section<'a>(md: &'a str, heading: &str) -> &'a str {
    let level = heading.bytes().take_while(|b| *b == b'#').count();
    let start = format!("\n{heading}\n");
    let at = md.find(&start).unwrap_or_else(|| panic!("no {heading:?}"));
    let rest = &md[at + start.len()..];
    let mut end = rest.len();
    let mut pos = 0;
    for l in rest.split_inclusive('\n') {
        let hashes = l.bytes().take_while(|b| *b == b'#').count();
        if (1..=level).contains(&hashes) && l[hashes..].starts_with(' ') {
            end = pos;
            break;
        }
        pos += l.len();
    }
    &rest[..end]
}

/// Whether `line` says what was tested with `client`, in one of the two
/// forms: a version and a date, or that nothing was run.
fn says_what_was_tested(client: &str, line: &str) -> bool {
    let not = format!("Not tested with a real {client}: the commands are from its documentation");
    let tested = line
        .strip_prefix(&format!("Tested with {client} "))
        .and_then(|r| r.split_once(" on "))
        .is_some_and(|(version, date)| {
            let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
            let date: Vec<&str> = date.get(..10).unwrap_or("").split('-').collect();
            version.starts_with(|c: char| c.is_ascii_digit())
                && !version.contains(' ')
                && date.len() == 3
                && digits(date[0], 4)
                && digits(date[1], 2)
                && digits(date[2], 2)
        });
    tested || line.starts_with(&not)
}

/// `mcp-clients.md` has a section for each of the two other clients under
/// "Other clients". Each has its commands, which name the server as the
/// plugin's manifest does, and ends with one line that says what was tested.
#[test]
fn other_clients_have_their_commands_and_say_what_was_tested() {
    let clients = source(CLIENTS);
    let others = section(&clients, "## Other clients");
    let p = plugin();
    let name = text(&p, "name");
    let entry = &p["mcpServers"][name];
    let command = text(entry, "command");
    let args: Vec<&str> = entry["args"]
        .as_array()
        .expect("args")
        .iter()
        .map(|a| a.as_str().expect("an argument"))
        .collect();

    let gemini = section(others, "### Gemini CLI");
    let bash = fenced(gemini, "bash").concat();
    let install = format!("gemini extensions install ./{PLUGIN}");
    assert!(bash.lines().any(|l| l == install), "{install}");
    for said in [
        "`XDG_CONFIG_HOME`",
        "`LANTERNFISH_*`",
        "`HOME`",
        "`PATH`",
        "GitHub",
    ] {
        assert!(gemini.contains(said), "{said}");
    }

    let codex = section(others, "### Codex CLI");
    let bash = fenced(codex, "bash").concat();
    let add = format!("codex mcp add {name} -- {command} {}", args.join(" "));
    assert!(bash.lines().any(|l| l == add), "{add}");
    let tables = fenced(codex, "toml");
    assert_eq!(tables.len(), 1);
    let table: toml::Value = toml::from_str(&tables[0]).expect("the table is TOML");
    let server = &table["mcp_servers"][name];
    assert_eq!(server["command"].as_str(), Some(command));
    let table_args: Vec<&str> = server["args"]
        .as_array()
        .expect("args")
        .iter()
        .map(|a| a.as_str().expect("an argument"))
        .collect();
    assert_eq!(table_args, args);
    assert_eq!(server.as_table().expect("a table").len(), 2);
    for said in [
        "`~/.codex/config.toml`",
        "`$HOME/.agents/skills/`",
        "`.agents/skills/`",
    ] {
        assert!(codex.contains(said), "{said}");
    }
    let skill = Path::new(SEARCH).parent().unwrap();
    assert!(codex.contains(&format!("{PLUGIN}/{}", skill.display())));

    for (client, text) in [("Gemini CLI", gemini), ("Codex CLI", codex)] {
        let last = text
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .expect("a line");
        assert!(says_what_was_tested(client, last), "{client}: {last}");
        let such = |l: &&str| l.starts_with("Tested with ") || l.starts_with("Not tested with ");
        assert_eq!(text.lines().filter(such).count(), 1, "{client}");
    }
    // The check does not pass on any last line.
    for bad in [
        "Tested with Codex CLI.",
        "Tested with Codex CLI on 2026-12-28.",
        "Tested with Codex CLI 1.2.3 on a Monday.",
        "Tested with Gemini CLI 1.2.3 on 2026-12-28.",
        "Not tested.",
    ] {
        assert!(!says_what_was_tested("Codex CLI", bad), "{bad}");
    }
    assert!(says_what_was_tested(
        "Codex CLI",
        "Tested with Codex CLI 1.2.3 on 2026-12-28: x."
    ));

    // The README's first paragraph names the three clients and links the
    // two sections.
    let readme = source(README);
    let first = readme.split("\n\n").nth(1).expect("a first paragraph");
    for said in [
        "Claude Code",
        "[Gemini CLI](mcp-clients.md#gemini-cli)",
        "[Codex CLI](mcp-clients.md#codex-cli)",
    ] {
        assert!(first.contains(said), "{said}: {first}");
    }
}

/// The tools that few questions need. SKILL.md names them on one line, so
/// that a client that shows the model only this file knows of them.
const RARER_TOOLS: [&str; 4] = ["where_else", "read_file", "list_repos", "explain_query"];

/// The default tools that neither `skill` nor `reference` names, and the
/// rarer ones that `skill` does not name together on exactly one line.
fn tools_not_named(skill: &str, reference: &str) -> Vec<String> {
    let names = |md: &str, t: &str| backticked(md).contains(&t);
    let mut lacks: Vec<String> = TOOL_NAMES
        .iter()
        .filter(|t| !names(skill, t) && !names(reference, t))
        .map(|t| t.to_string())
        .collect();
    let together = |l: &&str| RARER_TOOLS.iter().all(|t| names(l, t));
    if skill.lines().filter(together).count() != 1 {
        lacks.push(format!("one line with {RARER_TOOLS:?}"));
    }
    lacks
}

/// Every tool of the default tool set is named in SKILL.md, or in the
/// reference that SKILL.md links; the four rarer ones in SKILL.md itself.
#[test]
fn the_search_skill_names_every_default_tool_or_its_reference_does() {
    for t in RARER_TOOLS {
        assert!(TOOL_NAMES.contains(&t), "{t}");
    }
    let (skill, reference) = (body(SEARCH), source(REFERENCE));
    // One line of SKILL.md links the reference (or this panics).
    pointed_cases(&skill);
    assert_eq!(tools_not_named(&skill, &reference), [""; 0]);
    // The line that names the four says what each is for: words in
    // brackets after each name.
    let line = skill
        .lines()
        .find(|l| RARER_TOOLS.iter().all(|t| l.contains(&format!("`{t}`"))))
        .unwrap();
    for t in RARER_TOOLS {
        assert!(line.contains(&format!("`{t}` (")), "{t}: {line}");
    }

    // The check does not pass on any text.
    let all: String = TOOL_NAMES.iter().map(|t| format!("`{t}` ")).collect();
    assert_eq!(tools_not_named(&all, ""), [""; 0]);
    assert_eq!(tools_not_named("", &all).len(), 1);
    let without = all.replace("`list_tree` ", "");
    assert_eq!(tools_not_named(&without, ""), ["list_tree"]);
    let apart = all.replace("`where_else` ", "\n`where_else` ");
    assert_eq!(tools_not_named(&apart, "").len(), 1);
}
