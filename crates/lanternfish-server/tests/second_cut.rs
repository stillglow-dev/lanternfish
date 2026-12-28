//! An answer cut for more than one reason names every cut:
//! `truncation_reason.kind` the first, `truncation_reason.also` the others.
//! One corpus, every tool that can have `also`.
//!
//! - **Generated questions.** Random questions under random small limits,
//!   each compared with the same question with some or all of the limits
//!   lifted: what a limit took away is named in the structured answer, and
//!   `complete` is false. Where the answer pages, the pages together hold
//!   what the answer without a page limit holds.
//!   `LANTERNFISH_SECOND_CUT_CASES` sets the number of questions (default
//!   44; 1000 for a longer run), `LANTERNFISH_FUZZ_SEED` the seed. A tool
//!   that was not cut twice by then is asked on until it was.
//! - **Single cuts and arms.** Small direct tests of what random questions
//!   seldom or never meet: a budget page that the caps end, a commit page
//!   that is refused, claims cut by both limits, the depth of a dependency
//!   walk, and the frozen arms.
//! - **A full commit-search page.** Naming the cuts takes no row from a page
//!   that is full to the byte.
//! - **A text that is too long.** What the text leaves out, the structured
//!   answer keeps, over MCP and over `/v1/tools`.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/fixture_dir.rs"]
mod fixture_dirs;
#[path = "support/fuzz.rs"]
mod fuzz;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};

use corpus::{RepoSpec, build_graph, build_index, make_corpus};
use lanternfish_core::git::hardened_git;
use lanternfish_core::{HashAlgo, RefEntry, RepoEntry};
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::diff::{MirrorDiff, RevisionDiff, TreeDiff};
use lanternfish_server::history::HistoryConfig;
use lanternfish_server::http::{HttpConfig, router};
use lanternfish_server::principal::{Principal, StaticTokens, token_hash_hex};
use lanternfish_server::snapshot::{IndexSnapshot, RepoInfo, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{ARMS, Arm, Toolset};
use lanternfish_server::visibility::AllVisible;
use rand::{Rng, SeedableRng};
use serde_json::{Value, json};

// ------------------------------------------------------------ the corpus

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// Files that all hold `needle`, the snippet `shared line` and the symbol
/// `parseConfig`; `tag` makes them differ from one branch to the next.
fn code(n: usize, tag: &str) -> Vec<(&'static str, String)> {
    (0..n)
        .map(|i| {
            let more = format!("let x = needle({i}); // {tag}\n").repeat(i % 4 + 1);
            (
                leak(format!("src/f{i:02}.go")),
                format!("shared line\nfunc parseConfig() {{}}\n{more}"),
            )
        })
        .collect()
}

fn specs() -> Vec<RepoSpec> {
    // 200 dependents of `npm:bulk-dep`, more than one answer holds, and 400
    // files whose names alone fill a text.
    let mut bulk: Vec<(&'static str, String)> = (0..200)
        .map(|i| {
            let deps = r#""dependencies": {"bulk-dep": "^1.0.0"}"#;
            (
                leak(format!("mods/m{i:03}/package.json")),
                format!(r#"{{"name": "bulk-m{i:03}", "version": "1.0.0", {deps}}}"#),
            )
        })
        .collect();
    let long = "w".repeat(100);
    bulk.extend((0..400).map(|i| {
        (
            leak(format!("wide/{long}{i:03}.txt")),
            format!("wide line\nfunc wideSymbol() {{}} // {i}\n"),
        )
    }));
    // One name of each length: a pattern that takes one of them sets the
    // length of a text to the byte.
    bulk.extend((1..=200).map(|i| (leak(format!("fine/{}", "z".repeat(i))), "fine\n".into())));
    vec![
        (
            "h/app",
            "main",
            vec![("main", code(9, "app")), ("next", code(12, "next"))],
        ),
        ("h/lib", "main", vec![("main", code(5, "lib"))]),
        (
            "h/tool",
            "main",
            vec![("main", code(3, "tool")), ("dev", code(4, "dev"))],
        ),
        (
            "h/bulk",
            "main",
            // `none` is `main` with every file but one removed.
            vec![("main", bulk), ("none", vec![("a", "a\n".into())])],
        ),
        ("h/empty", "main", vec![("main", vec![("a", "a\n".into())])]),
        // `h/top` is two steps from `h/base`, the others are one.
        ("h/base", "main", package("cut-base", None)),
        ("h/mid1", "main", package("cut-mid1", Some("cut-base"))),
        ("h/mid2", "main", package("cut-mid2", Some("cut-base"))),
        ("h/top", "main", package("cut-top", Some("cut-mid1"))),
    ]
}

/// One npm package on `main`, with at most one dependency.
fn package(name: &str, dep: Option<&str>) -> Vec<(&'static str, Vec<(&'static str, String)>)> {
    let mut p = json!({"name": name, "version": "1.0.0"});
    if let Some(d) = dep {
        p["dependencies"] = json!({d: "^1.0.0"});
    }
    vec![("main", vec![("package.json", p.to_string())])]
}

/// A bare mirror of `n` commits on `main`, each changing one line of `a.txt`
/// and some other files. With `long`, every fifth message is longer than the
/// others, and the last is too long for one `read_commit`. `tags` tags name the
/// last commit.
fn history_repo(root: &Path, id: &str, n: usize, long: bool, tags: usize) -> RepoEntry {
    let mirror = root.join(format!("{}.git", id.replace('/', "_")));
    let init = hardened_git()
        .args(["init", "--bare", "-q"])
        .arg(&mirror)
        .status()
        .unwrap();
    assert!(init.success());
    let mut lines: Vec<String> = (0..12).map(|i| format!("line {i}")).collect();
    let mut s = String::new();
    for c in 0..n {
        let at = 1_700_000_000 + c * 60 + id.len();
        let message = match c {
            _ if long && c + 1 == n => "long message\n\n".to_string() + &"m".repeat(70 << 10),
            _ if long && c % 5 == 3 => format!("commit {c}\n\n{}", "body ".repeat(600)),
            _ => format!("commit {c}: a subject long enough for a hundred to fill a text"),
        };
        s.push_str(&format!(
            "commit refs/heads/main\ncommitter A <a@example.test> {at} +0000\ndata {}\n{message}\n",
            message.len()
        ));
        lines[c % 12] = format!("line {} of commit {c}", c % 12);
        let mut file = |path: &str, body: &str| {
            s.push_str(&format!(
                "M 100644 inline {path}\ndata {}\n{body}\n",
                body.len()
            ));
        };
        file("a.txt", &(lines.join("\n") + "\n"));
        for f in 0..c % 7 {
            file(
                &format!("d/f{f}.txt"),
                &format!("commit {c}\n").repeat(f + 1),
            );
        }
    }
    let git = |args: &[&str], input: &str| {
        let mut p = hardened_git()
            .arg("--git-dir")
            .arg(&mirror)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        p.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = p.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&["fast-import", "--quiet"], &s);
    let name = "refs/heads/main".to_string();
    let commit = git(&["rev-parse", &name], "");
    let root_tree = git(&["rev-parse", "refs/heads/main^{tree}"], "");
    let mut names = vec![name.clone()];
    names.extend((0..tags).map(|i| format!("refs/tags/{}{i:03}", "t".repeat(60))));
    let new: String = names[1..]
        .iter()
        .map(|n| format!("create {n} {commit}\n"))
        .collect();
    git(&["update-ref", "--stdin"], &new);
    RepoEntry {
        repo_id: id.into(),
        host: "h".into(),
        clone_url: String::new(),
        hash_algo: HashAlgo::Sha1,
        default_branch: name,
        refs: names
            .into_iter()
            .map(|name| RefEntry {
                commit: commit.clone(),
                root_tree: root_tree.clone(),
                name,
            })
            .collect(),
        mirror_path: mirror,
    }
}

const LONG_HISTORY: usize = 31;
const SHORT_HISTORY: usize = 9;
/// Enough commits to fill a text.
const FULL_HISTORY: usize = 130;

struct Fx {
    _dir: tempfile::TempDir,
    snap: Arc<dyn IndexSnapshot>,
    graph: PathBuf,
    /// The commits of `h/hist`, first to last.
    commits: Vec<String>,
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let root = dir.path().join("mirrors");
        let mut m = make_corpus(&root, "secondcut", specs());
        m.repos
            .push(history_repo(&root, "h/hist", LONG_HISTORY, true, 0));
        m.repos
            .push(history_repo(&root, "h/hist2", SHORT_HISTORY, false, 0));
        m.repos
            .push(history_repo(&root, "h/long", FULL_HISTORY, true, 200));
        m.repos.sort_by(|a, b| a.repo_id.cmp(&b.repo_id));
        m.validate().unwrap();
        let hist = m.repos.iter().find(|r| r.repo_id == "h/hist").unwrap();
        let log = hardened_git()
            .arg("--git-dir")
            .arg(&hist.mirror_path)
            .args(["rev-list", "--reverse", "refs/heads/main"])
            .output()
            .unwrap();
        let commits = String::from_utf8(log.stdout).unwrap();
        Fx {
            snap: build_index(&m, &dir.path().join("idx")),
            graph: build_graph(&m, &dir.path().join("graph.db")),
            commits: commits.lines().map(str::to_string).collect(),
            _dir: dir,
        }
    })
}

