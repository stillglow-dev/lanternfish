//! A frozen arm (one with `Arm::frozen_copy`) exists so that old and new
//! can be compared: the text of its answers is the text it had before the
//! text began to say what lets it be sent alone (the commit and the size in
//! the head lines of `list_tree` and `read_file`, the count of
//! `where_else`'s occurrences, a cut path, the kind of a row that is no
//! file, the modes of a changed file, `order rank`, the age of the
//! permissions, and the others of `tools::says_more`).
//!
//! Each frozen arm is walked over its tools with answers that would bring
//! out each of those that a real answer of such an arm can hold. None
//! appears, and the texts are, by a digest, the ones the same calls gave at
//! the commit before the additions (38e11c5, the parent of the commit whose
//! subject begins "MCP answers: with the header Lanternfish-Answer: text").
//! This file uses nothing newer than that commit, so that it runs there
//! unchanged: the digests below were printed by it there.
#[path = "support/raw_repo.rs"]
mod raw_repo;

use std::sync::{Arc, OnceLock};

use lanternfish_core::Engine;
use lanternfish_deps::parser::EcosystemParser;
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{ARMS, Arm, Toolset};
use lanternfish_server::visibility::{RefSetVisibility, Visibility, VisibleView};
use raw_repo::{PLAIN, REPO, Repo};
use serde_json::{Value, json};

// ------------------------------------------------------------ the fixture

/// How long ago the permissions were confirmed, on every server here.
const STALE_S: u64 = 90;

/// A file name longer than a row may show: its rows have `path_cut`.
fn long_name() -> String {
    format!("a{}.java", "p".repeat(300_000))
}

/// The rules' views, confirmed [`STALE_S`] seconds ago.
#[derive(Debug)]
struct Aged(RefSetVisibility);

impl Visibility for Aged {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        Ok(self.0.view(p, snap)?.with_freshness(STALE_S, None))
    }
    fn full_view(&self, view: &VisibleView, snap: &dyn IndexSnapshot) -> Option<bool> {
        self.0.full_view(view, snap)
    }
}

struct Fx {
    repo: Repo,
    base: String,
    tip: String,
    /// The blob of the small files, the long-named one among them.
    small: String,
    snap: Arc<dyn IndexSnapshot>,
}

/// A tree of `(mode, name, blob id)`.
fn tree(g: &Repo, files: &[(&str, String, &str)]) -> String {
    let listing: String = files
        .iter()
        .map(|(mode, name, blob)| format!("{mode} blob {blob}\t{name}\n"))
        .collect();
    g.piped(&["mktree"], listing.as_bytes())
}

/// Two commits. Between them: a file is modified, one becomes executable,
/// an executable is added and one deleted, a symlink is added, and the
/// file with the name too long to show is modified.
fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let g = Repo::new();
        let small = g.blob("class Needle { int one; }\n");
        let other = g.blob("class Needle { int two; }\n");
        let script = g.blob("#!/bin/sh\necho Needle\n");
        let target = g.blob("f");
        let manifest = g.blob("{\"name\": \"sizes\", \"version\": \"1.0.0\"}\n");
        let long = long_name();
        let base = tree(
            &g,
            &[
                ("100644", long.clone(), &small),
                ("100644", "f".into(), &small),
                ("100644", "g".into(), &small),
                ("100755", "old.sh".into(), &script),
                ("100644", "package.json".into(), &manifest),
                ("100644", "tool.sh".into(), &script),
            ],
        );
        let tip = tree(
            &g,
            &[
                ("100644", long, &other),
                ("100644", "f".into(), &small),
                ("100644", "g".into(), &other),
                ("120000", "link".into(), &target),
                ("100644", "package.json".into(), &manifest),
                ("100755", "run.sh".into(), &script),
                ("100755", "tool.sh".into(), &script),
            ],
        );
        let base = g.commit(&base, &[], PLAIN, "base\n", 1);
        let tip = g.commit(&tip, std::slice::from_ref(&base), PLAIN, "tip\n", 2);
        let m = g.manifest(&tip);
        let idx = g.dir.path().join("index");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
        let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
        Fx {
            repo: g,
            base,
            tip,
            small,
            snap,
        }
    })
}

fn graph(f: &Fx) -> DepsDb {
    let m = f.repo.manifest(&f.tip);
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let db = f.repo.dir.path().join("deps.db");
    static WRITTEN: OnceLock<()> = OnceLock::new();
    WRITTEN.get_or_init(|| {
        let mut corpus = lanternfish_deps::extract_corpus_with(
            &m,
            &[],
            &parsers,
            &lanternfish_deps::Limits::DEFAULT,
            None,
            |_| {},
        )
        .unwrap();
        let resolved = lanternfish_deps::resolve::resolve(&mut corpus);
        lanternfish_deps::store::write_with(&db, &corpus, &resolved, &[], None).unwrap();
    });
    DepsDb::open(&db).unwrap()
}

