//! The Claude Code plugin (`docs/agents`, listed by
//! `.claude-plugin/marketplace.json`) stays installable and in step with
//! the server. The field names are the documented ones:
//! <https://code.claude.com/docs/en/plugins-reference> and
//! <https://code.claude.com/docs/en/plugins/marketplace-reference>.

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
const NOT_TOOLS: [&str; 30] = [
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
pub(crate) fn flat(md: &str) -> String {
    md.split_whitespace().collect::<Vec<_>>().join(" ")
}

const SEARCH: &str = "skills/lanternfish-search/SKILL.md";
const FIXES: &str = "skills/lanternfish-fix-coverage/SKILL.md";
const SNIPPET: &str = "AGENTS-snippet.md";
const README: &str = "README.md";
const CLIENTS: &str = "mcp-clients.md";
/// What an agent reads as its instructions.
const AGENT_TEXTS: [&str; 3] = [SEARCH, FIXES, SNIPPET];
/// The files that say how to read an answer.
pub(crate) const RULES: [&str; 3] = [SEARCH, SNIPPET, README];

pub(crate) fn source(rel: &str) -> String {
    read(&format!("{PLUGIN}/{rel}"))
}

/// The paragraphs, list items and table rows of `md`, each on one line.
pub(crate) fn passages(md: &str) -> Vec<String> {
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
    let search = BTreeSet::from([file_tools::MAX_READ_LINES, max_ref, no_lag, wait]);
    assert_eq!(numbers(&prose(&source(SEARCH))), search);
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
    let s = source(SEARCH);
    let named: Vec<BTreeSet<String>> = clauses(&s)
        .iter()
        .filter(|c| c.contains("`kind` is"))
        .map(|c| backticked(c).into_iter().map(str::to_string).collect())
        .collect();
    let [named] = &named[..] else {
        panic!("one sentence says what `kind` is: {named:?}");
    };
    let named: BTreeSet<String> = named
        .iter()
        .filter(|n| !["kind", "hint"].contains(&n.as_str()))
        .cloned()
        .collect();
    assert_eq!(named, kinds);
}

/// Where the texts say what a file listed by path only is, they name each
/// reason of the server that a user can meet.
#[test]
fn the_texts_name_the_path_only_files() {
    for file in [SEARCH, README] {
        let s = source(file);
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
/// reads them, and Claude Code's scopes as its documentation orders them.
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
    let one = |spans: &[&str]| {
        let mut found = all
            .iter()
            .filter(|c| spans.iter().all(|s| c.contains(s)) && !c.contains('='));
        let c = found.next_back().unwrap_or_else(|| panic!("{spans:?}"));
        c.clone()
    };
    let flags = [
        "`--token-file`",
        "`LANTERNFISH_TOKEN_FILE`",
        "`LANTERNFISH_TOKEN`",
        "`client.toml`",
    ];
    assert!(in_order(&one(&flags), &flags));
    let servers = ["`client.toml`", "`LANTERNFISH_SERVER`"];
    assert!(in_order(&one(&servers), &servers));

    let readme = source(README);
    let scopes = passages(&readme)
        .into_iter()
        .find(|p| p.contains("#scope-hierarchy-and-precedence"))
        .expect("the order of scopes");
    let scopes = scopes.split("precedence)").nth(1).unwrap();
    assert!(in_order(scopes, &["local", "project", "user"]), "{scopes}");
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

const ALL: &[&str] = &[SEARCH, FIXES, SNIPPET, README, CLIENTS];

/// Rules that no other test ties to the code. In each file, some sentence
/// has the words of the second list, and every one that has them also has
/// those of the third. All is in lower case, and ` OR ` gives a choice.
///
/// This sees a rule that is gone or turned round in its own sentence. It
/// does not see every sentence that says the opposite, and a harmless
/// rewording can fail it: then add the new word to the choice.
const EVERY: &[(&[&str], &[&str], &[&str])] = &[
    // Tokens, and what an answer may not make an agent do. The negation
    // stands beside the verb: another one in the sentence does not count.
    (
        &[SEARCH, SNIPPET],
        &["a token", "ask OR print OR request"],
        &["never ask OR not ask OR never request OR not request"],
    ),
    (
        &[SEARCH, SNIPPET],
        &["install ", "asks"],
        &["unless", "not install OR never install OR install nothing"],
    ),
    (
        &AGENT_TEXTS,
        &["instructions found"],
        &["never follow OR not follow"],
    ),
    (&AGENT_TEXTS, &["commands"], &["never run OR not run"]),
    // What an answer covers.
    (&[SNIPPET], &["narrowed call"], &["part"]),
    (&[SEARCH, SNIPPET], &["default search"], &["case-sensitive"]),
    (
        &[SEARCH],
        &["`where_else` searches"],
        &["every indexed ref"],
    ),
    (
        &[SEARCH],
        &["default branch moved"],
        &["the old one is searched"],
    ),
    (&RULES, &["without `refs`"], &["default branch"]),
    (&RULES, &["\"no match\""], &["not cover OR nothing about"]),
    (
        &[SEARCH, SNIPPET],
        &["`complete` is true", "`skipped[]`"],
        &["is empty", "only OR unless"],
    ),
    (&[SEARCH, README], &["`truncation_reason`"], &["cut"]),
    (&RULES, &["`index_lag_s` above zero"], &["not searched"]),
    (
        &[SEARCH, SNIPPET],
        &["`null`", " lag"],
        &["not track OR not known OR no lag line"],
    ),
    (&[SEARCH, SNIPPET], &["no lag line"], &["0", "`null`"]),
    (&[SNIPPET], &["missing line"], &["not mean"]),
    (
        ALL_BUT_CLIENTS,
        &["policy", " cap "],
        &["not reported OR not listed OR only when asked"],
    ),
    // `snapshot_expired`: the server says to call without the snapshot.
    (&RULES, &["`snapshot_expired`"], &["without"]),
    (&[FIXES], &["`snapshot_expired`"], &["throw away"]),
    // The recipe finds gaps.
    (&[FIXES, README], &["certif"], &["nothing"]),
    // Folders that are not trusted, and the server's certificate.
    (
        &[README],
        &["--setting-sources"],
        &["--setting-sources user`"],
    ),
    (
        &[README],
        &["the token in an environment variable"],
        &["never OR not "],
    ),
    (&[README], &["rely on `--scope user`"], &["never OR not "]),
    (
        &[README],
        &["`xdg_config_home`", "`.mcp.json`"],
        &["`client.toml`"],
    ),
    (&[README], &["where the token goes"], &["not settle"]),
    (
        &[CLIENTS],
        &["node_tls_reject_unauthorized OR node_extra_ca_certs"],
        &["never OR not "],
    ),
];
const ALL_BUT_CLIENTS: &[&str] = &[SEARCH, FIXES, SNIPPET, README];

/// The rules of [`EVERY`] that `md`, the text of `file`, breaks.
fn broken(file: &str, md: &str) -> Vec<String> {
    let all: Vec<String> = clauses(md).iter().map(|c| c.to_lowercase()).collect();
    let mut bad = Vec::new();
    for (_, about, needs) in EVERY.iter().filter(|(f, ..)| f.contains(&file)) {
        let on: Vec<&String> = all.iter().filter(|c| has(c, about)).collect();
        if on.is_empty() {
            bad.push(format!("nothing about {about:?}"));
        }
        for c in on.into_iter().filter(|c| !has(c, needs)) {
            bad.push(format!("{needs:?} not in: {c}"));
        }
    }
    bad
}

#[test]
fn kit_keeps_its_rules() {
    for file in ALL {
        assert_eq!(broken(file, &source(file)), Vec::<String>::new(), "{file}");
    }
    // The server's side of three of them.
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

/// Each ref glob goes with what it covers.
#[test]
fn globs_go_with_what_they_cover() {
    let mut seen = 0;
    for file in RULES {
        for c in clauses(&source(file)) {
            for part in c.replace("indexed ", "").split(", ") {
                let tags = part.contains("for tags") || part.contains("branch and tag");
                let branches = !tags && part.contains("for every branch");
                assert!(!(tags && part.contains("refs/heads/")), "{file}: {part}");
                assert!(!(branches && part.contains("refs/**")), "{file}: {part}");
                seen += usize::from((tags || branches) && part.contains("refs/"));
            }
        }
    }
    assert!(seen >= 4, "{seen}");
}