/// The mirrors' diffs, each marked as cut at the entry limit (a budget
/// shortfall): with the entries the mirror gave, or with none, so that
/// `line_history` cannot check a commit's change.
#[derive(Debug, Default)]
struct CutDiff {
    mirror: MirrorDiff,
    empty: bool,
}

impl RevisionDiff for CutDiff {
    fn diff(&self, repo: &RepoInfo, base: &str, head: &str) -> anyhow::Result<Arc<TreeDiff>> {
        let mut entries = self.mirror.diff(repo, base, head)?.entries.clone();
        if self.empty {
            entries.clear();
        }
        Ok(Arc::new(TreeDiff {
            entries,
            truncated: true,
            stopped_early: false,
        }))
    }
    fn commit_tree(&self, repo: &RepoInfo, commit: &str) -> anyhow::Result<String> {
        self.mirror.commit_tree(repo, commit)
    }
    fn blob_sizes(&self, repo: &RepoInfo, oids: &[&str]) -> anyhow::Result<Vec<Option<u64>>> {
        self.mirror.blob_sizes(repo, oids)
    }
    fn read_blobs(&self, repo: &RepoInfo, oids: &[&str]) -> anyhow::Result<Vec<Option<Vec<u8>>>> {
        self.mirror.read_blobs(repo, oids)
    }
}

// ------------------------------------------------------------- questions

/// What bounds one answer. `None`: that limit is lifted.
#[derive(Debug, Clone, Copy, Default)]
struct Limits {
    /// The caller's row limit.
    k: Option<u64>,
    /// `per_repo_limit`.
    per_repo: Option<u64>,
    /// The response size in bytes.
    bytes: Option<usize>,
    /// The tool's work budget (see [`core`]).
    budget: Option<u64>,
}

#[derive(Debug, Clone)]
struct Question {
    tool: &'static str,
    /// A commit search is a `search_code` call too.
    commits: bool,
    arm: Arm,
    args: Value,
}

impl Question {
    fn new(tool: &'static str, arm: Arm, args: Value) -> Self {
        Question {
            tool,
            commits: false,
            arm,
            args,
        }
    }

    /// The arguments under `l`.
    fn under(&self, l: &Limits) -> Value {
        let mut a = self.args.clone();
        if self.tool == "verify_claims" {
            return a;
        }
        let (name, most) = match self.tool {
            "lf_nav_references" | "lf_deps_dependents" => ("limit", 200),
            "search_sets" => ("limit", 500),
            "line_history" => ("k", 100),
            "search_code" if self.commits => ("k", 200),
            _ => ("k", 1000),
        };
        a[name] = json!(l.k.unwrap_or(most));
        if let Some(n) = l.per_repo {
            a["per_repo_limit"] = json!(n);
        }
        a
    }

    /// The rows of an answer, in order.
    fn rows(&self, e: &Value) -> Vec<Value> {
        let r = &e["results"];
        let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
        match self.tool {
            "search_code" if self.commits => list(r),
            // A row's lines are not its place in the answer.
            "search_code" => list(r).iter().map(name_of).collect(),
            "glob" => list(r),
            "where_else" => list(&r["occurrences"]),
            "compare_revisions" | "read_commit" => list(&r["changes"]),
            "line_history" => list(&r["commits"]),
            "lf_nav_references" | "lf_deps_dependents" => list(&r["results"]),
            "search_sets" => ["matched", "unknown"]
                .iter()
                .flat_map(|k| list(&r[*k]).into_iter().map(move |row| json!([k, row])))
                .collect(),
            t => panic!("{t} has no rows here"),
        }
    }
}

fn name_of(row: &Value) -> Value {
    json!([row["repo"], row["ref"], row["path"]])
}

/// The budget that cuts every diff at its entry limit.
const CUT_DIFF: u64 = 0;

/// A server whose limits are `l`. The budget is what stops the tool's work:
/// verified bytes, classified occurrences (navigation), git's output bytes
/// (commit search) or the size of a diff ([`CUT_DIFF`]).
fn core(q: &Question, l: &Limits) -> Core {
    let mut budgets = Budgets::default();
    let mut history = HistoryConfig::default();
    let mut diff: Option<Arc<dyn RevisionDiff>> = None;
    if let Some(n) = l.bytes {
        budgets.response_bytes = n;
    }
    if let Some(n) = l.budget {
        match q.tool {
            "lf_nav_references" => budgets.nav_occurrences = n,
            "line_history" | "compare_revisions" | "read_commit" if n == CUT_DIFF => {
                diff = Some(Arc::new(CutDiff {
                    empty: q.tool == "line_history",
                    ..CutDiff::default()
                }));
            }
            _ if q.commits => history.max_output_bytes = n,
            _ => {
                budgets.verify_bytes_batch = n;
                budgets.verify_bytes_interactive = n;
            }
        }
    }
    core_with(q, budgets, history, diff)
}

/// A server for `q` with just these limits.
fn core_with(
    q: &Question,
    budgets: Budgets,
    history: HistoryConfig,
    diff: Option<Arc<dyn RevisionDiff>>,
) -> Core {
    let toolset = if q.arm == Arm::Default {
        let t = Toolset::default().with_nav(true).unwrap();
        t.with_history(true).unwrap()
    } else {
        let deps = q.arm.has_deps().then(|| DepsDb::open(&fx().graph).unwrap());
        Toolset::new(q.arm, deps).unwrap()
    };
    Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        Arc::new(AllVisible::new(ManualClock::fixed().now())),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset,
            budgets: budgets.without_wall_time(),
            history,
            diff,
            ..Default::default()
        },
    )
}

fn call(core: &Core, tool: &str, args: &Value) -> tools::ToolOutput {
    let who = Principal::user("alice");
    tools::call(core, &who, tool, args, CancelToken::new())
        .unwrap_or_else(|e| panic!("{tool} {args}: {}", e.to_json()))
}

fn ask(q: &Question, l: &Limits) -> Value {
    call(&core(q, l), q.tool, &q.under(l)).structured
}

/// Every cut an answer names, `kind` and `also`. `also` is absent or holds
/// each other cut once.
fn named(e: &Value) -> BTreeSet<String> {
    let t = &e["truncation_reason"];
    let mut out = BTreeSet::new();
    let also = t.get("also").map(|a| a.as_array().unwrap().clone());
    assert!(also.as_ref().is_none_or(|a| !a.is_empty()), "{t}");
    for c in std::iter::once(t["kind"].clone()).chain(also.into_iter().flatten()) {
        if let Some(c) = c.as_str() {
            assert!(out.insert(c.to_string()), "{c} twice: {t}");
        }
    }
    out
}

