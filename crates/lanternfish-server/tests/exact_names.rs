//! Names from a repository that break a line, are not shown or read like a
//! line of ours, through every tool: the structured content and the detailed
//! text hold them exactly as they are, and the concise text has as many lines
//! as it has rows.
//!
//! [`table`] has a row for every tool that any server serves
//! ([`the_table_has_every_tool`]).

#[path = "support/raw_repo.rs"]
mod raw_repo;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;

use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_deps::parser::EcosystemParser;
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools::{ToolOutput, UI_HISTORY_TOOLS, UI_TOOLS};
use lanternfish_server::toolset::{ARMS, Arm, Toolset};
use lanternfish_server::visibility::AllVisible;
use rand::seq::IndexedRandom;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use raw_repo::{Repo, output};
use serde_json::{Value, json};

const REPO: &str = "h/odd";
/// A repository whose files in the same directories use what [`REPO`] publishes.
const USER: &str = "h/user";
/// The default branch. A ref name holds no blank, no `:` and no control
/// character.
const MAIN: &str = "refs/heads/m\u{2028}a\u{feff}i\u{200d}n\u{202e}";

/// Characters that show nothing and stay as they are.
const UNSEEN: [char; 7] = [
    '\u{feff}',
    '\u{200c}',
    '\u{200d}',
    '\u{ad}',
    '\u{2063}',
    '\u{fe0f}',
    '\u{e0001}',
];

/// [`UNSEEN`], and characters that a line shows as `U+XXXX` or as a blank.
const ODD: [char; 18] = [
    '\u{feff}',
    '\u{200c}',
    '\u{200d}',
    '\u{ad}',
    '\u{2063}',
    '\u{fe0f}',
    '\u{e0001}',
    '\u{200b}',
    '\u{202e}',
    '\u{2028}',
    '\u{2029}',
    '\u{85}',
    '\u{1b}',
    '\n',
    '\r',
    '\t',
    ' ',
    '\u{a0}',
];

/// Parts of random names: starts of lines of ours, rows, and plain text.
const PARTS: [&str; 20] = [
    "snapshot: ",
    "lfs1.x",
    "complete: ",
    "skipped: ",
    "NEW ",
    "commit ",
    "--",
    "(",
    "[",
    "  ",
    "h/b@main:",
    "@",
    ":",
    "1. search_code ",
    "2. lf_deps_impact ",
    "a",
    "Zo\u{eb}",
    "/",
    "7",
    "\u{1f469}",
];

/// What the files and commits of the repository are called.
struct Names {
    /// Directories; each has the files `f.go` and `package.json`.
    dirs: Vec<String>,
    /// The author of the second commit: no line end, `<` or `>`.
    author: String,
    /// The title of the second commit: no line end.
    title: String,
}

/// The names each tool is asked for by hand.
fn by_hand() -> Names {
    let dirs = [
        "a\nh/zz@main:b",
        "b\tc\u{2028}d",
        "snapshot: lfs1.x",
        "\u{feff}snapshot: lfs1.y",
        "s\u{200d}napshot: lfs1.z",
        "h/zz@main:c",
        " \u{2063}d",
        "ordinary",
        // After it by the bytes of the path, before it in a tree of git.
        "ordinary-b",
        "\u{646}\u{645}\u{200c}\u{62e}",
    ];
    Names {
        dirs: dirs.map(String::from).to_vec(),
        author: "\tA\u{2028}n\tn\u{200d}\u{202e}".into(),
        title: "snapshot: \u{2028}lfs1.x\t\u{feff}\u{202e}y".into(),
    }
}

/// A path in the input of `git fast-import`.
fn quoted(path: &str) -> String {
    let mut q = String::from("\"");
    for b in path.bytes() {
        let _ = write!(q, "\\{b:03o}");
    }
    q + "\""
}

struct Fixture {
    names: Names,
    base: String,
    tip: String,
    /// The default tools with history and navigation.
    main: Core,
    /// The arms with a dependency graph.
    full: Core,
    union: Core,
    followup: Core,
    _repos: [Repo; 2],
}

