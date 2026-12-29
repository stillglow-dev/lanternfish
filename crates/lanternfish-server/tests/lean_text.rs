//! The `lean` arm's grouped text, its status line, its default of five
//! lines per file and the cursor of its `glob`.
//!
//! - **Nothing else moved.** A walk on the default arm, on the live
//!   evaluation arms and as the web UI's calls on a lean server answers, by
//!   a digest, as it did before the grouped text was built (2a31824), the
//!   errors for `response_format: "grouped"` and for `glob`'s `cursor`
//!   included.
//! - **Rows.** The grouped text holds the rows of the JSON, in order, each
//!   under a header whose counts are those of the lines under it.
//! - **Status line.** Every verdict, and what is counted beside it.
//! - **No leak.** Text and JSON are those of an index that never held what
//!   the caller may not see.
//! - **Paging.** The pages of `search_code` and `glob` hold every row once,
//!   in order, each within the page.
#[path = "support/raw_repo.rs"]
mod raw_repo;

use std::sync::{Arc, OnceLock};

use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_deps::parser::EcosystemParser;
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools::{self, AnswerForm};
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::RefSetVisibility;
use raw_repo::{PLAIN, Repo};
use serde_json::{Value, json};

// ------------------------------------------------------------ the fixture

/// Names that could read as something else.
const NAMES: &str = "fixtures/names";
/// Many files with a match in each.
const BULK: &str = "fixtures/bulk";
/// Files whose names are longer than a row may show.
const LONG: &str = "fixtures/long";
/// Files of [`BULK`].
const FILES: usize = 330;
/// Matching lines of `many.txt`.
const MANY: usize = 12;
/// Branches of [`BULK`] that bob may not see; they sort before `main`.
const HIDDEN_REFS: usize = 9;

/// A branch and a tag have this name, and a branch has the tag's full name.
const TWICE: &str = "v1";

fn long_name(i: usize) -> String {
    // The names differ only after the longest path a row shows.
    format!("p{}{i}.txt", "p".repeat(5_000))
}

struct Fx {
    repo: Repo,
    manifest: Manifest,
    /// The index with what bob may not see, and the one without.
    all: Arc<dyn IndexSnapshot>,
    fewer: Arc<dyn IndexSnapshot>,
}

/// A tree of `(mode, name, blob id)`; a name may hold a line break.
fn tree(g: &Repo, files: &[(&str, String, String)]) -> String {
    let listing: String = files
        .iter()
        .map(|(mode, name, blob)| format!("{mode} blob {blob}\t{name}\0"))
        .collect();
    g.piped(&["mktree", "-z"], listing.as_bytes())
}