fn cursor(e: &Value) -> Option<&str> {
    let c = [&e["cursor"], &e["results"]["cursor"]];
    c.into_iter().find_map(Value::as_str)
}

fn has_skip(e: &Value, reason: &str) -> bool {
    let s = e["skipped"].as_array().unwrap();
    s.iter().any(|s| s["reason"] == reason)
}

// ------------------------------------------------- generated questions

type Rand = fuzz::Rand;

fn pick<T: Clone>(rng: &mut Rand, of: &[T]) -> T {
    of[rng.random_range(0..of.len())].clone()
}

/// The tools the generated test asks, in turn.
const ASKED: [&str; 11] = [
    "search_code",
    "commit search",
    "line_history",
    "compare_revisions",
    "read_commit",
    "where_else",
    "glob",
    "verify_claims",
    "search_sets",
    "lf_nav_references",
    "lf_deps_dependents",
];

fn question(rng: &mut Rand, tool: &str) -> (Question, Limits) {
    let live = Arm::Default;
    let refs = pick(rng, &[json!(["refs/heads/*"]), json!(["refs/heads/main"])]);
    let patch = rng.random_range(0..3) > 0;
    let q = match tool {
        "search_code" => {
            let mut a = json!({"query": pick(rng, &["needle", "shared line", "parseConfig"]),
                "order": pick(rng, &["canonical", "rank"]),
                "mode": pick(rng, &["files", "matches"]), "refs": refs});
            // `search` answers without a cursor: every cut is final there.
            let arm = pick(rng, &[Arm::Default, Arm::Default, Arm::Search]);
            if arm != Arm::Default {
                a.as_object_mut().unwrap().remove("order");
            }
            Question::new("search_code", arm, a)
        }
        "commit search" => {
            let query = pick(rng, &["type:commit repo:hist", "type:commit repo:hist2"]);
            let a = json!({"query": query, "syntax": "zoekt"});
            Question {
                commits: true,
                ..Question::new("search_code", live, a)
            }
        }
        "line_history" => {
            let start = rng.random_range(1..6);
            let end = rng.random_range(start..13);
            let a =
                json!({"repo": "h/hist", "path": "a.txt", "start_line": start, "end_line": end});
            Question::new("line_history", live, a)
        }
        "compare_revisions" => {
            let (base, head) = pick(rng, &[("main", "next"), ("next", "main")]);
            let a = json!({"repo": "h/app", "base": base, "head": head, "patch": patch});
            Question::new("compare_revisions", live, a)
        }
        "read_commit" => {
            // The last commit's message is cut whatever the limits.
            let c = pick(rng, &[5, 6, 12, 13, 20, LONG_HISTORY - 1, LONG_HISTORY - 1]);
            let a = json!({"repo": "h/hist", "commit": fx().commits[c], "patch": patch});
            Question::new("read_commit", live, a)
        }
        "where_else" => {
            let target = pick(
                rng,
                &[
                    json!({"snippet": "shared line"}),
                    json!({"snippet": "func parseConfig() {}"}),
                    json!({"file": {"repo": "h/app", "path": "src/f00.go"}}),
                ],
            );
            Question::new("where_else", live, json!({"target": target}))
        }
        "glob" => {
            let pattern = pick(rng, &["src/**", "**/*0*.go", "{src/f0*,a}"]);
            Question::new("glob", live, json!({"pattern": pattern, "refs": refs}))
        }
        "search_sets" => {
            let within = pick(rng, &["ref", "file"]);
            let expr = match within {
                "ref" => pick(rng, &["A", "NOT A", "A AND B", "NOT B"]),
                _ => pick(rng, &["A", "A AND B", "A AND NOT B"]),
            };
            let mut terms = json!({"A": {"query": "needle"}, "B": {"query": "shared line"}});
            terms
                .as_object_mut()
                .unwrap()
                .retain(|t, _| expr.contains(t.as_str()));
            let a = json!({"terms": terms,
                "expr": expr, "within": within, "refs": refs,
                "scope": {"path": "src/**"}});
            Question::new("search_sets", Arm::Full, a)
        }
        "lf_nav_references" => {
            let a = json!({"symbol": "parseConfig", "refs": refs});
            Question::new("lf_nav_references", live, a)
        }
        t => panic!("{t}"),
    };
    let some = |rng: &mut Rand| rng.random_range(0..4) > 0;
    let l = Limits {
        k: some(rng).then(|| rng.random_range(1..9)),
        per_repo: (q.tool == "search_code" && !q.commits && some(rng))
            .then(|| rng.random_range(1..5)),
        bytes: some(rng).then(|| {
            // An empty commit page alone takes about 1,500 bytes.
            let least = if q.commits { 1800 } else { 200 };
            least + rng.random_range(0..3000)
        }),
        budget: (q.tool != "glob" && some(rng)).then(|| match q.tool {
            "lf_nav_references" => rng.random_range(1..20),
            "line_history" => CUT_DIFF,
            "compare_revisions" | "read_commit" if rng.random_range(0..3) == 0 => CUT_DIFF,
            // Less than the newest commit's message, more than a listing.
            _ if q.commits && rng.random_range(0..2) == 0 => 60 << 10,
            _ if q.commits => rng.random_range(500..6000),
            _ => rng.random_range(1..2500),
        }),
    };
    (q, l)
}

/// A commit search that says its page does not fit the response size and
/// serves no row (`Refusal::ResponseBytes`): the entries for commits git
/// could not write out are only counted when the page is done.
fn refused(q: &Question, e: &Value) -> bool {
    let hint = e["truncation_reason"]["hint"].as_str().unwrap_or("");
    let refused = q.commits && hint.contains("exceed the response byte budget");
    if refused {
        assert_eq!(e["complete"], json!(false), "{e}");
        assert_eq!(e["truncation_reason"]["kind"], "budget", "{e}");
        assert!(has_skip(e, "budget") && q.rows(e).is_empty(), "{e}");
        assert!(cursor(e).is_none(), "{e}");
    }
    refused
}

/// The `budget` entries of `e` that `free`, the same question without the
/// budget, does not have. A commit-search page has one, without a count, for
/// each repository that its cursor continues: that is no budget's cut.
fn budget_skips<'a>(e: &'a Value, free: &Value) -> Vec<&'a Value> {
    let of = |e: &'a Value| -> Vec<&'a Value> {
        let s = e["skipped"].as_array().unwrap();
        s.iter().filter(|s| s["reason"] == "budget").collect()
    };
    let what = |s: &Value| json!([s["scope"], s["count"], s["suggested"]["hint"]]);
    let usual: Vec<Value> = free["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(what)
        .collect();
    let mut own = of(e);
    own.retain(|s| {
        let continued = e["history"].is_array()
            && cursor(e).is_some()
            && s["count"].is_null()
            && s["suggested"]["hint"] == "name repos or a before:/after: window to narrow";
        !continued && !usual.contains(&what(s))
    });
    own
}

