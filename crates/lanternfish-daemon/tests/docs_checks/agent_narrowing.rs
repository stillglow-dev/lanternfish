//! A narrowed call is `complete: true` for its part alone, and the agent
//! kit says so (`docs/agents`). The calls run on a real index of two
//! repositories; the texts are read for the names of what narrows.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::ManualClock;
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::visibility::AllVisible;
use serde_json::{Value, json};

use super::agent_plugin::{RULES, passages, source};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Two repositories, each with the branches `main` (the default) and
/// `other`. Only `api`'s `main` calls X, in one file that also says `test`.
fn server() -> (tempfile::TempDir, Core) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mut repos = Vec::new();
    for (name, main) in [
        (
            "api",
            "package a // test\n\nfunc A() { callX(1) }\nfunc B() { callX(2) }\n",
        ),
        ("web", "package w\n"),
    ] {
        let d = dir.path().join(name);
        std::fs::create_dir_all(d.join("src")).unwrap();
        git(&d, &["init", "-q"]);
        std::fs::write(d.join("src/a.go"), "package old\n").unwrap();
        git(&d, &["add", "-A"]);
        git(&d, &["commit", "-qm", "old"]);
        git(&d, &["branch", "other"]);
        std::fs::write(d.join("src/a.go"), main).unwrap();
        git(&d, &["commit", "-qam", "new"]);
        let refs = ["refs/heads/main", "refs/heads/other"].map(|r| RefEntry {
            name: r.into(),
            commit: git(&d, &["rev-parse", r]),
            root_tree: git(&d, &["rev-parse", &format!("{r}^{{tree}}")]),
        });
        let mirror = dir.path().join(format!("{name}.git"));
        let to = mirror.to_str().unwrap();
        git(&d, &["clone", "-q", "--mirror", ".", to]);
        repos.push(RepoEntry {
            repo_id: format!("h/acme/{name}"),
            host: "h".into(),
            clone_url: format!("https://h.invalid/{name}.git"),
            mirror_path: mirror,
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs: refs.to_vec(),
        });
    }
    let m = Manifest {
        format_version: 1,
        tier: "fixtures".into(),
        repos,
    };
    m.validate().unwrap();
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let snap = SpikeSnapshot::open(&m, &idx, 1).unwrap();
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_600);
    let core = Core::with_config(
        Arc::new(StaticSource::new(Arc::new(snap))),
        Arc::new(AllVisible::new(now)),
        Arc::new(ManualClock::new(now)),
        CoreConfig::default(),
    );
    (dir, core)
}

fn call(core: &Core, tool: &str, args: &Value) -> tools::ToolOutput {
    tools::call(core, &Principal::user("u"), tool, args, CancelToken::new())
        .unwrap_or_else(|e| panic!("{tool} {args}: {e:?}"))
}

/// The rows of a `search_code` or `where_else` answer, which must be
/// complete with nothing in `skipped[]`.
fn rows(core: &Core, tool: &str, args: &Value) -> usize {
    let v = call(core, tool, args).structured;
    assert_eq!(v["complete"], true, "{tool} {args}");
    assert_eq!(v["skipped"], json!([]), "{tool} {args}");
    let r = &v["results"];
    let list = r.as_array().or_else(|| r["occurrences"].as_array());
    list.expect("rows").len()
}

/// `search_code` arguments that search for callX and leave its one file out.
/// The names are `scope`'s fields, arguments, and terms of a query string.
fn narrowed() -> Vec<(&'static str, Value)> {
    let web = "h/acme/web";
    let z = |q: &str| json!({"query": format!("callX {q}"), "syntax": "zoekt"});
    vec![
        (
            "repos",
            json!({"query": "callX", "scope": {"repos": [web]}}),
        ),
        (
            "path",
            json!({"query": "callX", "scope": {"path": "docs/**"}}),
        ),
        (
            "refs",
            json!({"query": "callX", "refs": ["refs/heads/other"]}),
        ),
        ("case_sensitive", json!({"query": "callx"})),
        ("repo", z("repo:web")),
        ("file", z("file:docs")),
        ("lang", z("lang:rust")),
        ("rev", z("rev:other")),
        (
            "case",
            json!({"query": "callx case:yes", "syntax": "zoekt"}),
        ),
        ("-term", z("-test")),
    ]
}