impl Names {
    /// Every path with `file` in it, sorted.
    fn paths(&self, file: &str) -> Vec<String> {
        sorted(self.dirs.iter().map(|d| format!("{d}/{file}")))
    }

    /// A directory with `unseen` in it that a path argument can name.
    fn askable(&self, unseen: char) -> &str {
        let ok = |d: &&String| !d.contains(|c: char| c.is_control()) && d.contains(unseen);
        self.dirs.iter().find(ok).unwrap()
    }

    /// The `n`-th commit of `repo`: these files in every directory.
    fn commit(&self, repo: &Repo, n: usize, who: &str, title: &str, files: &[(&str, &str)]) {
        let mut s = format!(
            "commit {MAIN}\nauthor {who} <t@example.test> {n} +0000\n\
             committer {who} <t@example.test> {n} +0000\ndata {}\n{title}\n",
            title.len()
        );
        if n > 1 {
            let _ = writeln!(s, "from {MAIN}^0");
        }
        for d in &self.dirs {
            for (file, text) in files {
                let path = quoted(&format!("{d}/{file}"));
                let _ = write!(s, "M 100644 inline {path}\ndata {}\n{text}\n", text.len());
            }
        }
        repo.piped(&["fast-import", "--quiet"], s.as_bytes());
    }

    /// The repositories of these names, and servers over them.
    fn serve(self) -> Fixture {
        let (repo, user) = (Repo::new(), Repo::new());
        let author = (&*self.author, &*self.title);
        for (n, (who, title)) in [(1, ("t", "first")), (2, author)] {
            let go = format!("package p\n\nfunc needle() int {{ return {n} }}\n");
            let npm = format!(
                r#"{{"name": "lib", "version": "{n}.0.0", "dependencies": {{"dep": "^{n}"}}}}"#
            );
            self.commit(
                &repo,
                n,
                who,
                title,
                &[("f.go", &go), ("package.json", &npm)],
            );
        }
        let npm = r#"{"name": "user", "version": "1.0.0", "dependencies": {"lib": "^2"}}"#;
        let js = "import x from 'lib'\n";
        self.commit(&user, 1, "t", "c", &[("g.js", js), ("package.json", npm)]);
        let entry = |id: &str, r: &Repo| RepoEntry {
            repo_id: id.into(),
            host: "h".into(),
            clone_url: String::new(),
            mirror_path: r.git_dir.clone(),
            hash_algo: HashAlgo::Sha1,
            default_branch: MAIN.into(),
            refs: vec![RefEntry {
                name: MAIN.into(),
                commit: r.piped(&["rev-parse", MAIN], b""),
                root_tree: r.piped(&["rev-parse", &format!("{MAIN}^{{tree}}")], b""),
            }],
        };
        let m = Manifest {
            format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
            tier: "fixtures".into(),
            repos: vec![entry(REPO, &repo), entry(USER, &user)],
        };
        let tip = m.repos[0].refs[0].commit.clone();
        let base = repo.piped(&["rev-parse", &format!("{MAIN}~1")], b"");
        m.validate().unwrap();

        let nav = NavBuild::in_process();
        let scheme = nav.scheme();
        let idx = repo.dir.path().join("index");
        std::fs::create_dir_all(&idx).unwrap();
        let mut engine = SpikeEngine::legacy_d2().with_nav(nav);
        engine.index(&m, &idx).unwrap();
        let snap = SpikeSnapshot::open(&m, &idx, 1).unwrap();
        let snap: Arc<dyn IndexSnapshot> = Arc::new(snap.with_nav(scheme).unwrap());

        let owned = lanternfish_deps::default_parsers();
        let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
        let limits = lanternfish_deps::Limits::DEFAULT;
        let mut corpus =
            lanternfish_deps::extract_corpus_with(&m, &[], &parsers, &limits, None, |_| {})
                .unwrap();
        let resolved = lanternfish_deps::resolve::resolve(&mut corpus);
        let db = repo.dir.path().join("deps.db");
        lanternfish_deps::store::write_with(&db, &corpus, &resolved, &[], None).unwrap();

        let core = |toolset: Toolset| {
            let clock = Arc::new(ManualClock::fixed());
            let all = Arc::new(AllVisible::new(clock.now()));
            let cfg = CoreConfig {
                toolset,
                ..Default::default()
            };
            Core::with_config(Arc::new(StaticSource::new(snap.clone())), all, clock, cfg)
        };
        let arm = |a: Arm| core(Toolset::new(a, Some(DepsDb::open(&db).unwrap())).unwrap());
        Fixture {
            main: core(everything(Toolset::default())),
            full: arm(Arm::Full),
            union: arm(Arm::Deps1Union),
            followup: arm(Arm::Deps1Followup),
            names: self,
            base,
            tip,
            _repos: [repo, user],
        }
    }
}