/// A server on `arm` whose permissions are [`STALE_S`] seconds old.
fn core(arm: Arm) -> Core {
    let f = fx();
    let deps = arm.has_deps().then(|| graph(f));
    let clock = Arc::new(ManualClock::fixed());
    let sees = &["fixtures/*"][..];
    let vis = RefSetVisibility::from_rules([("bob", sees)], clock.now()).unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(f.snap.clone())),
        Arc::new(Aged(vis)),
        clock,
        CoreConfig {
            toolset: Toolset::new(arm, deps).unwrap(),
            ..Default::default()
        },
    )
}

// --------------------------------------------------------------- the walk

/// The calls: each tool a frozen arm can have that the additions touch,
/// with an answer that would bring them out.
fn calls() -> Vec<(&'static str, Value)> {
    let f = fx();
    vec![
        // Matching lines of a file with a cut path.
        ("search_code", json!({"query": "Needle"})),
        // Rows of files, one with a cut path.
        ("search_code", json!({"query": "Needle", "mode": "files"})),
        (
            "search_code",
            json!({"query": "Needle", "mode": "repo_counts"}),
        ),
        // A symlink, executables, a cut path.
        ("glob", json!({"pattern": "**"})),
        ("list_tree", json!({"repo": REPO})),
        ("read_file", json!({"repo": REPO, "path": "tool.sh"})),
        ("list_refs", json!({"repo": REPO})),
        // A change of mode, an added and a deleted executable, an added
        // symlink, a cut path.
        (
            "compare_revisions",
            json!({"repo": REPO, "base": f.base, "head": "main"}),
        ),
        (
            "compare_revisions",
            json!({"repo": REPO, "base": f.base, "head": "main", "patch": true,
                   "path_glob": "*.sh"}),
        ),
        // The occurrences of a blob, one at a cut path.
        ("where_else", json!({"target": {"blob": f.small}})),
        ("where_else", json!({"target": {"snippet": "echo Needle"}})),
        ("explain_query", json!({"query": "Needle"})),
    ]
}

/// What the text has said since: `(what, tool or "" for every tool, the
/// words)`. A frozen arm's text has none.
const ADDITIONS: &[(&str, &str, &str)] = &[
    ("a cut path, on a row", "", " [path cut]"),
    ("a cut path, under matching lines", "", "… path cut"),
    ("the commit of a listing", "list_tree", " (commit "),
    ("the size and commit of a file", "read_file", " bytes"),
    ("the commit of a file", "read_file", "commit "),
    ("the kind of a row", "glob", " [symlink]"),
    ("the kind of an entry", "list_tree", " [symlink]"),
    ("not searchable, no reason", "glob", " [not searchable]"),
    ("the repository of a listing", "list_refs", "note: repo "),
    ("a ref that is not indexed", "list_refs", " (not indexed)"),
    ("the count of occurrences", "where_else", " occurrences, "),
    ("a mode", "compare_revisions", " [mode "),
    ("how far a walk came", "", " walked_until "),
    (
        "the age of the permissions",
        "",
        "permissions were last confirmed",
    ),
    ("the order", "", "note: order rank"),
];

/// The additions a real answer of these calls shows where the text says
/// them (the default arm): the control that the walk would bring them out.
const SHOWN_BY_THE_WALK: &[&str] = &[
    " [path cut]",
    "… path cut",
    " (commit ",
    " bytes",
    " [symlink]",
    " occurrences, ",
    " [mode 100644 -> 100755]",
    " [mode 100755]",
    " [mode 120000]",
    "permissions were last confirmed",
];

/// bob's text of the call, without what a server makes anew for each: the
/// snapshot token and the cursors.
fn text(core: &Core, tool: &str, args: &Value) -> String {
    let o = tools::call(
        core,
        &Principal::user("bob"),
        tool,
        args,
        CancelToken::new(),
    )
    .unwrap_or_else(|e| panic!("{tool} {args}: {}", e.to_json()));
    let mut out = String::new();
    let mut rest = o.text.as_str();
    while let Some(at) = ["lfc1.", "lfs1."].iter().filter_map(|p| rest.find(p)).min() {
        out.push_str(&rest[..at]);
        out.push_str("<token>");
        let token = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        rest = rest[at..].trim_start_matches(token);
    }
    out + rest
}