/// What `skipped` says of a budget and of `per_repo_limit` is so, and the
/// answer names both cuts. `whole` are the rows without any limit, `free` is
/// the answer without the budget.
fn check_skips(q: &Question, l: &Limits, e: &Value, whole: &[Value], free: &Value, at: &str) {
    let names = named(e);
    // The rows of one repository, or of one ref of it.
    let rows_of = |scope: &Value| {
        let of =
            |r: &&Value| r[0] == scope["repo"] && (scope["ref"].is_null() || r[1] == scope["ref"]);
        whole.iter().filter(of).count() as u64
    };
    let skipped = e["skipped"].as_array().unwrap();
    for s in skipped.iter().filter(|s| s["reason"] == "repo_cap") {
        let most = l
            .per_repo
            .unwrap_or_else(|| panic!("no such limit: {at}\n{e}"));
        assert!(rows_of(&s["scope"]) > most, "{s} was not cut: {at}\n{e}");
    }
    assert_eq!(
        names.contains("repo_cap"),
        has_skip(e, "repo_cap"),
        "{at}\n{e}"
    );
    let own = budget_skips(e, free);
    // A patch that does not fit the page is left out as `budget` too, with
    // no work budget: one entry counts those rows.
    let mut patches = 0;
    if matches!(q.tool, "compare_revisions" | "read_commit") {
        let rows = q.rows(e);
        patches = rows.iter().filter(|r| r["reason"] == "budget").count() as u64;
        let counted: u64 = skipped
            .iter()
            .filter(|s| s["reason"] == "budget")
            .filter_map(|s| s["count"].as_u64())
            .sum();
        assert_eq!(counted, patches, "{at}\n{e}");
    }
    if own.is_empty() {
        return;
    }
    let cut = l.budget.is_some() || patches > 0;
    assert!(cut, "no budget was set: {at}\n{e}");
    assert!(names.contains("budget"), "{at}\n{e}");
    for s in own {
        if q.tool == "search_code" && !q.commits {
            // Every file of these repositories holds each query.
            let n = s["count"].as_u64().unwrap();
            assert!((1..=rows_of(&s["scope"])).contains(&n), "{s}: {at}\n{e}");
        }
    }
}

/// What the limits took from one answer, each found by lifting it, against
/// what the answer names. Returns the cuts it names.
fn check_rows(q: &Question, l: &Limits) -> BTreeSet<String> {
    let at = format!("{q:?} {l:?}");
    let e = ask(q, l);
    if refused(q, &e) {
        assert!(l.bytes.is_some() && l.budget.is_some(), "{at}\n{e}");
        return BTreeSet::from(["budget".to_string()]);
    }
    let names = named(&e);
    let got = q.rows(&e);
    // The caps act last, `k` before them, then `per_repo_limit`.
    let no_cap = Limits { bytes: None, ..*l };
    let no_k = Limits { k: None, ..no_cap };
    let uncapped = q.rows(&ask(q, &no_cap));
    let more_k = q.rows(&ask(q, &no_k));
    let free = ask(
        q,
        &Limits {
            budget: None,
            ..no_cap
        },
    );
    let no_budget = q.rows(&free);
    let whole = q.rows(&ask(q, &Limits::default()));
    let no_repo = q.rows(&ask(
        q,
        &Limits {
            per_repo: None,
            ..no_cap
        },
    ));

    // A row its own patch was left out of is still a row.
    let place = |rows: &[Value]| -> Vec<Value> {
        let path = |r: &Value| match q.tool {
            "compare_revisions" | "read_commit" => r["path"].clone(),
            _ => r.clone(),
        };
        rows.iter().map(path).collect()
    };
    let cap_cut = place(&got) != place(&uncapped);
    // A page that ended on the caps says nothing of what lies after its
    // cursor: the next page does.
    let page = if cap_cut && cursor(&e).is_some() {
        got.len()
    } else {
        usize::MAX
    };
    let differ = |a: &[Value], b: &[Value]| a.iter().take(page).ne(b.iter().take(page));
    // `limit` is one of the caps to these two: they have one page end.
    let k_name = match q.tool {
        "lf_nav_references" | "search_sets" => "cap",
        _ => "k_limit",
    };
    let mut due = BTreeSet::new();
    if cap_cut {
        due.insert("cap");
    }
    if differ(&uncapped, &more_k) {
        due.insert(k_name);
    }
    if differ(&uncapped, &no_budget) {
        due.insert("budget");
    }
    if differ(&uncapped, &no_repo) {
        due.insert("repo_cap");
    }
    if e["results"]["message_cut"] == json!(true) {
        due.insert("cap");
    }
    if matches!(q.tool, "compare_revisions" | "read_commit")
        && (l.budget == Some(CUT_DIFF) || got.iter().any(|r| r["reason"] == "budget"))
    {
        due.insert("budget");
    }
    for c in &due {
        assert!(names.contains(*c), "{c} is not named: {at}\n{e}");
    }
    for n in &names {
        let real = due.contains(n.as_str())
            // `k` and a budget can end a page at the same row.
            || (n == k_name && l.k == Some(got.len() as u64) && cursor(&e).is_some())
            // What a budget left unread may hold no row, and a cut
            // repository no row this page would show: `skipped` says which,
            // and `check_skips` that it is so.
            || (n == "budget" && !budget_skips(&e, &free).is_empty())
            || (n == "repo_cap" && has_skip(&e, "repo_cap"));
        assert!(real, "{n} is named and cut nothing: {at}\n{e}");
    }
    check_skips(q, l, &e, &whole, &free, &at);
    // Whatever the reason, a short answer is never `complete`.
    if got != whole || !due.is_empty() {
        assert_eq!(e["complete"], json!(false), "{at}\n{e}");
        assert!(!names.is_empty(), "{at}\n{e}");
    }
    // A budget leaves patches out of a page, never a change out of the chain.
    let all = match q.tool {
        "compare_revisions" | "read_commit" => place(&whole),
        _ => place(&more_k),
    };
    follow(q, l, &e, &place, &all, &at);
    names
}

/// The pages of `first`'s answer hold what the answer without a page limit
/// (`all`) holds, in order.
fn follow(
    q: &Question,
    l: &Limits,
    first: &Value,
    place: &dyn Fn(&[Value]) -> Vec<Value>,
    all: &[Value],
    at: &str,
) {
    if cursor(first).is_none() {
        return;
    }
    // Cursors live in the server that gave them.
    let c = core(q, l);
    let mut args = q.under(l);
    let mut got = Vec::new();
    for _ in 0..200 {
        let e = call(&c, q.tool, &args).structured;
        if refused(q, &e) {
            return;
        }
        got.extend(place(&q.rows(&e)));
        if let Some(cur) = cursor(&e) {
            assert_eq!(e["complete"], json!(false), "{at}\n{e}");
            assert!(!named(&e).is_empty(), "{at}\n{e}");
            args["cursor"] = json!(cur);
            continue;
        }
        let names = named(&e);
        assert!(
            !names.contains("k_limit"),
            "the last page has more rows and no cursor: {at}\n{e}"
        );
        if q.commits || q.tool == "line_history" {
            // The rows are commits; which of them a budget took is the
            // same on every page.
            let id = |v: &[Value]| -> Vec<Value> {
                v.iter().map(|r| json!([r["repo"], r["commit"]])).collect()
            };
            assert_eq!(id(&got), id(all), "{at}");
        } else {
            assert_eq!(got, all, "{at}");
        }
        return;
    }
    panic!("the pages never end: {at}");
}

/// `verify_claims` has no row limit and a fixed response size: long claim
/// ids fill it. Every claim is answered as without limits, or says which
/// limit left it open, and the answer names each such limit.
fn check_claims(rng: &mut Rand) -> BTreeSet<String> {
    let n = rng.random_range(1..7);
    let claims: Vec<Value> = (0..n)
        .map(|_| {
            let repo = pick(rng, &["h/app", "h/lib", "h/tool", "h/bulk"]);
            let query = pick(rng, &["needle", "no such text", "shared line", "fine"]);
            json!({"repo": repo, "kind": "contains", "subject": {"query": query}})
        })
        .collect();
    let format = pick(rng, &["concise", "detailed"]);
    let with_ids = |ids: &[String]| {
        let mut c = claims.clone();
        for (c, id) in c.iter_mut().zip(ids) {
            c["id"] = json!(id);
        }
        json!({"claims": c, "response_format": format})
    };
    let short: Vec<String> = (0..n).map(|i| i.to_string()).collect();
    let long: Vec<String> = (0..n)
        .map(|_| "i".repeat(pick(rng, &[1, 12_000, 33_000, 60_000])))
        .collect();
    let q = Question::new("verify_claims", Arm::Full, json!({}));
    let l = Limits {
        budget: (rng.random_range(0..4) > 0).then(|| rng.random_range(1..600)),
        ..Limits::default()
    };
    let ask = |l: &Limits, ids: &[String]| call(&core(&q, l), q.tool, &with_ids(ids)).structured;
    let codes = |e: &Value| -> Vec<Value> {
        let r = e["results"].as_array().unwrap();
        r.iter().map(|r| r["reason_code"].clone()).collect()
    };
    let e = ask(&l, &long);
    let (free, uncapped) = (ask(&Limits::default(), &short), ask(&l, &short));
    let at = format!("{claims:?} {l:?} {:?}", long.iter().map(String::len));
    let mut due = BTreeSet::new();
    if codes(&uncapped) != codes(&free) {
        due.insert("budget".to_string());
    }
    if codes(&e) != codes(&uncapped) {
        due.insert("cap".to_string());
    }
    for ((got, was), free) in codes(&e).iter().zip(codes(&uncapped)).zip(codes(&free)) {
        assert!(*got == was || got == "cap", "{at}: {got} {was}");
        assert!(was == free || was == "budget", "{at}: {was} {free}");
    }
    assert_eq!(named(&e), due, "{at}: {}", e["truncation_reason"]);
    assert_eq!(e["complete"], json!(due.is_empty()), "{at}");
    due
}