/// `t` with navigation and history, where its arm can have them.
fn everything(t: Toolset) -> Toolset {
    let t = t.clone().with_nav(true).unwrap_or(t);
    t.clone().with_history(true).unwrap_or(t)
}

fn sorted(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut v: Vec<String> = names.into_iter().collect();
    v.sort();
    v
}

/// The values at `at` in `v`: keys and `*` (every entry), with `/` between.
fn at<'a>(v: &'a Value, at: &str) -> Vec<&'a Value> {
    at.split('/').fold(vec![v], |all, k| {
        let next = |v: &'a Value| -> Vec<&'a Value> {
            match (k, v) {
                ("*", Value::Array(a)) => a.iter().collect(),
                ("*", Value::Object(o)) => o.values().collect(),
                _ => v.get(k).into_iter().collect(),
            }
        };
        all.into_iter().flat_map(next).collect()
    })
}

/// One call, and what its answer has to hold.
struct Row<'a> {
    core: &'a Core,
    tool: &'static str,
    args: Value,
    /// Where names are in the answer, and all that are there, sorted.
    names: Vec<(&'static str, Vec<String>)>,
    /// The lines of the concise text above the facts: this many, and one for
    /// each value at these places.
    lines: (usize, Vec<&'static str>),
}

/// Every tool, and `search_code` and the dependency tools in each form that
/// has an answer of its own.
fn table(f: &Fixture) -> Vec<Row<'_>> {
    let n = &f.names;
    let one = |s: &str| vec![s.to_owned()];
    let all = |s: &str| vec![s.to_owned(); n.dirs.len()];
    let (go, npm) = (n.paths("f.go"), n.paths("package.json"));
    let both = sorted(go.iter().chain(&npm).cloned());
    let branch = MAIN.strip_prefix("refs/heads/").unwrap();
    let cites = |repo: &str, paths: &[String], line: &str| {
        sorted(paths.iter().map(|p| format!("{repo}@{branch}:{p}{line}")))
    };
    // What the calls that take a path or a module ask for.
    let asked_dirs = ['\u{200d}', '\u{feff}'].map(|c| n.askable(c));
    let titles = || sorted([n.title.clone(), "first".into()]);
    let authors = || sorted([n.author.clone(), "t".into()]);
    let needle = |mode: &str| json!({"query": "needle", "mode": mode, "k": 10_000});
    let claim = json!({"repo": REPO, "kind": "contains", "subject": {"query": "needle"}});
    let mut t = Vec::new();
    let mut row = |core, tool, args, names: &[(&'static str, Vec<String>)], lines| {
        t.push(Row {
            core,
            tool,
            args,
            names: names.to_vec(),
            lines,
        });
    };
    let m = &f.main;
    let refs = |at| (at, one(MAIN));

    let hits = [("results/*/path", go.clone()), ("results/*/ref", all(MAIN))];
    row(
        m,
        "search_code",
        needle("matches"),
        &hits,
        (0, vec!["results/*/lines/*"]),
    );
    row(
        m,
        "search_code",
        needle("files"),
        &hits,
        (0, vec!["results/*"]),
    );
    row(
        m,
        "search_code",
        json!({"query": "needle", "mode": "repo_counts"}),
        &[refs("results/*/ref")],
        (0, vec!["results/*"]),
    );
    let history = json!({"query": "", "history": "commits", "scope": {"repos": [REPO]}});
    row(
        m,
        "search_code",
        history,
        &[
            ("results/*/subject", titles()),
            ("results/*/author/name", authors()),
        ],
        (0, vec!["results/*"]),
    );
    let glob = [
        ("results/*/path", both.clone()),
        ("results/*/ref", vec![MAIN.to_owned(); both.len()]),
    ];
    row(
        m,
        "glob",
        json!({"pattern": "**", "k": 10_000, "scope": {"repos": [REPO]}, "refs": [MAIN]}),
        &glob,
        (0, vec!["results/*"]),
    );
    let mut top: Vec<String> = n
        .dirs
        .iter()
        .map(|d| d.split('/').next().unwrap().into())
        .collect();
    top.sort();
    top.dedup();
    row(
        m,
        "list_tree",
        json!({"repo": REPO}),
        &[("results/entries/*/path", top), refs("results/ref")],
        (1, vec!["results/entries/*"]),
    );
    row(
        m,
        "list_refs",
        json!({"repo": REPO}),
        &[refs("results/refs/*/name")],
        (0, vec!["results/refs/*"]),
    );
    row(
        m,
        "list_repos",
        json!({}),
        &[("results/repos/*/default_ref", vec![MAIN.to_owned(); 2])],
        (0, vec!["results/repos/*"]),
    );
    // Its concise text is JSON, which `check` decodes.
    row(
        m,
        "explain_query",
        json!({"query": "needle"}),
        &[(
            "results/scope/refs/*",
            [REPO, USER].map(|r| format!("{r}@{MAIN}")).to_vec(),
        )],
        (0, vec![]),
    );
    row(
        m,
        "compare_revisions",
        json!({"repo": REPO, "base": f.base, "head": MAIN}),
        &[
            ("results/changes/*/path", both.clone()),
            ("results/base/commit", one(&f.base)),
            refs("results/head/ref"),
        ],
        (1, vec!["results/changes/*"]),
    );
    row(
        m,
        "compare_revisions",
        json!({"repo": REPO, "base": MAIN, "head": f.base}),
        &[
            refs("results/base/ref"),
            ("results/base/commit", one(&f.tip)),
            ("results/head/commit", one(&f.base)),
        ],
        (1, vec!["results/changes/*"]),
    );

    let nav = [
        ("results/results/*/path", go.clone()),
        ("results/results/*/ref", all(MAIN)),
    ];
    for tool in ["lf_nav_definitions", "lf_nav_references"] {
        row(
            m,
            tool,
            json!({"symbol": "needle", "limit": 200}),
            &nav,
            (2, vec!["results/results/*"]),
        );
    }
    let commits = [
        ("results/commits/*/subject", titles()),
        ("results/commits/*/author/name", authors()),
        refs("results/ref"),
    ];
    row(
        m,
        "list_commits",
        json!({"repo": REPO}),
        &commits,
        (1, vec!["results/commits/*"]),
    );
    for dir in asked_dirs {
        let file = format!("{dir}/f.go");
        let by_file = json!({"repo": REPO, "ref": MAIN, "path": file});
        let mut lines = by_file.clone();
        lines["start_line"] = json!(1);
        lines["end_line"] = json!(3);
        row(
            m,
            "read_file",
            by_file.clone(),
            &[("results/path", one(&file)), refs("results/ref")],
            (1, vec!["results/lines/*"]),
        );
        row(
            m,
            "where_else",
            json!({"target": {"file": by_file}, "refs": [MAIN]}),
            &[
                ("results/occurrences/*/path", go.clone()),
                ("results/occurrences/*/ref", all(MAIN)),
            ],
            // The line that counts the occurrences, and the rows.
            (1, vec!["results/blob", "results/occurrences/*"]),
        );
        row(
            m,
            "lf_nav_outline",
            by_file.clone(),
            &[
                ("results/path", one(&file)),
                refs("results/ref"),
                ("results/symbols/*/name", one("needle")),
            ],
            (2, vec!["results/symbols/*"]),
        );

        let mut with_path = commits.to_vec();
        with_path.push(("results/path", one(&file)));
        row(
            m,
            "file_history",
            by_file.clone(),
            &with_path,
            (1, vec!["results/commits/*"]),
        );
        row(
            m,
            "line_history",
            lines,
            &with_path,
            (1, vec!["results/commits/*"]),
        );
        row(
            m,
            "blame",
            by_file.clone(),
            &[
                ("results/path", one(&file)),
                refs("results/ref"),
                ("results/commits/*/subject", titles()),
                ("results/commits/*/author/name", authors()),
            ],
            (1, vec!["results/lines/*"]),
        );
    }
    // The head, the author, the title between two empty lines.
    row(
        m,
        "read_commit",
        json!({"repo": REPO, "commit": f.tip, "k": 1_000}),
        &[
            ("results/changes/*/path", both),
            ("results/author/name", one(&n.author)),
            ("results/message", one(&n.title)),
        ],
        (5, vec!["results/changes/*"]),
    );

    let (dep, lib) = (
        json!({"coordinate": "npm:dep"}),
        json!({"coordinate": "npm:lib"}),
    );
    let repo = json!({"repo": REPO});
    let (made, used) = (cites(REPO, &npm, "#L1"), cites(USER, &npm, "#L1"));
    let rows = "results/results/*";
    let declared = |c: &Vec<String>| ("results/results/*/declared/*/cite", c.clone());
    let modules = |at| (at, npm.clone());
    // What two of the arms add to three of the tools, in lines.
    let (swept, asked) = (
        "results/text_candidates/rows/*",
        "results/follow_up/calls/*",
    );
    for (core, more, added) in [
        (&f.full, 0, ""),
        (&f.union, 2, swept),
        (&f.followup, 1, asked),
    ] {
        let lines = |fixed: usize| (fixed + more, vec![rows, added]);
        row(
            core,
            "lf_deps_dependents",
            lib.clone(),
            &[declared(&used)],
            lines(1),
        );
        row(
            core,
            "lf_deps_dependents",
            dep.clone(),
            &[declared(&made)],
            lines(1),
        );
        let resolved = [
            modules("results/results/*/module"),
            ("results/results/*/ref", all(MAIN)),
            ("results/results/*/build/cite", made.clone()),
        ];
        row(
            core,
            "lf_deps_resolved_versions",
            json!({"coordinate": "npm:dep", "refs": [MAIN]}),
            &resolved,
            lines(2),
        );
        let hop = ("results/results/*/path/*/cite", used[..1].to_vec());
        let mut names = vec![hop];
        if added == swept {
            // The files the graph does not cite: all but the hop's.
            let js = cites(USER, &n.paths("g.js"), "#L1");
            let rest = sorted(js.iter().chain(&used[1..]).cloned());
            names.push(("results/text_candidates/rows/*/first_evidence", rest));
        }
        // The hop has a line of its own.
        let (fixed, mut at) = lines(1);
        at.push("results/results/*/path/*");
        row(core, "lf_deps_impact", repo.clone(), &names, (fixed, at));
    }
    let c = &f.full;
    // Of the files that publish it, the one with the shortest path.
    let short = npm.iter().min_by_key(|p| (p.len(), *p)).unwrap();
    let short = vec![short.clone()];
    row(
        c,
        "lf_deps_dependencies",
        repo.clone(),
        &[declared(&made), modules("results/results/*/module")],
        (1, vec![rows]),
    );
    row(
        c,
        "lf_deps_publishes",
        repo.clone(),
        &[
            ("results/results/*/cite", made.clone()),
            modules("results/results/*/module"),
        ],
        (1, vec![rows]),
    );
    row(
        c,
        "lf_deps_resolve",
        lib,
        &[
            ("results/candidates/*/cite", cites(REPO, &short, "#L1")),
            ("results/candidates/*/manifest_path", short),
        ],
        (1, vec!["results/candidates/*"]),
    );
    // Each module has one fact, and a line over it.
    row(
        c,
        "lf_deps_build_facts",
        repo,
        &[
            modules("results/results/*/module"),
            ("results/results/*/build/chain/*/cite", made),
        ],
        (1, vec![rows, rows]),
    );
    for dir in asked_dirs {
        let module = one(&format!("{dir}/package.json"));
        row(
            c,
            "lf_deps_build_facts",
            json!({"repo": REPO, "ref": MAIN, "module": module[0]}),
            &[
                refs("results/ref"),
                ("results/results/*/module", module.clone()),
                (
                    "results/results/*/build/chain/*/cite",
                    cites(REPO, &module, "#L1"),
                ),
            ],
            (1, vec![rows, rows]),
        );
    }
    let first = &cites(REPO, &go, "#L3")[0];
    row(
        c,
        "verify_claims",
        json!({"claims": [claim]}),
        &[("results/*/evidence/*", one(first)), refs("results/*/ref")],
        (0, vec!["results/*"]),
    );
    let hit = format!("{first}: func needle() int {{ return 2 }}");
    row(
        c,
        "search_sets",
        json!({"terms": {"A": {"query": "needle"}}, "expr": "A"}),
        &[
            ("results/matched/*/terms/*/first", vec![hit]),
            refs("results/matched/*/refs/*"),
        ],
        (1, vec!["results/matched/*"]),
    );
    t
}

/// The lines of the facts under the rows of `env`.
fn facts(env: &Value) -> usize {
    let set = |k: &str| usize::from(!env[k].is_null());
    let cursor =
        env["cursor"].is_string() || at(env, "results/cursor").iter().any(|c| c.is_string());
    1 + usize::from(cursor)
        + usize::from(env["complete"] == false)
        + usize::from(env["index_lag_s"].as_u64() > Some(0))
        + set("history")
        + set("before")
        + set("skipped_hint")
        + set("query_note")
        + env["skipped"].as_array().unwrap().len()
}

/// Is `line` the directory `path`, each character as it is or as `U+XXXX`?
fn shows(line: &str, path: &str) -> bool {
    let rest = path.chars().try_fold(line, |line, c| {
        line.strip_prefix(c)
            .or_else(|| line.strip_prefix(&format!("U+{:04X}", c as u32)))
    });
    rest == Some("/")
}

/// Call `r` and check the structured content and both texts.
fn check(r: &Row) {
    let what = format!("{} {}", r.tool, r.args);
    let ToolOutput {
        structured: v,
        text,
        ..
    } = output(r.core, r.tool, &r.args);
    for (place, want) in &r.names {
        let got = at(&v, place)
            .into_iter()
            .map(|s| s.as_str().unwrap().to_owned());
        assert_eq!(&sorted(got), want, "{what}: {place}");
    }
    assert!(
        !v.to_string().contains("U+"),
        "{what}: a name is written out in {v}"
    );

    let mut args = r.args.clone();
    args["response_format"] = json!("detailed");
    let detailed = output(r.core, r.tool, &args);
    let shown: Value = serde_json::from_str(&detailed.text).unwrap();
    assert_eq!(shown, detailed.structured, "{what}: the detailed text");
    assert!(!detailed.text.contains("U+"), "{what}: the detailed text");

    let shown: Vec<&str> = text.split('\n').collect();
    let rows: usize = r.lines.1.iter().map(|place| at(&v, place).len()).sum();
    if r.tool == "explain_query" {
        let json = shown[..shown.len() - facts(&v)].join("\n");
        let json: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(json, v["results"], "{what}: the concise text");
    } else {
        let lines = r.lines.0 + rows + facts(&v);
        assert_eq!(shown.len(), lines, "{what}:\n{text}");
    }
    if r.tool == "list_tree" {
        // By the bytes of the path; every entry here is a directory.
        let paths = at(&v, "results/entries/*/path");
        let paths: Vec<&str> = paths.iter().map(|p| p.as_str().unwrap()).collect();
        assert!(paths.is_sorted(), "{what}: the order of {paths:?}");
        for (line, path) in shown[1..].iter().zip(paths) {
            assert!(shows(line, path), "{what}: {path:?} as {line:?}");
        }
    }
    let raw =
        |c: char| c.is_control() && !"\n\t".contains(c) || "\u{2028}\u{2029}\u{202e}".contains(c);
    assert!(!text.contains(raw), "{what}: a raw character in {text:?}");
    // One line reads as the snapshot, also to who does not see these.
    let seen = text.replace(UNSEEN, "");
    let ours = seen.lines().filter(|l| l.starts_with("snapshot: ")).count();
    assert_eq!(ours, 1, "{what}:\n{text:?}");
}

/// Every tool that some server serves, whatever its arm and settings.
fn every_tool(deps: &DepsDb) -> BTreeSet<&'static str> {
    let arms = ARMS.into_iter().flat_map(|a| {
        let deps = a.has_deps().then(|| deps.clone());
        everything(Toolset::new(a, deps).unwrap()).names()
    });
    arms.chain(UI_TOOLS).chain(UI_HISTORY_TOOLS).collect()
}