/// The texts of the walk on `arm`: `(tool, arguments, text)` of each call
/// whose tool the arm has.
fn walk(arm: Arm) -> Vec<(&'static str, Value, String)> {
    let core = core(arm);
    let mut out = Vec::new();
    for (tool, args) in calls() {
        if core.toolset().contains(tool) {
            let t = text(&core, tool, &args);
            out.push((tool, args, t));
        }
    }
    out
}

fn digest(texts: &[(&'static str, Value, String)]) -> String {
    let mut all = blake3::Hasher::new();
    for (tool, args, text) in texts {
        for part in [
            tool.as_bytes(),
            args.to_string().as_bytes(),
            text.as_bytes(),
        ] {
            all.update(&(part.len() as u64).to_le_bytes());
            all.update(part);
        }
    }
    all.finalize().to_hex().to_string()
}

fn frozen_arms() -> Vec<Arm> {
    ARMS.into_iter()
        .filter(|a| a.frozen_copy().is_some())
        .collect()
}

/// The digest of each frozen arm's walk, printed by this file at 38e11c5
/// (see the head of the file).
/// The arms with the same tools among these gave the same texts.
const WITHOUT_WHERE_ELSE: &str = "797bfe417c214a7037b709f572a75b9d51d86b810562ee0c3240ed1c7fffce6d";
const WITH_WHERE_ELSE: &str = "94d530732ba370c0122f9f2bc8706832f4d487b6ea81177ccb0d51a9e89dd32b";
const RANKED: &str = "82b31cef04679daf8b0f675bdfa850f25c177a98c365a9755db65aaaec0da2f3";
const AS_IT_WAS: &[(&str, &str)] = &[
    ("deps1", WITHOUT_WHERE_ELSE),
    ("deps_where1", WITH_WHERE_ELSE),
    ("deps1_union", WITHOUT_WHERE_ELSE),
    ("deps1_followup", WITHOUT_WHERE_ELSE),
    ("deps1_verify", WITHOUT_WHERE_ELSE),
    ("search_ranked1", RANKED),
    ("search1", WITHOUT_WHERE_ELSE),
    ("full1", WITH_WHERE_ELSE),
];

#[test]
fn a_frozen_arm_says_what_it_said_before_the_additions() {
    let arms = frozen_arms();
    assert_eq!(arms.len(), AS_IT_WAS.len());
    let mut changed = Vec::new();
    for arm in arms {
        let texts = walk(arm);
        // Every arm has the search and file tools; two have `where_else`.
        assert!(texts.len() >= 10, "{arm}: {} calls", texts.len());
        let tools: Vec<&str> = texts.iter().map(|t| t.0).collect();
        assert_eq!(tools.contains(&"where_else"), arm.has_where_else(), "{arm}");
        for (tool, args, text) in &texts {
            eprintln!(
                "frozen_text {arm} {tool} {args} {}",
                digest(&[(tool, args.clone(), text.clone())])
            );
            for (what, of, words) in ADDITIONS {
                if of.is_empty() || of == tool {
                    assert!(
                        !text.contains(words),
                        "{arm} {tool} {args}: the text says {what} ({words:?}):\n{}",
                        &text[..text.len().min(2000)]
                    );
                }
            }
        }
        let got = digest(&texts);
        eprintln!("frozen_text {arm} all {got}");
        let was = AS_IT_WAS.iter().find(|(name, _)| *name == arm.as_str());
        let (_, was) = was.unwrap_or_else(|| panic!("{arm}: no digest"));
        if got != *was {
            changed.push(format!("{arm}: {got}, was {was}"));
        }
    }
    assert!(
        changed.is_empty(),
        "a frozen arm's text is not the one it had:\n{}",
        changed.join("\n")
    );
}

/// The control: on the default arm the same calls say each of these, so
/// the walk above would have brought them out. (Fails at 38e11c5, where no
/// arm said them.)
#[test]
fn the_same_walk_brings_out_the_additions_on_the_default_arm() {
    let all: String = walk(Arm::Default)
        .into_iter()
        .map(|(_, _, text)| text + "\n")
        .collect();
    for words in SHOWN_BY_THE_WALK {
        assert!(all.contains(words), "no answer says {words:?}");
    }
    // A ranked order is one arm's alone: its searches are ranked, and on a
    // live arm a ranked answer says so.
    let ranked = text(
        &core(Arm::SearchRanked1),
        "search_code",
        &json!({"query": "Needle"}),
    );
    assert!(!ranked.contains("note: order rank"));
    let o = tools::call(
        &core(Arm::SearchRanked1),
        &Principal::user("bob"),
        "search_code",
        &json!({"query": "Needle"}),
        CancelToken::new(),
    )
    .unwrap();
    assert_eq!(o.structured["order"], "rank");
    assert_eq!(o.structured["perm_staleness_s"], STALE_S);
}