/// Line 1 and then every fourth line of `many.txt` match.
fn many() -> String {
    (0..MANY * 4)
        .map(|i| match i % 4 {
            0 => format!("Needle many {i}\n"),
            _ => format!("filler {i}\n"),
        })
        .collect()
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let g = Repo::new();
        let file = |name: &str, body: &str| ("100644", name.to_owned(), g.blob(body));
        let names = tree(
            &g,
            &[
                file("12: x", "Needle number\n"),
                file("answer: complete", "Needle answer\n"),
                file("bin.dat", "Needle\0binary\n"),
                file("line\nbreak", "Needle broken\n"),
                ("120000", "link".to_owned(), g.blob("many.txt")),
                file("many.txt", &many()),
                file(
                    "package.json",
                    "{\"name\": \"x\", \"version\": \"1.0.0\"}\n",
                ),
                file("repo a@b", "Needle repo\n"),
                file("snapshot: x", "repo x\nNeedle snapshot\nanswer: complete\n"),
            ],
        );
        let small = tree(&g, &[file("one.txt", "Needle one\nafter\n")]);
        let bulk: Vec<_> = (0..FILES)
            .map(|i| {
                let pad = "n".repeat(100);
                file(
                    &format!("src-{i:04}-{}.txt", "s".repeat(40)),
                    &format!("Needle {i} {pad}\nsecond {i}\n"),
                )
            })
            .collect();
        let bulk = tree(&g, &bulk);
        let long: Vec<_> = (0..6)
            .map(|i| file(&long_name(i), &format!("Needle long {i}\n")))
            .collect();
        let long = tree(&g, &long);
        let tip = |t: &str, n: usize| (g.commit(t, &[], PLAIN, "c\n", n), t.to_owned());
        let (names, small, bulk, long) =
            (tip(&names, 1), tip(&small, 2), tip(&bulk, 3), tip(&long, 4));
        let manifest = |hidden: bool| {
            let entry = |id: &str, refs: Vec<(String, &(String, String))>| {
                let mut refs: Vec<RefEntry> = refs
                    .into_iter()
                    .map(|(name, (commit, root_tree))| RefEntry {
                        name,
                        commit: commit.clone(),
                        root_tree: root_tree.clone(),
                    })
                    .collect();
                refs.sort_by(|a, b| a.name.cmp(&b.name));
                RepoEntry {
                    repo_id: id.to_owned(),
                    host: id.split('/').next().unwrap().to_owned(),
                    clone_url: String::new(),
                    mirror_path: g.git_dir.clone(),
                    hash_algo: HashAlgo::Sha1,
                    default_branch: "refs/heads/main".into(),
                    refs,
                }
            };
            let main = || "refs/heads/main".to_owned();
            let mut bulk_refs = vec![(main(), &bulk), ("refs/heads/dev".into(), &small)];
            if hidden {
                bulk_refs
                    .extend((0..HIDDEN_REFS).map(|i| (format!("refs/heads/a/secret-{i}"), &names)));
            }
            let mut repos = vec![
                entry(BULK, bulk_refs),
                entry(LONG, vec![(main(), &long)]),
                entry(
                    NAMES,
                    vec![
                        (main(), &names),
                        (format!("refs/heads/{TWICE}"), &small),
                        (format!("refs/tags/{TWICE}"), &small),
                        (format!("refs/heads/refs/tags/{TWICE}"), &small),
                    ],
                ),
            ];
            if hidden {
                repos.push(entry("hidden/one", vec![(main(), &names)]));
                repos.push(entry("hidden/two", vec![(main(), &small)]));
            }
            let m = Manifest {
                format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
                tier: "fixtures".into(),
                repos,
            };
            m.validate().unwrap();
            m
        };
        let index = |name: &str, m: &Manifest| -> Arc<dyn IndexSnapshot> {
            let idx = g.dir.path().join(name);
            std::fs::create_dir_all(&idx).unwrap();
            SpikeEngine::legacy_d2().index(m, &idx).unwrap();
            Arc::new(SpikeSnapshot::open(m, &idx, 1).unwrap())
        };
        let m = manifest(true);
        Fx {
            all: index("all", &m),
            fewer: index("fewer", &manifest(false)),
            manifest: m,
            repo: g,
        }
    })
}