/// `lf_deps_dependents` has a fixed response size as well. Its `total`
/// counts the rows without limits.
fn check_deps(rng: &mut Rand) -> BTreeSet<String> {
    let q = Question::new(
        "lf_deps_dependents",
        Arm::Full,
        json!({"coordinate": "npm:bulk-dep", "response_format": pick(rng, &["concise", "detailed"])}),
    );
    let l = Limits {
        k: Some(rng.random_range(1..=200)),
        ..Limits::default()
    };
    let e = ask(&q, &l);
    let total = e["results"]["total"].as_u64().unwrap();
    assert_eq!(total, 200, "{e}");
    let shown = q.rows(&e).len() as u64;
    let most = l.k.unwrap().min(total);
    let mut due = BTreeSet::new();
    if most < total {
        due.insert("k_limit".to_string());
    }
    if shown < most {
        due.insert("cap".to_string());
    }
    assert_eq!(named(&e), due, "{q:?} {l:?} {}", e["truncation_reason"]);
    assert_eq!(e["complete"], json!(due.is_empty()), "{q:?} {l:?}");
    due
}

/// Random questions under random small limits: whatever was cut is named in
/// the structured answer, which is then not `complete`.
#[test]
fn whatever_was_cut_is_named() {
    let cases: usize = std::env::var("LANTERNFISH_SECOND_CUT_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(44);
    let seed = fuzz::seed();
    // Per tool: questions, answers with a cut, answers with more than one.
    let mut seen: BTreeMap<&str, [usize; 3]> = BTreeMap::new();
    let mut failed = Vec::new();
    // After `cases` questions, only the tools that were not cut twice yet.
    let most = cases + 100 * ASKED.len();
    for i in 0..most {
        let tool = ASKED[i % ASKED.len()];
        if i >= cases && seen.get(tool).is_some_and(|s| s[2] > 0) {
            continue;
        }
        let mut rng = Rand::seed_from_u64(seed ^ (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let run = std::panic::AssertUnwindSafe(|| match tool {
            "verify_claims" => check_claims(&mut rng),
            "lf_deps_dependents" => check_deps(&mut rng),
            _ => {
                let (q, l) = question(&mut rng, tool);
                check_rows(&q, &l)
            }
        });
        let Ok(cuts) = std::panic::catch_unwind(run) else {
            // The panic's own message is printed already. The other cases
            // run on: one failure hides no other.
            eprintln!("second_cut: seed={seed} case={i} tool={tool}");
            failed.push(i);
            continue;
        };
        let s = seen.entry(tool).or_default();
        s[0] += 1;
        s[1] += usize::from(!cuts.is_empty());
        s[2] += usize::from(cuts.len() > 1);
    }
    eprintln!("tool: [questions, cut, cut more than once]: {seen:#?}");
    assert!(failed.is_empty(), "seed {seed}, cases {failed:?}");
    for tool in ASKED {
        let s = seen.get(tool).copied().unwrap_or_default();
        assert!(s[1] > 0, "{tool} was never cut: {s:?}");
        assert!(s[2] > 0, "{tool} was never cut for two reasons: {s:?}");
    }
}

// ----------------------------------------------------------- single cuts

/// A page that a budget cuts and the response caps end, with a cursor. `k`
/// is less than the rows the budget found, but it keeps none of them from
/// the caller: the cursor goes through them all, those after `k` too. So the
/// page names the caps and not `k`. A page that `k` ends names `k`.
#[test]
fn a_budget_page_that_the_caps_end_does_not_name_k() {
    let q = Question::new(
        "search_code",
        Arm::Default,
        json!({"query": "needle", "order": "rank", "mode": "matches", "refs": ["refs/heads/*"]}),
    );
    let l = Limits {
        k: Some(8),
        bytes: Some(893),
        budget: Some(1503),
        ..Limits::default()
    };
    let found = q.rows(&ask(
        &q,
        &Limits {
            k: None,
            bytes: None,
            ..l
        },
    ));
    assert_eq!(found.len(), 15, "more than k: {found:?}");
    // `k` alone, on a first page: no cursor, so `k` did keep rows.
    let k_only = ask(&q, &Limits { bytes: None, ..l });
    assert_eq!(q.rows(&k_only), found[..8]);
    assert_eq!(k_only["truncation_reason"]["also"], json!(["k_limit"]));
    assert!(cursor(&k_only).is_none(), "{k_only}");

    let c = core(&q, &l);
    let mut args = q.under(&l);
    let mut got = Vec::new();
    let mut also = Vec::new();
    loop {
        let e = call(&c, q.tool, &args).structured;
        assert_eq!(e["truncation_reason"]["kind"], "budget", "{e}");
        assert_eq!(e["complete"], json!(false), "{e}");
        got.extend(q.rows(&e));
        also.push(e["truncation_reason"]["also"].clone());
        match cursor(&e) {
            Some(cur) => args["cursor"] = json!(cur),
            None => break,
        }
        // The caps end every page but one, which `k` ends.
        args["k"] = json!(if also.len() == 2 { 1 } else { 8 });
    }
    assert_eq!(got, found, "every row found is on a page");
    let cap = json!(["cap"]);
    let last = also.pop();
    assert_eq!(
        last,
        Some(Value::Null),
        "the last page is cut by the budget alone"
    );
    assert_eq!(also.remove(2), json!(["k_limit"]));
    assert!(also.len() > 2 && also.iter().all(|a| *a == cap), "{also:?}");
}

/// A page that the listing budget stopped has no cursor, so whatever `k` kept
/// from it the caller does not get: a page that `k` and the caps cut as well
/// names all three.
#[test]
fn a_page_without_a_cursor_names_k_beside_the_caps() {
    let q = Question::new(
        "search_code",
        Arm::Default,
        json!({"query": "needle", "scope": {"path": "src/**"}}),
    );
    let mut cut_by_all = 0;
    for listing in [1, 5, 12] {
        let ask = |l: &Limits| {
            let budgets = Budgets {
                listing_entries: listing,
                response_bytes: l.bytes.unwrap_or(Budgets::default().response_bytes),
                ..Budgets::default()
            };
            let c = core_with(&q, budgets, HistoryConfig::default(), None);
            call(&c, q.tool, &q.under(l)).structured
        };
        let found = q.rows(&ask(&Limits::default()));
        assert!(found.len() > 8, "more than any k: {found:?}");
        for k in 1..=8 {
            for bytes in (300..=1000).step_by(50) {
                let l = Limits {
                    k: Some(k),
                    bytes: Some(bytes),
                    ..Limits::default()
                };
                let e = ask(&l);
                let at = format!("listing_entries {listing}, {l:?}\n{e}");
                let rows = q.rows(&e);
                assert_eq!(rows, found[..rows.len()], "{at}");
                assert_eq!(e["truncation_reason"]["kind"], "budget", "{at}");
                assert_eq!(e["complete"], json!(false), "{at}");
                assert!(cursor(&e).is_none(), "{at}");
                let also = if rows.len() < k as usize {
                    cut_by_all += 1;
                    json!(["k_limit", "cap"])
                } else {
                    json!(["k_limit"])
                };
                assert_eq!(e["truncation_reason"]["also"], also, "{at}");
            }
        }
    }
    assert!(cut_by_all > 100, "{cut_by_all}");
}

/// A commit-search page is filled before the commits that git could not
/// write out are counted. When the count is what no longer fits, the page is
/// refused, and says so; a few bytes more or less, and it has rows.
#[test]
fn a_commit_page_that_its_last_count_overfills_is_refused() {
    let mut q = Question::new(
        "search_code",
        Arm::Default,
        json!({"query": "type:commit repo:hist", "syntax": "zoekt"}),
    );
    q.commits = true;
    let (mut without, mut with) = (0, 0);
    for bytes in (1840..1910).step_by(5) {
        // The newest commit's message is longer than git may write.
        let l = Limits {
            bytes: Some(bytes),
            budget: Some(60 << 10),
            ..Limits::default()
        };
        let e = ask(&q, &l);
        assert_eq!(e["complete"], json!(false), "{e}");
        if refused(&q, &e) {
            without += 1;
        } else {
            assert!(!q.rows(&e).is_empty() && cursor(&e).is_some(), "{e}");
            with += 1;
        }
    }
    assert!(without > 0 && with > 0, "{without} {with}");
}

/// A call whose budget ran out and whose answer is too long, with one claim
/// or more still shown as out of budget: `budget`, and `cap` too.
#[test]
fn claims_cut_by_the_budget_and_the_size_name_both() {
    let q = Question::new("verify_claims", Arm::Full, json!({}));
    let l = Limits {
        budget: Some(1),
        ..Limits::default()
    };
    let mut both = 0;
    // Three ids that fill the answer; `cap` is the shorter reason, so that
    // turning the last claim into a `cap` one can be enough.
    for len in (32_500..32_620).step_by(4) {
        let claim = json!({"id": "i".repeat(len), "repo": "h/app", "kind": "contains",
            "subject": {"query": "needle"}});
        let args = json!({"claims": [claim, claim, claim], "response_format": "detailed"});
        let e = call(&core(&q, &l), q.tool, &args).structured;
        let codes: Vec<&str> = (0..3)
            .map(|i| e["results"][i]["reason_code"].as_str().unwrap())
            .collect();
        let t = &e["truncation_reason"];
        let (kind, also) = match (codes.contains(&"budget"), codes.contains(&"cap")) {
            (true, true) => ("budget", json!(["cap"])),
            (true, false) => ("budget", Value::Null),
            _ => ("cap", json!(["budget"])),
        };
        both += usize::from(codes.contains(&"budget") && codes.contains(&"cap"));
        assert_eq!(
            (&t["kind"], &t["also"]),
            (&json!(kind), &also),
            "{len} {codes:?}"
        );
        assert_eq!(e["complete"], json!(false), "{len}");
    }
    assert!(both > 0, "no answer showed a claim of each kind");
}

/// `max_depth` cuts a dependency walk, and is a `cap`: alone, and next to
/// `limit`.
#[test]
fn the_depth_of_a_dependency_walk_is_a_cut() {
    let q = Question::new("lf_deps_impact", Arm::Full, json!({}));
    let core = core(&q, &Limits::default());
    for (depth, limit, shown, kind, also) in [
        (2, 200, 3, Value::Null, Value::Null),
        (2, 1, 1, json!("k_limit"), Value::Null),
        (1, 200, 2, json!("cap"), Value::Null),
        (1, 1, 1, json!("k_limit"), json!(["cap"])),
    ] {
        let args = json!({"repo": "h/base", "max_depth": depth, "limit": limit});
        let e = call(&core, q.tool, &args).structured;
        let t = &e["truncation_reason"];
        assert_eq!(
            e["results"]["results"].as_array().unwrap().len(),
            shown,
            "{e}"
        );
        assert_eq!((&t["kind"], &t["also"]), (&kind, &also), "{args}: {e}");
        if !kind.is_null() {
            assert_eq!(e["complete"], json!(false), "{args}: {e}");
        }
    }
}

/// A frozen arm names `kind` alone, for every tool that it has, on a later
/// page too, with the `kind` and the rows that an arm that is not frozen
/// gives beside `also`.
#[test]
fn a_frozen_arm_names_one_cut_on_every_tool() {
    let mut files = Question::new(
        "search_code",
        Arm::Default,
        json!({"query": "needle", "mode": "files", "refs": ["refs/heads/*"]}),
    );
    files.args["response_format"] = json!("concise");
    let small = Limits {
        k: Some(8),
        per_repo: Some(4),
        bytes: Some(600),
        budget: None,
    };
    let mut asked: Vec<(Question, Limits)> = vec![
        (files, small),
        (
            Question::new(
                "lf_deps_impact",
                Arm::Full,
                json!({"repo": "h/base", "max_depth": 1}),
            ),
            Limits {
                k: Some(1),
                ..Limits::default()
            },
        ),
    ];
    asked.extend(too_long().into_iter().map(|(q, l, _)| (q, l)));
    let mut tools: BTreeMap<&str, usize> = BTreeMap::new();
    for (q, l) in asked {
        for arm in ARMS.into_iter().filter(|a| a.is_frozen()) {
            let on = |arm| Question { arm, ..q.clone() };
            let (cold, live) = (core(&on(arm), &l), core(&on(Arm::Full), &l));
            if q.commits || !cold.toolset().names().contains(&q.tool) {
                continue;
            }
            let mut args = q.under(&l);
            if q.tool == "lf_deps_impact" {
                args["limit"] = args.as_object_mut().unwrap().remove("k").unwrap();
            }
            let e = call(&cold, q.tool, &args).structured;
            let full = call(&live, q.tool, &args).structured;
            let (t, f) = (&e["truncation_reason"], &full["truncation_reason"]);
            assert!(f["also"].is_array(), "{arm} {q:?}: {f}");
            assert!(t.get("also").is_none(), "{arm} {q:?}: {t}");
            // A live arm's page of changes ends where one page of the
            // client is full (`page::PAGE_BYTES`), which is `cap`; the
            // frozen arm's is not fitted, and ends at `k`.
            let changes = |e: &Value| e["results"]["changes"].as_array().map(Vec::len);
            if q.tool == "compare_revisions" && changes(&full) < changes(&e) {
                assert_eq!((&t["kind"], &f["kind"]), (&json!("k_limit"), &json!("cap")));
                assert!(f["also"].as_array().unwrap().contains(&json!("budget")));
            } else {
                assert_eq!(t["kind"], f["kind"], "{arm} {q:?}");
            }
            if matches!(q.tool, "glob" | "where_else") {
                // Its hint is the old one too: with one cut named, that a
                // lower `k` may help is all it says.
                let lower_k = |t: &Value| t["hint"].as_str().unwrap().contains("lower k");
                assert!(lower_k(t) && !lower_k(f), "{arm} {q:?}: {t} {f}");
            }
            assert_eq!(e["complete"], json!(false), "{arm} {q:?}");
            if let Some(cur) = cursor(&e) {
                args["cursor"] = json!(cur);
                let e = call(&cold, q.tool, &args).structured;
                let t = &e["truncation_reason"];
                assert!(
                    t["kind"].is_string() && t.get("also").is_none(),
                    "{arm}: {t}"
                );
            }
            *tools.entry(q.tool).or_default() += 1;
        }
    }
    let of = |t: &str| tools.get(t).copied().unwrap_or(0);
    for t in ["search_code", "glob", "compare_revisions", "where_else"] {
        assert!(of(t) > 1, "{t}: {tools:?}");
    }
    for t in [
        "verify_claims",
        "search_sets",
        "lf_deps_dependents",
        "lf_deps_impact",
    ] {
        assert!(of(t) > 0, "{t}: {tools:?}");
    }
}

/// The limit that the operator guide states of a frozen arm's `search_code`:
/// however many cuts shorten an answer, it names the first of `budget`, `cap`,
/// `k_limit` and `repo_cap` alone, in `truncation_reason` and in the text. It
/// is the live arm's answer less `also`. `skipped` still tells of the budget
/// and of `per_repo_limit`; nothing tells of a hidden `k` or response size.
#[test]
fn a_frozen_search_cut_several_ways_names_the_first_cut_alone() {
    let args = json!({"query": "needle", "mode": "matches", "refs": ["refs/heads/*"]});
    let on = |arm| Question::new("search_code", arm, args.clone());
    // The frozen answer's `kind`, and that it names nothing else.
    let alone = |arm: Arm, l: &Limits| {
        let q = on(arm);
        let out = call(&core(&q, l), q.tool, &q.under(l));
        let e = out.structured;
        let t = e["truncation_reason"].as_object().unwrap();
        assert!(t.keys().eq(["hint", "kind"]), "{arm}: {e}");
        let kind = t["kind"].as_str().unwrap().to_string();
        let line = format!("complete: false ({kind}: ");
        assert!(out.text.contains(&line), "{arm}: {}", out.text);
        assert_eq!(e["complete"], json!(false), "{arm}: {e}");
        assert!(cursor(&e).is_none(), "{arm}: {e}");
        (kind, e)
    };
    let limits = |k, budget| Limits {
        k: Some(k),
        per_repo: Some(1),
        bytes: Some(300),
        budget: Some(budget),
    };
    for (l, kind, also) in [
        (limits(2, 300), "budget", json!(["cap", "repo_cap"])),
        (limits(2, 500), "cap", json!(["k_limit", "repo_cap"])),
        (limits(1, 300), "k_limit", json!(["repo_cap"])),
    ] {
        let mut live = ask(&on(Arm::Search), &l);
        let t = live["truncation_reason"].as_object_mut().unwrap();
        assert_eq!(t["kind"], kind, "{t:?}");
        assert_eq!(t.remove("also"), Some(also), "{t:?}");
        let mut arms = 0;
        for arm in ARMS.into_iter().filter(|a| a.is_frozen()) {
            if arm == Arm::SearchRanked1 {
                continue;
            }
            let (_, e) = alone(arm, &l);
            assert_eq!(stable(&e), stable(&live), "{arm}");
            assert!(has_skip(&e, "repo_cap"), "{arm}: {e}");
            assert_eq!(has_skip(&e, "budget"), kind == "budget", "{arm}: {e}");
            arms += 1;
        }
        assert!(arms > 1, "{arms}");
    }

    // Ranked order scores on after `k` rows, so one answer can be cut all
    // four ways. Lifting the size and then `k` shows that each cut rows.
    let l = Limits {
        per_repo: Some(3),
        ..limits(2, 1503)
    };
    let (kind, e) = alone(Arm::SearchRanked1, &l);
    assert_eq!(kind, "budget", "{e}");
    assert!(has_skip(&e, "budget") && has_skip(&e, "repo_cap"), "{e}");
    let q = on(Arm::SearchRanked1);
    let no_cap = Limits { bytes: None, ..l };
    let by_k = q.rows(&ask(&q, &no_cap)).len();
    let found = q.rows(&ask(&q, &Limits { k: None, ..no_cap })).len();
    assert_eq!(by_k, 2);
    assert!(q.rows(&e).len() < by_k && by_k < found, "{found}: {e}");
}

// ------------------------------------------------- a full commit page

/// The room for the names of further cuts is not kept in a commit-search
/// page's budget: they go into the room its cursor's reserve leaves. Here
/// two rows fill the page to the byte. It holds both and its cursor, keeps
/// within the response size and names both cuts; one byte less, and the
/// second row is the next page's.
#[test]
fn a_full_commit_page_names_its_cuts_and_keeps_its_rows() {
    // What the page keeps free for its cursor.
    const CURSOR_RESERVE: usize = 160;
    let mut q = Question::new(
        "search_code",
        Arm::Default,
        json!({"query": "type:commit repo:hist", "syntax": "zoekt"}),
    );
    q.commits = true;
    // `h/hist` writes more than this when it is listed, `h/hist2` does not:
    // the first repository is a budget cut on every page.
    let limits = |bytes| Limits {
        k: Some(2),
        budget: Some(1000),
        bytes,
        ..Limits::default()
    };
    let wide = ask(&q, &limits(None));
    assert_eq!(q.rows(&wide).len(), 2, "{wide}");
    assert_eq!(wide["truncation_reason"]["kind"], "budget", "{wide}");
    assert_eq!(wide["truncation_reason"]["also"], json!(["k_limit"]));
    // The size the page is filled against: its rows in an envelope with no
    // cursor and no further cut, each repository's position at its widest.
    let mut e = wide.clone();
    e.as_object_mut().unwrap().remove("cursor").unwrap();
    let t = e["truncation_reason"].as_object_mut().unwrap();
    t.remove("also").unwrap();
    for s in e["skipped"].as_array_mut().unwrap() {
        if let Some(until) = s.get_mut("walked_until") {
            *until = json!(i64::MIN);
        }
    }
    for h in e["history"].as_array_mut().unwrap() {
        if !h["commits_in_scope"].is_null() {
            h["commits_walked"] = h["commits_in_scope"].clone();
        }
    }
    // Both lists are counted with a comma after every entry.
    let full = e.to_string().len() + 2 + CURSOR_RESERVE;
    for size in [full, full + 1, full + 18, full + 19, full + 60] {
        let p = ask(&q, &limits(Some(size)));
        assert_eq!(q.rows(&p), q.rows(&wide), "{size}: {p}");
        assert!(cursor(&p).is_some(), "{size}: {p}");
        assert!(p.to_string().len() <= size, "{size}: {p}");
        assert_eq!(p["complete"], json!(false), "{size}: {p}");
        assert_eq!(p["truncation_reason"], wide["truncation_reason"], "{size}");
    }
    let p = ask(&q, &limits(Some(full - 1)));
    assert_eq!(q.rows(&p), q.rows(&wide)[..1], "{p}");
    assert!(cursor(&p).is_some(), "{p}");
    assert!(p.to_string().len() < full, "{p}");
    assert_eq!(p["truncation_reason"]["kind"], "budget", "{p}");
    assert_eq!(p["truncation_reason"]["also"], json!(["cap"]), "{p}");
}

// ------------------------------------------------- a text that is too long

const TOKEN: &str = "tok-alice-0123456789";

/// `core` behind its real routes.
fn serve(core: Core) -> String {
    let auth = StaticTokens::from_json_str(
        &json!({"tokens": [{"blake3": token_hash_hex(TOKEN),
            "principal": {"id": "alice", "display": "alice@example.test"}}]})
        .to_string(),
    )
    .unwrap();
    // The claims' long ids are a long request, too.
    let cfg = HttpConfig {
        max_body_bytes: 1 << 20,
        ..HttpConfig::default()
    };
    let app = router(Arc::new(core), Arc::new(auth), &cfg);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(l.local_addr().unwrap()).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    rx.recv().unwrap().to_string()
}

/// The JSON answer of one POST.
fn post(addr: &str, path: &str, body: &Value) -> Value {
    let body = body.to_string();
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    // HTTP/1.0: the body comes whole, never in chunks.
    let head = format!(
        "POST {path} HTTP/1.0\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
         MCP-Protocol-Version: 2025-06-18\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body.as_bytes()).unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.0 200"), "{head}\n{body:.400}");
    serde_json::from_str(body).unwrap()
}

/// `a` without what is new on every call: the snapshot and the cursor.
fn stable(a: &Value) -> Value {
    let mut a = a.clone();
    a["snapshot"] = json!(null);
    a["cursor"] = json!(null);
    if let Some(r) = a["results"].as_object_mut() {
        r.remove("cursor");
    }
    a
}

/// One question per tool other than a file search: two cuts, and more rows
/// (or a longer message) than an answer's text may hold.
fn too_long() -> Vec<(Question, Limits, Value)> {
    let detailed = |mut a: Value| {
        a["response_format"] = json!("detailed");
        a
    };
    let limits = |k, bytes, budget| Limits {
        k,
        bytes,
        budget,
        ..Limits::default()
    };
    let mut commits = Question::new(
        "search_code",
        Arm::Default,
        detailed(json!({"query": "type:commit repo:long", "syntax": "zoekt"})),
    );
    commits.commits = true;
    let ids = |n: usize| -> Vec<Value> {
        (0..n)
            .map(|_| {
                json!({"id": "i".repeat(30_000), "repo": "h/app", "kind": "contains",
                    "subject": {"query": "needle"}})
            })
            .collect()
    };
    vec![
        (
            Question::new(
                "glob",
                Arm::Default,
                detailed(json!({"pattern": "wide/**"})),
            ),
            limits(Some(390), Some(80_000), None),
            json!(["k_limit"]),
        ),
        (
            Question::new(
                "where_else",
                Arm::Default,
                detailed(json!({"target": {"snippet": "wide line"}})),
            ),
            limits(Some(390), Some(80_000), None),
            json!(["k_limit"]),
        ),
        (
            Question::new(
                "lf_nav_references",
                Arm::Default,
                detailed(json!({"symbol": "wideSymbol"})),
            ),
            limits(Some(150), None, Some(180)),
            json!(["cap"]),
        ),
        (
            Question::new(
                "lf_deps_dependents",
                Arm::Full,
                detailed(json!({"coordinate": "npm:bulk-dep"})),
            ),
            limits(Some(199), None, None),
            json!(["k_limit"]),
        ),
        (
            Question::new(
                "verify_claims",
                Arm::Full,
                detailed(json!({"claims": ids(4)})),
            ),
            limits(None, None, Some(1)),
            json!(["budget"]),
        ),
        (
            Question::new(
                "read_commit",
                Arm::Default,
                json!({"repo": "h/hist", "commit": fx().commits[LONG_HISTORY - 1]}),
            ),
            limits(Some(1), None, None),
            json!(["cap"]),
        ),
        (
            Question::new(
                "compare_revisions",
                Arm::Default,
                detailed(json!({"repo": "h/bulk", "base": "main", "head": "none"})),
            ),
            limits(Some(390), None, Some(CUT_DIFF)),
            json!(["budget"]),
        ),
        (
            Question::new(
                "line_history",
                Arm::Default,
                detailed(json!({"repo": "h/long", "path": "a.txt", "start_line": 1,
                    "end_line": 12})),
            ),
            limits(Some(99), None, Some(CUT_DIFF)),
            json!(["cap"]),
        ),
        (
            Question::new(
                "search_sets",
                Arm::Full,
                detailed(
                    json!({"terms": {"A": {"query": "line"}, "B": {"query": "commit"}},
                    "expr": "A AND B", "within": "ref", "refs": ["refs/tags/*"]}),
                ),
            ),
            limits(Some(190), None, Some(1)),
            json!(["cap"]),
        ),
        // The last commit's message is longer than git may write.
        (
            commits,
            limits(Some(125), None, Some(60 << 10)),
            json!(["cap"]),
        ),
    ]
}

/// Every tool but the file search of `search_code`: an answer whose text is
/// too long is the same structured answer, every cut named, over MCP
/// (`structuredContent`) and over `/v1/tools`, which sends no text. A tool
/// that pages by its text ends the page there instead, on each of them, and
/// `read_commit`'s text says how much of the message it leaves out. `glob`
/// and `where_else` leave out the rows that one page of the client does
/// not hold (`page::PAGE_BYTES`), so their text is whole too.
#[test]
fn a_text_that_is_too_long_never_takes_a_cut_from_the_structured_answer() {
    for (q, l, also) in too_long() {
        let args = q.under(&l);
        let out = call(&core(&q, &l), q.tool, &args);
        let e = &out.structured;
        assert_eq!(e["truncation_reason"]["also"], also, "{q:?}: {e:.300}");
        let rows = match q.tool {
            "compare_revisions" => Some(&e["results"]["changes"]),
            "line_history" => Some(&e["results"]["commits"]),
            "search_code" if q.commits => Some(&e["results"]),
            _ => None,
        };
        if let Some(rows) = rows {
            // The page ends before the row limit does, with a cursor.
            let n = rows.as_array().unwrap().len() as u64;
            assert!(n > 1 && n < l.k.unwrap(), "{q:?}: {n} rows");
            let next = [&e["cursor"], &e["results"]["cursor"]];
            assert!(next.iter().any(|c| c.is_string()), "{q:?}");
        }
        let as_shown = |text: &str| {
            let cut = text.contains("text truncated");
            let fitted = matches!(q.tool, "glob" | "where_else");
            let whole = rows.is_some() || q.tool == "read_commit" || fitted;
            assert_eq!(cut, !whole, "{q:?}: a text of {} bytes", text.len());
            let note = text.contains(" more bytes of the message (structuredContent has them)");
            assert_eq!(note, q.tool == "read_commit", "{q:?}");
        };
        as_shown(&out.text);
        // A server each: one caller may hold two history searches open.
        let addr = serve(core(&q, &l));
        let http = post(&addr, &format!("/v1/tools/{}", q.tool), &args);
        assert_eq!(stable(&http), stable(e), "{q:?}");
        let mcp = post(
            &serve(core(&q, &l)),
            "/mcp",
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": q.tool, "arguments": args}}),
        );
        let r = &mcp["result"];
        assert_eq!(stable(&r["structuredContent"]), stable(e), "{q:?}");
        let text = r["content"][0]["text"].as_str().unwrap();
        as_shown(text);
    }
}

/// A text that fits only without the further cuts leaves them out and is
/// whole; the structured answer beside it still names them. Asked as the
/// web UI calls: an agent's `glob` answer is fitted to one page of its
/// client (`page::PAGE_BYTES`) and never comes near the text's size.
#[test]
fn a_text_that_fits_without_the_names_leaves_them_to_the_structured_answer() {
    let ask = |bytes: usize, n: usize| {
        let pattern = format!("{{wide/**,fine/{}}}", "z".repeat(n));
        let q = Question::new("glob", Arm::Default, json!({"pattern": pattern}));
        let l = Limits {
            k: Some(399),
            bytes: Some(bytes),
            ..Limits::default()
        };
        let who = Principal::user("alice");
        let (core, args) = (core(&q, &l), q.under(&l));
        tools::call_as(&core, &who, q.tool, &args, CancelToken::new(), true)
            .unwrap_or_else(|e| panic!("{}", e.to_json()))
    };
    // As many rows as leave the text room for a longer first name.
    let room = |bytes| tools::MAX_TEXT_BYTES.checked_sub(ask(bytes, 1).text.len());
    let bytes = (80_000..110_000)
        .step_by(250)
        .find(|b| room(*b).is_some_and(|r| r < 190))
        .expect("a page near the text's size");
    let (mut named_too, mut left_out) = (0, 0);
    for n in (1..=200).step_by(4) {
        let out = ask(bytes, n);
        let t = &out.structured["truncation_reason"];
        assert_eq!(t["kind"], "cap", "{t}");
        assert_eq!(t["also"], json!(["k_limit"]), "{n}: {t}");
        if out.text.contains("text truncated") {
            continue;
        }
        if out.text.contains("(cap + k_limit: ") {
            named_too += 1;
        } else {
            assert!(out.text.contains("(cap: "), "{n}");
            left_out += 1;
        }
    }
    assert!(named_too > 0 && left_out > 0, "{named_too} {left_out}");
}
