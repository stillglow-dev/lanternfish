//! What a client cuts: the server instructions and the tool descriptions of
//! every tool set the server can serve stay under the lengths at which
//! Claude Code cuts them, <https://code.claude.com/docs/en/mcp>
//! ("For MCP server authors"): 4,096 characters for server instructions
//! and for the description of a tool that loads up front, 16,384 for the
//! description of a tool that is loaded through tool search. The server
//! cannot tell which way a client loads a tool, so every description is
//! held to the smaller number. The model sees only the text before the
//! cut, and nothing says that there was more.
//!
//! The lengths are of what each [`Toolset`] serves, not of one constant:
//! every arm, with the navigation tools where the arm takes them, and with
//! the history tools where it takes those.

#[path = "support/corpus.rs"]
mod corpus;

use lanternfish_server::deps::DepsDb;
use lanternfish_server::toolset::{ARMS, Toolset};

/// Server instructions are cut after this many characters.
const MAX_INSTRUCTIONS: usize = 4096;
/// A tool description is cut after this many characters where the tool
/// loads up front. The cut is at 16,384 only where the tool is loaded
/// through tool search, and that number is not the bound here.
const MAX_DESCRIPTION: usize = 4096;

/// Tool sets whose instructions are already over [`MAX_INSTRUCTIONS`], each
/// with its length when it was listed. A client that cuts shows such a set's
/// instructions without their end. A listed set may get shorter and may not
/// grow; one that fits again is taken off the list.
const KNOWN_OVER: [(&str, usize); 3] = [
    ("deps+nav", 4551),
    ("deps_where+nav", 4667),
    ("full+nav", 4667),
];

/// Every tool set the server can serve, by name: `arm`, `arm+nav`,
/// `arm+history`, `arm+nav+history`.
fn tool_sets() -> Vec<(String, Toolset)> {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let files = vec![("a.txt", "a\n".to_string())];
    let spec = vec![("h/acme/alpha", "main", vec![("main", files)])];
    let m = corpus::make_corpus(&dir.path().join("repos"), "limits", spec);
    let graph = corpus::build_graph(&m, &dir.path().join("graph.db"));
    let mut sets = Vec::new();
    for arm in ARMS {
        let db = arm.has_deps().then(|| DepsDb::open(&graph).unwrap());
        let plain = Toolset::new(arm, db).unwrap();
        let nav = plain.clone().with_nav(true).ok();
        for (base, name) in [(Some(plain), arm.to_string()), (nav, format!("{arm}+nav"))] {
            let Some(base) = base else { continue };
            if let Ok(history) = base.clone().with_history(true) {
                sets.push((format!("{name}+history"), history));
            }
            sets.push((name, base));
        }
    }
    sets
}

#[test]
fn no_tool_set_is_cut_by_a_client() {
    let sets = tool_sets();
    // Each arm, and each addition on an arm that takes it.
    assert!(sets.len() > ARMS.len(), "{}", sets.len());
    for want in ["default", "default+nav", "default+nav+history", "full+nav"] {
        assert!(sets.iter().any(|(n, _)| n == want), "{want}");
    }
    let mut failures = Vec::new();
    let mut over = Vec::new();
    for (name, set) in &sets {
        let len = set.instructions().chars().count();
        let known = KNOWN_OVER.iter().find(|(n, _)| n == name);
        match known {
            Some((_, bound)) if len > *bound => failures.push(format!(
                "{name}: instructions grew to {len} characters; listed with {bound}"
            )),
            Some(_) if len <= MAX_INSTRUCTIONS => failures.push(format!(
                "{name}: instructions fit again ({len} characters); take it off KNOWN_OVER"
            )),
            Some(_) => over.push(name.as_str()),
            None if len > MAX_INSTRUCTIONS => failures.push(format!(
                "{name}: instructions are {len} characters, over {MAX_INSTRUCTIONS}"
            )),
            None => {}
        }
        let defs = set.definitions();
        assert_eq!(defs.len(), set.names().len(), "{name}");
        for d in &defs {
            let tool = d["name"].as_str().expect("a name");
            let len = d["description"]
                .as_str()
                .unwrap_or_else(|| panic!("{name}: {tool} has no description"))
                .chars()
                .count();
            if len > MAX_DESCRIPTION {
                failures.push(format!(
                    "{name}: the description of {tool} is {len} characters, over {MAX_DESCRIPTION}"
                ));
            }
        }
    }
    // Every listed name is a tool set that exists.
    let listed: Vec<&str> = KNOWN_OVER.iter().map(|(n, _)| *n).collect();
    over.sort_unstable();
    if failures.is_empty() {
        assert_eq!(over, listed);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