/// What does not narrow: the text itself, how rows are shown, and limits,
/// which make an answer that they cut `complete: false`.
const OTHER: &[&str] = &[
    "query",
    "syntax",
    "regex",
    "mode",
    "select",
    "content",
    "order",
    "k",
    "per_repo_limit",
    "lines_per_file",
    "context",
    "spans",
    "cursor",
    "snapshot",
    "response_format",
    "on_incomplete",
];

#[test]
fn a_narrowed_call_is_complete_for_its_part_alone() {
    let (_dir, core) = server();
    assert_eq!(rows(&core, "search_code", &json!({"query": "callX"})), 1);
    for (name, args) in narrowed() {
        assert_eq!(rows(&core, "search_code", &args), 0, "{name}");
    }
    let any_case = json!({"query": "callx", "case_sensitive": false});
    assert_eq!(rows(&core, "search_code", &any_case), 1);
    let snippet = json!({"snippet": "callX"});
    assert_eq!(rows(&core, "where_else", &json!({"target": snippet})), 2);
    for scope in [json!({"repos": ["h/acme/web"]}), json!({"path": "docs/**"})] {
        let args = json!({"target": snippet, "scope": scope});
        assert_eq!(rows(&core, "where_else", &args), 0, "{args}");
    }
    // A limit that cuts is told.
    for limit in ["k", "per_repo_limit"] {
        let args = json!({"query": "package", "refs": ["refs/**"], limit: 1});
        let v = call(&core, "search_code", &args).structured;
        assert_eq!(v["complete"], false, "{limit}");
    }
    // This server does not track the lag, and its text does not say so.
    let out = call(&core, "search_code", &json!({"query": "callX"}));
    assert_eq!(out.structured["index_lag_s"], Value::Null);
    assert!(!out.text.contains("index lag"), "{}", out.text);
}

/// A new argument of `search_code` or a new query term must be placed: does
/// it narrow a call, and do the texts have to name it?
#[test]
fn every_argument_and_term_is_known_to_narrow_or_not() {
    let defs = tools::definitions();
    let d = defs.iter().find(|d| d["name"] == "search_code").unwrap();
    let props = d["inputSchema"]["properties"].as_object().unwrap();
    let scope = props["scope"]["properties"].as_object().unwrap();
    // One-letter names and `revision` are other spellings.
    let terms = lanternfish_server::qs::field_names().filter(|n| n.len() > 1 && *n != "revision");
    let have: BTreeSet<String> = props
        .keys()
        .chain(scope.keys())
        .filter(|n| *n != "scope")
        .cloned()
        .chain(terms.chain(["-term"]).map(str::to_string))
        .collect();
    let known: BTreeSet<String> = narrowed()
        .into_iter()
        .map(|(n, _)| n)
        .chain(OTHER.iter().copied())
        .map(str::to_string)
        .collect();
    assert_eq!(have, known);
}

/// The server's hints tell a caller to narrow, and each text says what a
/// narrowed answer covers.
#[test]
fn the_texts_say_what_a_narrowed_answer_covers() {
    for hint in [
        lanternfish_server::core::BUDGET_HINT,
        lanternfish_server::search_code::MORE_FILES_CURSOR_HINT,
    ] {
        assert!(hint.contains("narrow"), "{hint}");
    }
    for file in RULES {
        let s = source(file);
        let all = passages(&s);
        let names = ["`scope`", "`repo:`", "`file:`", "`lang:`", "`-term`"];
        let p = all
            .iter()
            .find(|p| names.iter().all(|n| p.contains(n)))
            .unwrap_or_else(|| panic!("{file}: nothing names {names:?}"));
        for words in ["narrow", " part", "\"no repository"] {
            assert!(p.contains(words), "{file}: {words} not in: {p}");
        }
        // That claim is quoted only to forbid it or to limit it.
        for (i, _) in s.match_indices("\"no repository") {
            let claim = super::agent_plugin::flat(&s[i..]);
            let before = super::agent_plugin::flat(&s[..i]);
            let limited = claim.starts_with("\"no repository that you can read");
            let forbidden = ["never say", "not say", "Never say"];
            assert!(
                limited || forbidden.iter().any(|w| before.ends_with(w)),
                "{file}: {}",
                claim.chars().take(60).collect::<String>()
            );
        }
    }
}