#[test]
fn names_are_exact_in_every_tool() {
    let f = by_hand().serve();
    let rows = table(&f);
    let tested: BTreeSet<&str> = rows.iter().map(|r| r.tool).collect();
    let served = every_tool(f.full.toolset().deps().unwrap());
    assert_eq!(
        tested, served,
        "a tool without a row in the table, or a row without a tool"
    );
    rows.iter().for_each(check);
}

/// A directory that a commit can hold, of parts that break or begin a line.
fn random_dir(rng: &mut ChaCha8Rng) -> Option<String> {
    let mut d = String::new();
    for _ in 0..rng.random_range(1..6) {
        d.push_str(PARTS.choose(rng).unwrap());
    }
    let mut chars: Vec<char> = d.chars().collect();
    for _ in 0..rng.random_range(0..3) {
        chars.insert(rng.random_range(0..=chars.len()), *ODD.choose(rng).unwrap());
    }
    let d: String = chars.into_iter().collect();
    let named = d.split('/').all(|c| !matches!(c, "" | "." | ".."));
    named.then_some(d)
}

/// `count` directories, two that can be asked for among them, and a title
/// and an author of the same parts.
fn random_names(rng: &mut ChaCha8Rng, count: usize) -> Names {
    let mut dirs = BTreeSet::from(["ask: \u{200d}me", "a\u{feff}sk: me"].map(String::from));
    while dirs.len() < count {
        dirs.extend(random_dir(rng));
    }
    let mut line = || loop {
        let one = random_dir(rng).map(|d| format!("<{d}>").replace(['\n', '\r', '<', '>'], ""));
        if let Some(d) = one {
            return format!("a{d}z");
        }
    };
    Names {
        author: line(),
        title: line(),
        dirs: dirs.into_iter().collect(),
    }
}

/// Random names, with characters that are not shown anywhere in them.
#[test]
fn random_names_are_exact_in_every_tool() {
    const BATCHES: u64 = 8;
    std::thread::scope(|s| {
        for first in 0..4 {
            s.spawn(move || {
                for batch in (first..BATCHES).step_by(4) {
                    println!("batch {batch}");
                    let mut rng = ChaCha8Rng::seed_from_u64(batch);
                    let f = random_names(&mut rng, 25).serve();
                    table(&f).iter().for_each(check);
                }
            });
        }
    });
}