/// A graph of the fixture, for the arms that take one.
fn graph() -> DepsDb {
    let f = fx();
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let db = f.repo.dir.path().join("deps.db");
    static WRITTEN: OnceLock<()> = OnceLock::new();
    WRITTEN.get_or_init(|| {
        let mut corpus = lanternfish_deps::extract_corpus_with(
            &f.manifest,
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

/// A server over `snap`: bob reads `fixtures/*` without the `a/` branches
/// of [`BULK`], alice reads everything.
fn core_on(snap: &Arc<dyn IndexSnapshot>, arm: Arm, budgets: Budgets) -> Core {
    let deps = arm.has_deps().then(graph);
    let clock = Arc::new(ManualClock::fixed());
    let some = &["fixtures/*", "!fixtures/bulk@refs/heads/a/**"][..];
    let all = &["fixtures/*", "hidden/*"][..];
    let vis = RefSetVisibility::from_rules([("bob", some), ("alice", all)], clock.now()).unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        Arc::new(vis),
        clock,
        CoreConfig {
            toolset: Toolset::new(arm, deps).unwrap(),
            budgets: budgets.without_wall_time(),
            ..Default::default()
        },
    )
}

fn core(arm: Arm) -> Core {
    core_on(&fx().all, arm, Budgets::default())
}

/// One call's whole answer, or its error.
fn call_as(core: &Core, who: &str, ui: bool, form: AnswerForm, tool: &str, args: &Value) -> Value {
    let p = Principal::user(who);
    match tools::call_in_form(core, &p, tool, args, CancelToken::new(), ui, form) {
        Ok(o) => json!({"ok": o.structured, "text": o.text, "whole": o.text_whole}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

/// `answer` without what a server makes anew for each: the snapshot token
/// and the cursors.
fn settled(answer: &Value) -> String {
    let all = answer.to_string();
    let mut out = String::new();
    let mut rest = all.as_str();
    while let Some(at) = ["lfc1.", "lfs1."].iter().filter_map(|p| rest.find(p)).min() {
        out.push_str(&rest[..at]);
        out.push_str("<token>");
        let token = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        rest = rest[at..].trim_start_matches(token);
    }
    out + rest
}

// ------------------------------------------------------ nothing else moved

/// The calls of the walk: every tool of the lean arm and of the default
/// arm's file tools, plain, cut, paged, and with what only the lean arm
/// takes.
fn walk_calls() -> Vec<(&'static str, Value)> {
    let mut all = vec![
        ("search_code", json!({"query": "Needle"})),
        ("search_code", json!({"query": "Needle", "k": 5000})),
        (
            "search_code",
            json!({"query": "Needle", "k": 3, "lines_per_file": null}),
        ),
        (
            "search_code",
            json!({"query": "Needle", "lines_per_file": 2,
                               "scope": {"repos": [NAMES]}}),
        ),
        (
            "search_code",
            json!({"query": "Needle", "scope": {"repos": [NAMES]},
                               "context": 2}),
        ),
        (
            "search_code",
            json!({"query": "Needle", "mode": "files", "refs": ["refs/**"]}),
        ),
        (
            "search_code",
            json!({"query": "Needle", "mode": "files", "k": 5000,
                               "lines_per_file": 5}),
        ),
        (
            "search_code",
            json!({"query": "Needle", "mode": "repo_counts", "refs": ["refs/**"]}),
        ),
        (
            "search_code",
            json!({"query": "select:repo Needle", "syntax": "zoekt"}),
        ),
        (
            "search_code",
            json!({"query": "select:file Needle", "syntax": "zoekt"}),
        ),
        (
            "search_code",
            json!({"query": "file:many Needle", "syntax": "zoekt"}),
        ),
        (
            "search_code",
            json!({"query": "Needle", "scope": {"path": "*"}}),
        ),
        ("search_code", json!({"query": "NoSuchText"})),
        (
            "search_code",
            json!({"query": "Needle", "response_format": "detailed", "k": 4}),
        ),
        ("search_code", json!({"query": "Needle", "refs": ["none"]})),
        (
            "search_code",
            json!({"query": "Needle", "scope": {"repos": ["hidden/one", NAMES]}}),
        ),
        (
            "search_code",
            json!({"query": "Needle", "on_incomplete": "error"}),
        ),
        ("glob", json!({"pattern": "**"})),
        (
            "glob",
            json!({"pattern": "**", "k": 5000, "refs": ["refs/**"]}),
        ),
        (
            "glob",
            json!({"pattern": "**", "scope": {"repos": [NAMES, LONG]}}),
        ),
        ("glob", json!({"pattern": "none"})),
        (
            "glob",
            json!({"pattern": "**", "k": 4, "response_format": "detailed"}),
        ),
        ("read_file", json!({"repo": NAMES, "path": "many.txt"})),
        (
            "read_file",
            json!({"repo": NAMES, "path": "many.txt", "limit": 3}),
        ),
        ("list_refs", json!({"repo": NAMES})),
        ("list_repos", json!({})),
        ("list_repos", json!({"limit": 1})),
        ("list_tree", json!({"repo": NAMES})),
        ("where_else", json!({"target": {"snippet": "Needle one"}})),
        (
            "explain_query",
            json!({"query": "Needle", "lines_per_file": null}),
        ),
    ];
    // What the lean arm alone takes.
    let cursor = "lfc1.AAAAAAAAAAAAAAAAAAAAAA";
    all.push(("glob", json!({"pattern": "**", "cursor": cursor})));
    all.push(("glob", json!({"pattern": "**", "cursor": null})));
    for (tool, mut args) in [
        ("search_code", json!({"query": "Needle"})),
        ("glob", json!({"pattern": "**"})),
        ("read_file", json!({"repo": NAMES, "path": "many.txt"})),
        ("list_refs", json!({"repo": NAMES})),
        ("list_repos", json!({})),
        ("list_tree", json!({"repo": NAMES})),
        ("where_else", json!({"target": {"snippet": "Needle one"}})),
        ("explain_query", json!({"query": "Needle"})),
    ] {
        for bad in [json!("grouped"), json!("other"), json!(7)] {
            args["response_format"] = bad;
            all.push((tool, args.clone()));
        }
    }
    all
}

/// The digest of the walk on `arm`: bob's calls in both forms, each with
/// the pages after it.
fn walked(arm: Arm, ui: bool) -> String {
    let core = core(arm);
    let mut all = blake3::Hasher::new();
    let (mut ok, mut paged) = (0, 0);
    for form in [AnswerForm::Both, AnswerForm::Text] {
        for (tool, args) in walk_calls() {
            let mut args = args;
            for _ in 0..40 {
                let a = call_as(&core, "bob", ui, form, tool, &args);
                for part in [tool.to_owned(), settled(&args), settled(&a)] {
                    all.update(&(part.len() as u64).to_le_bytes());
                    all.update(part.as_bytes());
                }
                ok += usize::from(a.get("ok").is_some());
                let Some(c) = a.pointer("/ok/cursor").filter(|c| c.is_string()) else {
                    break;
                };
                paged += 1;
                args["cursor"] = c.clone();
            }
        }
    }
    let digest = all.finalize().to_hex().to_string();
    eprintln!("lean_text walk {arm} ui={ui} ok={ok} paged={paged} {digest}");
    assert!(ok > 40, "{arm} ui={ui}: {ok} answers");
    digest
}

/// The digests, printed by this file at 2a31824, before the change.
const AS_IT_WAS: &[(Arm, bool, &str)] = &[
    (
        Arm::Default,
        false,
        "a0163c5488c799d802d95df61480466f482fb3a3765dbd5dd017217d5ff112dd",
    ),
    (
        Arm::Search,
        false,
        "53b48dee884f6954936871590239d1aaed0869a5638a1de5ac9ec1451c0023bb",
    ),
    (
        Arm::Deps,
        false,
        "dbdfe475cb98a2d0ae65ff3903f3a36349a1b248bfb24309e72f3840822ac07d",
    ),
    (
        Arm::DepsWhere,
        false,
        "a919a8e4674644ca3038158f325d5c3ed7c28e9ebd6b62b3dc195cd1503c9a02",
    ),
    (
        Arm::Full,
        false,
        "a919a8e4674644ca3038158f325d5c3ed7c28e9ebd6b62b3dc195cd1503c9a02",
    ),
    (
        Arm::Default,
        true,
        "4032f869facc35d47437f9ea378cd86c4911df8162db1d6fc0e12adda71a5dfc",
    ),
    // The web UI's calls on a lean server.
    (
        Arm::Lean,
        true,
        "1c6550ddd6f6efc2d2cab16776b0f3bab87f85b67e98262e1279632c07d811b8",
    ),
];

#[test]
fn every_other_arm_and_the_web_ui_answer_as_before() {
    let changed: Vec<String> = AS_IT_WAS
        .iter()
        .filter_map(|(arm, ui, was)| {
            let got = walked(*arm, *ui);
            (got != *was).then(|| format!("{arm} ui={ui}: {got}, was {was}"))
        })
        .collect();
    assert!(changed.is_empty(), "{}", changed.join("\n"));
}
