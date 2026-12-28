//! The fix-coverage recipe (`docs/agents/skills/lanternfish-fix-coverage`)
//! followed step by step on small repositories.
//!
//! - **The calls are the skill's own.** Every JSON call, the effect of every
//!   `skipped[]` reason, the state table and the fixed sentences are read
//!   from `SKILL.md`; the test only fills in the `<NAME>`s. A mistake in one
//!   of them fails here.
//! - **The rules in prose are written again here.** Beside each one stands
//!   [`says`] with the skill's own sentence, so that neither the sentence
//!   nor the code can change alone.
//! - **The expected states are not derived.** Each ref is given its state on
//!   the line that builds it ([`Repo::at`]), from what the commit holds.
//! - The server side is the real one: an index of the repository, the synced
//!   permission view and the tool dispatcher.

#[path = "../../lanternfish-server/tests/support/fixture_dir.rs"]
mod fixture_dir;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use lanternfish_core::git::{git_cmd, hardened_git};
use lanternfish_core::{Engine, GitRepo, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_daemon::perms::MemPermStore;
use lanternfish_daemon::visibility::{SyncedConfig, SyncedVisibility};
use lanternfish_deps::parser::EcosystemParser;
use lanternfish_index::SpikeEngine;
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::fetch::{MARKER, mirror_dir};
use lanternfish_scm::model::{
    AclMode, AclUnit, DropReason, HostId, HostRepoId, RepoKey, UnixMillis, Visibility as RepoVis,
};
use lanternfish_scm::store::PollFacts;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::ManualClock;
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{Visibility, VisibleView};
use serde_json::{Value, json};

const REPO: &str = "fixtures/app";
const WHO: &str = "reader";
const T0: u64 = 1_767_225_600;

// ---------------------------------------------------------------- the skill

/// What the skill says a `skipped[]` or truncation reason does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effect {
    OneRef,
    EveryRef,
    Cut,
    Line,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum State {
    Exposed,
    Both,
    NotCovered,
    ByHand,
}
use State::{Both, ByHand, Exposed, NotCovered};

/// The answers to step 5's four questions, in the table's column order.
type Answers = [&'static str; 4];

const COLUMNS: [&str; 6] = [
    "#",
    "Old text",
    "New text",
    "Old searches",
    "Chosen files",
    "State",
];
const VALUES: [[&str; 2]; 4] = [
    ["found", "none"],
    ["found", "none"],
    ["full", "short"],
    ["read", "not read"],
];

struct Skill {
    text: String,
    /// Label → (tool, arguments with `<NAME>`s).
    calls: BTreeMap<String, (String, Value)>,
    effects: BTreeMap<String, Effect>,
    table: Vec<(Vec<String>, State)>,
}

/// The cells of the markdown table whose first header cell is `first`.
fn table(text: &str, first: &str) -> Vec<Vec<String>> {
    let cells = |l: &str| -> Vec<String> {
        l.trim()
            .trim_matches('|')
            .split('|')
            .map(|c| c.trim().to_string())
            .collect()
    };
    let mut lines = text
        .lines()
        .skip_while(|l| !l.starts_with(&format!("| {first} |")));
    let mut out = vec![cells(lines.next().expect("the table"))];
    out.extend(lines.skip(1).take_while(|l| l.starts_with('|')).map(cells));
    out
}

fn backticked(s: &str) -> Vec<&str> {
    s.split('`').skip(1).step_by(2).collect()
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn skill() -> &'static Skill {
    static S: OnceLock<Skill> = OnceLock::new();
    S.get_or_init(|| {
        let path = root().join("docs/agents/skills/lanternfish-fix-coverage/SKILL.md");
        let text = std::fs::read_to_string(path).expect("the skill");
        let mut calls = BTreeMap::new();
        for part in text.split("**Call `").skip(1) {
            let label = part.split('`').next().unwrap().to_string();
            let tool = backticked(part.split_once('(').unwrap().1)[0].to_string();
            let body = part.split_once("```json\n").unwrap().1;
            let body = body.split_once("```").unwrap().0;
            let args = serde_json::from_str(body).expect("a JSON call");
            assert!(calls.insert(label, (tool, args)).is_none(), "{body}");
        }
        assert_eq!(
            calls.len(),
            text.matches("```json").count(),
            "a call without a label"
        );
        let mut effects = BTreeMap::new();
        for row in &table(&text, "Reason")[1..] {
            let bold = row[1].split("**").nth(1).unwrap();
            let e = match bold {
                "One ref" => Effect::OneRef,
                "Every ref" => Effect::EveryRef,
                "Cut" => Effect::Cut,
                "Line" => Effect::Line,
                x => panic!("effect {x}"),
            };
            let names = backticked(&row[0]);
            if names.is_empty() {
                assert_eq!(row[0], "any other reason");
                assert_eq!(e, Effect::EveryRef);
            }
            for n in names {
                assert!(effects.insert(n.to_string(), e).is_none(), "{n} twice");
            }
        }
        let rows = table(&text, "#");
        assert_eq!(rows[0], COLUMNS);
        let table = rows[1..]
            .iter()
            .enumerate()
            .map(|(i, r)| {
                assert_eq!(r[0], (i + 1).to_string());
                let state = match r[5].as_str() {
                    "Exposed" => Exposed,
                    "Both" => Both,
                    "Not covered" => NotCovered,
                    "Check by hand" => ByHand,
                    x => panic!("state {x}"),
                };
                (r[1..5].to_vec(), state)
            })
            .collect();
        Skill {
            text,
            calls,
            effects,
            table,
        }
    })
}

impl Skill {
    /// The table's row (from 1) and state for `a`; exactly one must fit.
    fn state(&self, a: &Answers) -> (usize, State) {
        let fits = |cells: &[String]| {
            cells
                .iter()
                .zip(a)
                .all(|(c, v)| c == "any" || c.split(", ").any(|x| x == *v))
        };
        let hit: Vec<(usize, State)> = self
            .table
            .iter()
            .enumerate()
            .filter(|(_, (cells, _))| fits(cells))
            .map(|(i, (_, s))| (i + 1, *s))
            .collect();
        assert_eq!(hit.len(), 1, "{a:?} fits {hit:?}");
        hit[0]
    }

    /// The block quote that starts with `> **{head}`.
    fn quote(&self, head: &str) -> String {
        let start = format!("> **{head}");
        self.text
            .lines()
            .find(|l| l.starts_with(&start))
            .unwrap_or_else(|| panic!("no {start}"))[2..]
            .to_string()
    }
}

/// The code beside this call follows `rule`, which must be in the skill word
/// for word.
fn says(rule: &str) {
    assert!(skill().text.contains(rule), "not in the skill: {rule}");
}

// ----------------------------------------------------------- the repository

type Files = Vec<(String, Vec<u8>)>;

/// A repository under construction: whole trees, and refs with the state
/// each one has by construction.
#[derive(Default)]
struct Repo {
    commits: Vec<(Vec<usize>, Files)>,
    refs: Vec<(String, usize)>,
    want: BTreeMap<String, State>,
    /// The server says that it skipped directories at setup.
    setup_skipped: bool,
}

/// A view that says that directories were skipped at setup.
#[derive(Debug)]
struct SetupSkipped(SyncedVisibility);

impl Visibility for SetupSkipped {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        Ok(self.0.view(p, snap)?.with_setup_skipped(2))
    }
}

fn files(list: &[(&str, &str)]) -> Files {
    list.iter()
        .map(|(p, b)| (p.to_string(), b.as_bytes().to_vec()))
        .collect()
}

impl Repo {
    fn commit(&mut self, parents: &[usize], list: &[(&str, &str)]) -> usize {
        self.commit_raw(parents, files(list))
    }

    /// `path` is written as git quotes it (`"a\377"` is a byte 0xff).
    fn commit_raw(&mut self, parents: &[usize], list: Files) -> usize {
        self.commits.push((parents.to_vec(), list));
        self.commits.len() - 1
    }

    /// Point `name` at commit `c`, which by construction is `want`.
    fn at(&mut self, name: &str, c: usize, want: State) {
        self.refs.push((name.to_string(), c));
        self.want.insert(name.to_string(), want);
    }

    /// A new commit and a ref on it.
    fn on(&mut self, name: &str, parents: &[usize], list: &[(&str, &str)], want: State) -> usize {
        let c = self.commit(parents, list);
        self.at(name, c, want);
        c
    }

    fn write(&self, dir: &Path) -> Vec<String> {
        let ok = hardened_git()
            .args(["init", "-q", "--bare", "-b", "main"])
            .arg(dir)
            .status()
            .unwrap();
        assert!(ok.success());
        let mut s: Vec<u8> = Vec::new();
        for (i, (parents, list)) in self.commits.iter().enumerate() {
            let who = format!("T <t@example.test> {} +0000", 1_700_000_000 + i);
            write!(
                s,
                "commit refs/build/c{i}\nmark :{}\nauthor {who}\ncommitter {who}\ndata 1\nc\n",
                i + 1
            )
            .unwrap();
            for (n, p) in parents.iter().enumerate() {
                let word = if n == 0 { "from" } else { "merge" };
                writeln!(s, "{word} :{}", p + 1).unwrap();
            }
            writeln!(s, "deleteall").unwrap();
            for (path, body) in list {
                write!(s, "M 100644 inline {path}\ndata {}\n", body.len()).unwrap();
                s.extend_from_slice(body);
                s.push(b'\n');
            }
            s.push(b'\n');
        }
        for (name, c) in &self.refs {
            write!(s, "reset {name}\nfrom :{}\n\n", c + 1).unwrap();
        }
        let marks = dir.join("marks");
        let mut child = git_cmd(dir)
            .args(["fast-import", "--quiet"])
            .arg(format!("--export-marks={}", marks.display()))
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&s).unwrap();
        assert!(child.wait().unwrap().success(), "git fast-import");
        let mut ids = vec![String::new(); self.commits.len()];
        for l in std::fs::read_to_string(marks).unwrap().lines() {
            let (m, id) = l.split_once(' ').unwrap();
            ids[m[1..].parse::<usize>().unwrap() - 1] = id.to_string();
        }
        ids
    }

    /// Index the repository and serve it to [`WHO`].
    fn serve(self, budgets: Budgets) -> World {
        self.serve_on(Arm::Default, budgets)
    }

    /// [`Repo::serve`] with the tool set `arm`, and the dependency graph
    /// of the repository where the arm reads one.
    fn serve_on(self, arm: Arm, budgets: Budgets) -> World {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let mirrors = dir.path().join("mirrors");
        let host = HostId::new("ge").unwrap();
        let key = RepoKey::new(host.clone(), HostRepoId::new("app").unwrap());
        let mirror = mirror_dir(&mirrors, &key);
        std::fs::create_dir_all(&mirror).unwrap();
        let ids = self.write(&mirror);
        std::fs::write(
            mirror.join(MARKER),
            json!({"repo_key": key.encode()}).to_string(),
        )
        .unwrap();
        let refs: Vec<RefEntry> = GitRepo::open(&mirror).unwrap().list_refs().unwrap();
        let default_branch = refs[0].name.clone();
        let m = Manifest {
            format_version: 1,
            tier: "fixtures".into(),
            repos: vec![RepoEntry {
                repo_id: REPO.into(),
                host: "fixtures.local".into(),
                clone_url: "https://git.example.test/app.git".into(),
                mirror_path: mirror,
                hash_algo: HashAlgo::Sha1,
                default_branch: default_branch.clone(),
                refs: refs.clone(),
            }],
        };
        m.validate().unwrap();
        let idx = dir.path().join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
        let snap = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
        let graph = arm.has_deps().then(|| graph(&m, dir.path()));
        let toolset = Toolset::new(arm, graph).unwrap();

        // A host with permissions per ref: every ref is in class `open`,
        // which the reader has.
        let store = Arc::new(MemPermStore::new());
        let now = UnixMillis(T0 as i64 * 1000);
        store.host(&host, HostKind::Gerrit);
        store.sweep(&host, now);
        store.link(WHO, &host, "7");
        store.repo(&key, RepoVis::Private);
        store.repo_snapshot(&key, now, &[]);
        store.repo_meta(&key, REPO, Some(&default_branch));
        for r in &refs {
            store.tip(&key, &r.name, &r.commit);
        }
        let open = AclUnit::RepoRefClass {
            repo: key.clone(),
            class: "open".into(),
        };
        store.user_snapshot(&host, "7", now, true, &[open]);
        let clock = Arc::new(ManualClock::new(
            SystemTime::UNIX_EPOCH + Duration::from_secs(T0),
        ));
        let vis = SyncedVisibility::new(
            store.clone(),
            clock.clone(),
            SyncedConfig {
                max_staleness: Duration::from_secs(86_400),
                host_max_staleness: Default::default(),
                public_visible_to_all: true,
                cache_ttl: Duration::from_secs(30),
                mirrors_root: mirrors,
            },
        );
        let vis: Arc<dyn Visibility> = if self.setup_skipped {
            Arc::new(SetupSkipped(vis))
        } else {
            Arc::new(vis)
        };
        let core = Core::with_config(
            Arc::new(StaticSource::new(snap)),
            vis,
            clock,
            CoreConfig {
                budgets,
                toolset,
                ..CoreConfig::default()
            },
        );
        let w = World {
            _dir: dir,
            core,
            store,
            key,
            ids,
            names: refs.into_iter().map(|r| r.name).collect(),
            want: self.want,
        };
        w.hide(&[]);
        w
    }
}

/// The dependency graph of `m`, written under `dir`.
fn graph(m: &Manifest, dir: &Path) -> DepsDb {
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut corpus = lanternfish_deps::extract_corpus_with(
        m,
        &[],
        &parsers,
        &lanternfish_deps::Limits::DEFAULT,
        None,
        |_| {},
    )
    .unwrap();
    let resolved = lanternfish_deps::resolve::resolve(&mut corpus);
    let db = dir.join("deps.db");
    lanternfish_deps::store::write_with(&db, &corpus, &resolved, &[], None).unwrap();
    DepsDb::open(&db).unwrap()
}

struct World {
    _dir: tempfile::TempDir,
    core: Core,
    store: Arc<MemPermStore>,
    key: RepoKey,
    ids: Vec<String>,
    names: Vec<String>,
    want: BTreeMap<String, State>,
}

impl World {
    /// The reader sees every ref but `hidden`.
    fn hide(&self, hidden: &[&str]) {
        self.classes(&self.names, hidden);
    }

    fn classes(&self, names: &[String], hidden: &[&str]) {
        let pairs: Vec<(&str, &str)> = names
            .iter()
            .map(|n| {
                let closed = hidden.contains(&n.as_str());
                (n.as_str(), if closed { "closed" } else { "open" })
            })
            .collect();
        self.store
            .classes(&self.key, Some(AclMode::Classes), &pairs);
    }
}

// --------------------------------------------------------------- the recipe

/// One release line's patch: `(parent, fix)` commits and the files chosen.
#[derive(Clone)]
struct PatchIn {
    parent: usize,
    fix: usize,
    files: Vec<String>,
}

fn patch(parent: usize, fix: usize, files: &[&str]) -> PatchIn {
    PatchIn {
        parent,
        fix,
        files: files.iter().map(|f| f.to_string()).collect(),
    }
}

/// The patch of one release line whose fix took `commits`.
fn release_line(parent: usize, commits: &[usize], files: &[&str]) -> Vec<PatchIn> {
    says(
        "One release line is one patch: from the parent of its first fix commit to its last fix \
         commit.",
    );
    vec![patch(parent, *commits.last().unwrap(), files)]
}

#[derive(Clone, Default)]
struct Fix {
    patches: Vec<PatchIn>,
    /// Release refs the user expects.
    expected: Vec<String>,
    /// The glob to split a kind with that stays cut.
    split: BTreeMap<&'static str, &'static str>,
    /// Follow it as a reader who gets the text only, not the structured
    /// answer.
    text_only: bool,
}

fn fix(patches: Vec<PatchIn>) -> Fix {
    Fix {
        patches,
        ..Fix::default()
    }
}

/// One change: a run of `-` and `+` lines in a hunk's lines.
#[derive(Debug, Clone)]
struct Change {
    patch: usize,
    file: String,
    /// The whole hunk: `(' ' | '-' | '+', line)`.
    lines: Vec<(char, String)>,
    run: std::ops::Range<usize>,
}

/// A hunk's changes, or the one empty change of a file without a hunk.
fn changes(patch: usize, file: &str, lines: &[(char, String)]) -> Vec<Change> {
    says(
        "A change is a run of `-` and `+` lines with no unchanged line between them. **Two \
         changes in one hunk are two changes:**",
    );
    let mut runs: Vec<std::ops::Range<usize>> = Vec::new();
    for (i, _) in lines.iter().enumerate().filter(|(_, l)| l.0 != ' ') {
        match runs.last_mut() {
            Some(r) if r.end == i => r.end = i + 1,
            _ => runs.push(i..i + 1),
        }
    }
    if lines.is_empty() {
        says("A chosen file whose `patch` is `null` is one change that cannot be searched.");
        runs.push(0..0);
    }
    let change = |run| Change {
        patch,
        file: file.to_string(),
        lines: lines.to_vec(),
        run,
    };
    runs.into_iter().map(change).collect()
}

/// `t` without a carriage return at its end, or `None` if it has U+FFFD and no
/// part of it passes rules 1 and 2 against `other`, the change's other side.
fn plain(t: &str, other: &str) -> Option<String> {
    says("After the last line, put no newline and no carriage return.");
    says(
        "Use the longest part of the text without it that passes rules 1 and 2 below (for a new text, rule 2 says \"before the fix\"); if \
         there is none, the text fails.",
    );
    let end = |t: &str| t.strip_suffix('\r').unwrap_or(t).to_string();
    if !t.contains('\u{FFFD}') {
        return Some(end(t));
    }
    let parts = t.split('\u{FFFD}').map(end);
    parts
        .filter(|p| long_line(p) && !other.contains(p.as_str()))
        .max_by_key(String::len)
}

/// `t` with the other line ends, if it has several lines.
fn other_ends(t: &str) -> Option<String> {
    says(
        "Search a text of several lines twice: as it is, and with the other line ends. That is \
         without carriage returns if it has any, else with one at the end of each line but the \
         last. The rows of both count.",
    );
    if t.contains("\r\n") {
        Some(t.replace("\r\n", "\n"))
    } else {
        t.contains('\n').then(|| t.replace('\n', "\r\n"))
    }
}

/// Rule 1.
fn long_line(t: &str) -> bool {
    t.lines().any(|l| l.trim().chars().count() >= 12)
}

fn fits(t: &str) -> bool {
    says("A text can have at most 4,096 bytes and 64 lines.");
    t.len() <= 4096 && t.split('\n').count() <= 64
}

impl Change {
    fn only_adds(&self) -> bool {
        self.run.clone().all(|i| self.lines[i].0 == '+') && !self.run.is_empty()
    }

    /// The lines before and after the fix with `ctx` unchanged ones on each
    /// side, or `None` when there are no more.
    fn texts(&self, ctx: usize) -> Option<(String, String)> {
        says(
            "If one side has no more, go on with the other. Stop at the next change and at the \
             end of the hunk.",
        );
        let same = |l: &&(char, String)| l.0 == ' ';
        let above = self.lines[..self.run.start].iter().rev();
        let above = above.take_while(same).count();
        let below = self.lines[self.run.end..].iter().take_while(same).count();
        if ctx > 1 && ctx > above.max(below) {
            return None;
        }
        let cut = &self.lines[self.run.start - ctx.min(above)..self.run.end + ctx.min(below)];
        let side = |not: char| {
            let kept = cut.iter().filter(|(c, _)| *c != not);
            kept.map(|(_, l)| l.as_str()).collect::<Vec<_>>().join("\n")
        };
        Some((side('+'), side('-')))
    }

    /// The `-` lines alone, if they can be searched and say anything.
    fn alone(&self) -> Option<String> {
        let (old, new) = self.texts(0)?;
        plain(&old, &new).filter(|t| !t.trim().is_empty() && fits(t))
    }

    fn new_text(&self) -> Option<String> {
        says(
            "**The new text** of a change is its `+` lines with one unchanged line on each side. \
             Add more until it has a line of at least 12 characters and is not a part of the same \
             lines as they read before the fix.",
        );
        (1..)
            .map_while(|c| self.texts(c))
            .filter_map(|(old, new)| Some((plain(&new, &old)?, old)))
            .find(|(new, old)| long_line(new) && !old.contains(new.as_str()) && fits(new))
            .map(|(new, _)| new)
    }
}

/// What step 3 makes of a change's old side.
#[derive(Debug, Clone, PartialEq)]
enum Old {
    Text(String),
    /// Lines were added and nothing was replaced.
    Nothing,
    /// The fixed file has the longest text too.
    Shared(String),
    CannotSearch,
}

/// The view changed: the try is void.
struct Void;
type R<T> = Result<T, Void>;

enum Sub<'a> {
    One(&'a str),
    Many(&'a [String]),
}
use Sub::{Many, One};
type Subs<'a> = Vec<(&'static str, Sub<'a>)>;

/// Fill the `<NAME>`s of a call's arguments.
fn fill(v: &Value, subs: &Subs) -> Value {
    let find = |s: &str| {
        let name = s.strip_prefix('<')?.strip_suffix('>')?;
        let hit = subs.iter().find(|(n, _)| *n == name);
        Some(&hit.unwrap_or_else(|| panic!("no value for <{name}>")).1)
    };
    match v {
        Value::Object(o) => o
            .iter()
            .map(|(k, v)| (k.clone(), fill(v, subs)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        Value::Array(a) => a
            .iter()
            .flat_map(|x| match x.as_str().and_then(find) {
                Some(Many(l)) => l.iter().map(|s| json!(s)).collect(),
                _ => vec![fill(x, subs)],
            })
            .collect(),
        Value::String(s) => match find(s) {
            Some(One(x)) => json!(x),
            Some(Many(_)) => panic!("{s} is a list"),
            // `**/<FILE_NAME>`: a name inside a longer string.
            None => {
                let mut out = s.clone();
                for (n, x) in subs {
                    if let One(x) = x {
                        out = out.replace(&format!("<{n}>"), x);
                    }
                }
                assert!(!out.contains('<'), "unfilled: {out}");
                json!(out)
            }
        },
        x => x.clone(),
    }
}

/// An answer, and what the skill's reason table says about it.
struct Answer {
    env: Value,
    cut: Option<String>,
    one: BTreeMap<String, String>,
    every: Option<String>,
}

/// `<FILE_NAME>` for a file name: each pattern character as `?`.
fn name_pattern(name: &str) -> String {
    says(
        "If a file name has one of `{`, `}`, `*`, `?`, `[`, `]` or `\\`, write `?` for each of \
         them in `<FILE_NAME>`. Then use only the rows with exactly that file name.",
    );
    name.replace(['{', '}', '*', '?', '[', ']', '\\'], "?")
}

/// What is known about one text or file name over the listed refs.
#[derive(Clone, Default)]
struct Sweep {
    rows: Vec<Value>,
    /// Refs not fully read, with the reason.
    short: BTreeMap<String, String>,
}

impl Sweep {
    fn on<'a>(&'a self, r: &'a str) -> impl Iterator<Item = &'a Value> {
        self.rows.iter().filter(move |x| x["ref"] == r)
    }

    fn paths(&self, r: &str) -> BTreeSet<String> {
        self.on(r).map(|x| text(&x["path"])).collect()
    }
}

fn text(v: &Value) -> String {
    v.as_str().expect("a string").to_string()
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap()
}

/// `(status, path)` of every change that a comparison lists.
type Changes = Vec<(String, String)>;
type Hook<'a> = &'a mut dyn FnMut(usize, &str, &Value);
/// A model ref for `(patch, chosen file)`.
type Models = BTreeMap<(usize, String), String>;

struct Check<'a> {
    w: &'a World,
    text_only: bool,
    hook: Hook<'a>,
    attempt: usize,
    /// `(snapshot, generation)` of this try.
    pin: Option<(String, String)>,
    lines: BTreeSet<String>,
    refs: Vec<String>,
    /// The commit of each listed ref.
    tips: BTreeMap<String, String>,
    searched: BTreeMap<String, Sweep>,
    models: Models,
    /// Labels of the calls made, for the tests.
    made: Vec<String>,
}

#[derive(Debug)]
struct Row {
    state: State,
    /// The table's row; 0 for a ref that is in no list.
    no: usize,
    why: String,
    /// A fix commit the ref contains.
    contains: Option<String>,
}

struct Report {
    rows: BTreeMap<String, Row>,
    /// What stands above the table.
    lines: BTreeSet<String>,
    unknown: Vec<String>,
    models: Models,
    made: Vec<String>,
    tries: usize,
}

impl Check<'_> {
    /// Make call `label`. `x-part` is call `x` with a list in `refs`, and
    /// `changed-next` is `changed` with a cursor.
    fn call(&mut self, label: &str, subs: Subs) -> R<Result<Answer, String>> {
        let of = |l: &str| skill().calls.get(l);
        let (tool, args) = of(label)
            .or_else(|| of(label.split('-').next().unwrap()))
            .unwrap();
        let mut args = args.clone();
        if ["search-part", "files-part"].contains(&label) {
            says("Send the same call with another `refs`:");
            args["refs"] = json!(["<REF_NAMES>"]);
        }
        if label == "changed-next" {
            says(
                "While an answer has `results.cursor`, send the call again with that `cursor` added.",
            );
            args["cursor"] = json!("<CURSOR>");
        }
        let pin = self.pin.clone();
        let mut subs: Subs = subs;
        subs.push(("REPO", One(REPO)));
        if let Some((s, _)) = &pin {
            subs.push(("SNAPSHOT", One(s)));
        }
        let args = fill(&args, &subs);
        (self.hook)(self.attempt, label, &args);
        self.made.push(label.to_string());
        let p = Principal::user(WHO);
        let out = match tools::call(&self.w.core, &p, tool, &args, CancelToken::new()) {
            Ok(o) => o,
            Err(e) => {
                let e = e.to_json();
                let code = text(&e["error"]["code"]);
                if code == "snapshot_expired" {
                    return Err(Void);
                }
                return Ok(Err(code));
            }
        };
        // What a reader of the text sees, or is told to read instead.
        let cut_text = out.text.contains("text truncated");
        let mut env = out.structured;
        if !cut_text {
            let shown: Value = serde_json::from_str(&out.text).expect("detailed text is JSON");
            assert_eq!(shown, env, "the text shows the whole answer");
        }
        says(
            "Send that `snapshot` with every later call. Every later answer must have the same \
             `generation`. If one differs, or a call answers `snapshot_expired`, throw away \
             everything since step 2 and start again from step 2.",
        );
        let generation = text(&env["generation"]);
        match &pin {
            Some((_, g)) if *g != generation => return Err(Void),
            Some(_) => {}
            None if label == "refs" => {
                self.pin = Some((text(&env["snapshot"]), generation));
            }
            None => {}
        }
        let unread = cut_text && self.text_only;
        if unread {
            env["results"] = Value::Null;
        }
        Ok(Ok(self.read(env, unread)))
    }

    /// "What was not read".
    fn read(&mut self, env: Value, cut_text: bool) -> Answer {
        let complete = env["complete"] == true;
        let mut a = Answer {
            cut: cut_text.then(|| "text truncated".to_string()),
            one: BTreeMap::new(),
            every: None,
            env: Value::Null,
        };
        let mut explained = complete;
        let effect = |r: &str| *skill().effects.get(r).unwrap_or(&Effect::EveryRef);
        for s in env["skipped"].as_array().unwrap() {
            let reason = text(&s["reason"]);
            let e = effect(&reason);
            // A path-only entry never explains a short answer.
            says(
                "Do not judge by `complete` alone: `perm_stale` and `setup_skipped` make it false in every answer.",
            );
            let whole = ["refs_unnameable", "setup_skipped", "perm_stale"];
            explained |= e != Effect::Line || whole.contains(&reason.as_str());
            match e {
                Effect::OneRef => match s["scope"]["ref"].as_str() {
                    Some(r) => {
                        a.one.insert(r.to_string(), reason);
                    }
                    None => a.every = Some(reason),
                },
                Effect::EveryRef => a.every = Some(reason),
                Effect::Cut if reason == "overflow" && complete => {
                    self.lines.insert("more entries not listed".into());
                }
                Effect::Cut => a.cut = Some(reason),
                Effect::Line => {
                    self.lines.insert(reason);
                }
            }
        }
        if let Some(kind) = env["truncation_reason"]["kind"].as_str() {
            match effect(kind) {
                Effect::Cut => {
                    a.cut = Some(kind.to_string());
                    explained = true;
                }
                Effect::OneRef if !a.one.is_empty() => {}
                _ => a.every = Some(kind.to_string()),
            }
        }
        says(
            "**An `occurrence_count` above the number of rows is Cut, whatever the reason says.**",
        );
        if let Some(n) = env["results"]["occurrence_count"].as_u64() {
            let shown = env["results"]["occurrences"].as_array().map_or(0, Vec::len);
            if n > shown as u64 {
                a.cut.get_or_insert("rows are missing".into());
            }
        }
        if !explained {
            a.every = Some("complete: false".into());
        }
        a.env = env;
        a
    }

    /// Step 2: the refs, pending ones, and whether the list is whole.
    fn list(&mut self, fix: &Fix) -> R<BTreeMap<String, String>> {
        let mut pending = BTreeMap::new();
        let mut names = BTreeSet::new();
        let mut whole = true;
        // (label, kind, glob)
        let mut todo = vec![("refs", "", String::new())];
        while let Some((label, kind, glob)) = todo.pop() {
            let subs = vec![("KIND", One(kind)), ("REF_GLOB", One(&glob))];
            let a = match self.call(label, subs)? {
                Ok(a) => a,
                Err(code) => panic!("{label}: {code}"),
            };
            let rows = a.env["results"]["refs"].as_array();
            for r in rows.into_iter().flatten() {
                names.insert(text(&r["name"]));
                self.tips.insert(text(&r["name"]), text(&r["commit"]));
            }
            pending.extend(a.one);
            if a.cut.is_some() {
                match (label, fix.split.get(kind)) {
                    ("refs", _) => {
                        says("`branch` with the glob `refs/**`, then `tag`.");
                        todo.push(("refs-part", "branch", "refs/**".into()));
                        todo.push(("refs-part", "tag", "refs/**".into()));
                    }
                    (_, Some(g)) if glob == "refs/**" => {
                        todo.push(("refs-part", kind, g.to_string()));
                        todo.push(("refs-part", kind, format!("!{g}")));
                    }
                    _ => whole = false,
                }
            }
        }
        if !whole {
            self.lines
                .insert("more refs exist than the list shows".into());
        }
        // A listed ref that is behind is reported by the searches too.
        pending.retain(|r, _| !names.contains(r));
        self.refs = names.into_iter().collect();
        Ok(pending)
    }

    /// Ask `label` over every ref, then `part` where the answer is cut or
    /// short.
    fn sweep(&mut self, label: &str, part: &str, name: &'static str, x: &str) -> R<Sweep> {
        let mut out = Sweep::default();
        let kinds = ["refs/heads/", "refs/tags/"];
        let mut seen = BTreeSet::new();
        let mut todo: Vec<Vec<String>> = vec![Vec::new()];
        while let Some(sel) = todo.pop() {
            let one_kind = sel.len() == 1 && sel[0].ends_with("/**");
            let covered: Vec<String> = match sel.as_slice() {
                [] => self.refs.clone(),
                [k] if one_kind => {
                    let k = k.trim_end_matches("**").to_string();
                    let of = |r: &&String| r.starts_with(&k);
                    self.refs.iter().filter(of).cloned().collect()
                }
                l => l.to_vec(),
            };
            if covered.is_empty() {
                continue;
            }
            let a = if sel.is_empty() {
                self.call(label, vec![(name, One(x))])?
            } else {
                self.call(part, vec![(name, One(x)), ("REF_NAMES", Many(&sel))])?
            };
            let a = a.unwrap_or_else(|code| Answer {
                env: Value::Null,
                cut: Some(code),
                one: BTreeMap::new(),
                every: None,
            });
            let r = &a.env["results"];
            let rows = r["occurrences"].as_array().or(r.as_array());
            for row in rows.into_iter().flatten() {
                if seen.insert(row.to_string()) {
                    out.rows.push(row.clone());
                }
            }
            if let Some(why) = a.cut {
                if sel.is_empty() {
                    todo.extend(kinds.map(|k| vec![format!("{k}**")]));
                } else if one_kind {
                    todo.extend(covered.chunks(100).map(<[String]>::to_vec));
                } else if covered.len() > 1 {
                    let (l, r) = covered.split_at(covered.len() / 2);
                    todo.extend([l.to_vec(), r.to_vec()]);
                } else {
                    out.short.insert(covered[0].clone(), why);
                }
                continue;
            }
            for c in covered {
                let single = sel == [c.clone()];
                match (&a.every, a.one.get(&c)) {
                    (_, Some(why)) if why == "budget" && !single => todo.push(vec![c]),
                    (_, Some(why)) | (Some(why), None) => {
                        out.short.insert(c, why.clone());
                    }
                    (None, None) => {}
                }
            }
        }
        Ok(out)
    }

    fn search(&mut self, t: &str) -> R<Sweep> {
        if let Some(s) = self.searched.get(t) {
            return Ok(s.clone());
        }
        let mut s = self.sweep("search", "search-part", "TEXT", t)?;
        if let Some(t) = other_ends(t) {
            let more = self.sweep("search", "search-part", "TEXT", &t)?;
            s.rows.extend(more.rows);
            s.short.extend(more.short);
        }
        self.searched.insert(t.to_string(), s.clone());
        Ok(s)
    }

    /// Every page of call `changed` for a file name: is `path` on `r` as
    /// patch `p`'s fix commit left it?
    fn as_fixed(&mut self, fix: &Fix, p: usize, r: &str, path: &str) -> R<bool> {
        says(
            "The ref is a model ref if the last page was fully read and no row has the file's \
             full path.",
        );
        let id = self.w.ids[fix.patches[p].fix].clone();
        let pattern = name_pattern(base(path));
        let mut rows = Changes::new();
        let mut cursor: Option<String> = None;
        let whole = loop {
            let mut subs = vec![
                ("FIX_COMMIT", One(id.as_str())),
                ("REF", One(r)),
                ("FILE_NAME", One(&pattern)),
            ];
            let label = match &cursor {
                Some(c) => {
                    subs.push(("CURSOR", One(c)));
                    "changed-next"
                }
                None => "changed",
            };
            let Ok(a) = self.call(label, subs)? else {
                break false;
            };
            let o = &a.env["results"];
            for c in o["changes"].as_array().into_iter().flatten() {
                rows.push((text(&c["status"]), text(&c["path"])));
            }
            cursor = o["cursor"].as_str().map(String::from);
            if cursor.is_none() {
                break a.cut.is_none() && a.one.is_empty() && a.every.is_none();
            }
        };
        Ok(whole && rows.iter().all(|(_, x)| x != path))
    }

    /// Step 2's model refs of patch `p`, whose fix commit is in `holders`.
    fn find_models(&mut self, fix: &Fix, p: usize, holders: &BTreeSet<String>) -> R<()> {
        says(
            "Take a ref whose `commit` is the fix commit. If there is none, try up to 10 refs \
             from call `contains`",
        );
        let id = &self.w.ids[fix.patches[p].fix];
        let on_it = self.refs.iter().find(|r| self.tips[*r] == *id).cloned();
        for f in &fix.patches[p].files {
            let mut model = on_it.clone();
            if model.is_none() {
                for r in holders.iter().take(10) {
                    if self.as_fixed(fix, p, r, f)? {
                        model = Some(r.clone());
                        break;
                    }
                }
            }
            match model {
                Some(r) => {
                    self.models.insert((p, f.clone()), r);
                }
                None => {
                    says("Say so: the fixed file may have the old text too.");
                    self.lines.insert(format!("no model ref for {f}"));
                }
            }
        }
        Ok(())
    }

    /// Rule 3 for `t`, which is a change's `-` lines alone if `bare`.
    fn shared(&mut self, t: &str, bare: bool) -> R<bool> {
        says("The `-` lines alone are shared if any file on a model ref has them.");
        says("A longer text is shared if a chosen file on its model ref has it.");
        let s = self.search(t)?;
        let has = |(k, r): (&(usize, String), &String)| {
            let at = s.paths(r);
            if bare {
                !at.is_empty()
            } else {
                at.contains(&k.1)
            }
        };
        Ok(self.models.iter().any(has))
    }

    /// The old text of `h`, and the shared texts that were made longer.
    fn old_text(&mut self, h: &Change) -> R<(Old, Vec<String>)> {
        says("**The old text** of a change is its `-` lines alone.");
        says("add one unchanged line on each side and try again.");
        says(
            "Start with one unchanged line on each side if the change has no `-` lines, or if \
             its file has no model ref.",
        );
        says("1. It has a line of at least 12 characters, not counting whitespace at its ends.");
        says("2. It is not a part of the same lines as they read after the fix.");
        let mut shorter = Vec::new();
        if h.run.is_empty() {
            return Ok((Old::CannotSearch, shorter));
        }
        says("If the `-` lines alone have no such part, the change cannot be searched.");
        if h.texts(0)
            .is_some_and(|(old, new)| plain(&old, &new).is_none())
        {
            return Ok((Old::CannotSearch, shorter));
        }
        let has_model = self.models.contains_key(&(h.patch, h.file.clone()));
        let start = usize::from(h.only_adds() || !has_model);
        let (mut long, mut apart, mut fit) = (false, false, false);
        for ctx in start.. {
            let Some((old, new)) = h.texts(ctx) else {
                break;
            };
            let Some(old) = plain(&old, &new) else {
                (long, apart, fit) = (false, false, false);
                continue;
            };
            (long, apart, fit) = (long_line(&old), !new.contains(old.as_str()), fits(&old));
            if long && apart && fit {
                if !self.shared(&old, ctx == 0)? {
                    return Ok((Old::Text(old), shorter));
                }
                shorter.push(old);
            }
        }
        says("- The change only adds lines, and rule 2 fails: nothing was replaced.");
        says("- Only rule 3 fails: every ref with a row of this text is Not covered:");
        says(
            "- Else the change cannot be searched. Every ref without other old text is Not covered:",
        );
        let last = if h.only_adds() && !apart {
            Old::Nothing
        } else if long && apart && fit {
            Old::Shared(shorter.pop().unwrap())
        } else {
            Old::CannotSearch
        };
        Ok((last, shorter))
    }
}

/// Steps 1 and up on `w`, with `hook` before every call.
fn follow(w: &World, fix: &Fix, hook: Hook) -> Result<Report, String> {
    let mut c = Check {
        w,
        text_only: fix.text_only,
        hook,
        attempt: 0,
        pin: None,
        lines: BTreeSet::new(),
        refs: Vec::new(),
        tips: BTreeMap::new(),
        searched: BTreeMap::new(),
        models: Models::new(),
        made: Vec::new(),
    };
    // Step 1.
    let mut all: Vec<Change> = Vec::new();
    for (n, p) in fix.patches.iter().enumerate() {
        let subs = vec![
            ("PARENT_COMMIT", One(w.ids[p.parent].as_str())),
            ("FIX_COMMIT", One(w.ids[p.fix].as_str())),
        ];
        let Ok(Ok(a)) = c.call("patch", subs) else {
            panic!("no patch");
        };
        assert!(a.cut.is_none(), "the patch is cut");
        for row in a.env["results"]["changes"].as_array().unwrap() {
            let file = text(&row["path"]);
            if !p.files.contains(&file) {
                continue;
            }
            assert!(row.get("cut_lines").is_none() && row.get("cut_line_bytes").is_none());
            // Not `lines()`, which takes a carriage return away.
            says("Keep all other whitespace.");
            says("leave out lines that start with `\\`.");
            let body = row["patch"].as_str().unwrap_or("");
            let mut hunks: Vec<Vec<(char, String)>> = Vec::new();
            for l in body.strip_suffix('\n').unwrap_or(body).split('\n') {
                match l.chars().next() {
                    Some('@') => hunks.push(Vec::new()),
                    Some('\\') => {}
                    Some(k) => hunks.last_mut().unwrap().push((k, l[1..].to_string())),
                    None => assert!(body.is_empty(), "an empty patch line"),
                }
            }
            if hunks.is_empty() {
                hunks.push(Vec::new());
            }
            all.extend(hunks.iter().flat_map(|h| changes(n, &file, h)));
        }
    }
    says("After 3 tries, stop. Give no table, and say:");
    for attempt in 1..=3 {
        c.attempt = attempt;
        c.pin = None;
        c.lines.clear();
        c.tips.clear();
        c.searched.clear();
        c.models.clear();
        if let Ok(r) = attempt_once(&mut c, fix, &all) {
            return Ok(r);
        }
    }
    Err(skill().quote("The check did not finish."))
}

fn attempt_once(c: &mut Check, fix: &Fix, all: &[Change]) -> R<Report> {
    // Step 2.
    let pending = c.list(fix)?;
    let mut contains: Vec<BTreeSet<String>> = Vec::new();
    for (n, p) in fix.patches.iter().enumerate() {
        let id = c.w.ids[p.fix].clone();
        let a = c.call("contains", vec![("FIX_COMMIT", One(&id))])?;
        let a = a.unwrap_or_else(|e| panic!("contains: {e}"));
        if a.cut.is_some() {
            c.lines
                .insert("not known which refs contain the fix commit".into());
        }
        let refs = a.env["results"]["refs"].as_array().unwrap();
        let holders = refs.iter().map(|r| text(&r["name"])).collect();
        c.find_models(fix, n, &holders)?;
        contains.push(holders);
    }

    // Step 3.
    let names: BTreeSet<String> = all.iter().map(|h| base(&h.file).to_string()).collect();
    let mut old_hits: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // Why a ref's old searches are short: the first reason stays.
    let mut old_short: BTreeMap<String, String> = BTreeMap::new();
    let mut everywhere = None;
    let mut new_short: BTreeSet<String> = BTreeSet::new();
    // Per change, where its new text is.
    let mut new_rows: Vec<Sweep> = Vec::new();
    let mut removed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut any_old = false;
    for h in all {
        let (old, shorter) = c.old_text(h)?;
        any_old |= old != Old::Nothing;
        let mut searched = shorter.clone();
        let alone = h.alone().filter(|t| old != Old::Text(t.clone()));
        searched.extend(alone.clone());
        match &old {
            Old::Text(t) => {
                for row in c.search(t)?.rows {
                    let at = format!("{}:{}", text(&row["path"]), row["line"]);
                    old_hits.entry(text(&row["ref"])).or_default().insert(at);
                }
                searched.push(t.clone());
            }
            Old::Nothing => {
                c.lines
                    .insert(format!("not searched: lines added in {}", h.file));
            }
            Old::Shared(t) => {
                for row in c.search(t)?.rows {
                    let why = "the fixed file has this text too";
                    old_short.entry(text(&row["ref"])).or_insert(why.into());
                }
                searched.push(t.clone());
            }
            Old::CannotSearch => {
                everywhere = Some(format!("a change in {} could not be searched", h.file));
            }
        }
        for t in searched {
            old_short.extend(c.search(&t)?.short);
        }
        says(
            "**Keep the rows of each shared text that you made longer.** If a file with a chosen \
             file's name has more rows of it than every chosen file has \
             on its model ref, that ref is Not covered:",
        );
        for t in shorter {
            let s = c.search(&t)?;
            let count = |r: &str, f: &str| s.on(r).filter(|x| x["path"] == f).count();
            let most = c.models.iter().map(|((_, f), r)| count(r, f)).max();
            for row in &s.rows {
                let (r, path) = (text(&row["ref"]), text(&row["path"]));
                if names.contains(base(&path)) && Some(count(&r, &path)) > most {
                    let why = format!("shorter old text at {path}:{}", row["line"]);
                    old_short.entry(r).or_insert(why);
                }
            }
        }
        match h.new_text() {
            Some(new) => {
                let s = c.search(&new)?;
                new_short.extend(s.short.keys().cloned());
                new_rows.push(s);
            }
            None => {
                c.lines.insert(format!("new text not searched: {}", h.file));
                new_rows.push(Sweep::default());
            }
        }
        says(
            "**Search the `-` lines alone too, whenever you made them longer**, unless they are \
             only whitespace. A row in a file with a chosen file's name is a **removed line** if \
             the ref has no new text of this change; where it has, an old copy may go unnamed.",
        );
        if let Some(t) = alone {
            let new = new_rows.last().unwrap().clone();
            for row in c.search(&t)?.rows {
                let (r, path) = (text(&row["ref"]), text(&row["path"]));
                if names.contains(base(&path)) && new.on(&r).next().is_none() {
                    let at = format!("{path}:{}", row["line"]);
                    removed.entry(r).or_default().insert(at);
                }
            }
        }
    }

    // Step 4.
    let mut listing: Vec<Sweep> = Vec::new();
    for name in &names {
        let mut s = c.sweep("files", "files-part", "FILE_NAME", &name_pattern(name))?;
        s.rows.retain(|x| base(&text(&x["path"])) == name);
        listing.push(s);
    }
    let mut rows = BTreeMap::new();
    let mut unknown = Vec::new();
    let not_covered = |why: String| Row {
        state: NotCovered,
        no: 0,
        why,
        contains: None,
    };
    for (r, why) in pending {
        rows.insert(r, not_covered(why));
    }
    let missing: Vec<String> = fix
        .expected
        .iter()
        .filter(|r| !c.refs.contains(r) && !rows.contains_key(*r))
        .cloned()
        .collect();
    if !missing.is_empty() {
        says("Then send call `files` again with these names in `refs`:");
        let name = name_pattern(names.first().unwrap());
        let subs = vec![("FILE_NAME", One(&name)), ("REF_NAMES", Many(&missing))];
        let a = c.call("files-part", subs)?;
        let a = a.unwrap_or_else(|e| panic!("files-part: {e}"));
        for s in a.env["skipped"].as_array().unwrap() {
            let Some(r) = s["scope"]["ref"].as_str() else {
                continue;
            };
            match s["reason"].as_str().unwrap() {
                "unknown_ref" => unknown.push(r.to_string()),
                why => {
                    rows.insert(r.to_string(), not_covered(why.to_string()));
                }
            }
        }
    }

    // Step 5.
    says("- **Old text:** `found` if an old text that is not shared has a row here, else `none`.");
    says("- **New text:** `found` if any new text has a row here, else `none`.");
    says(
        "- **Old searches:** `full` if every search for an old text was fully read here and step \
         3 does not say Not covered, else `short`.",
    );
    says(
        "- **Chosen files:** `not read` if a file with a chosen file's name has `\"searchable\": \
         false` here, or call `files` was not fully read here. Else `read`.",
    );
    let join = |s: &BTreeSet<String>| s.iter().cloned().collect::<Vec<_>>().join(", ");
    for r in c.refs.clone() {
        let new_at: BTreeSet<String> = new_rows.iter().flat_map(|s| s.paths(&r)).collect();
        let mut unread = None;
        for l in &listing {
            if let Some(why) = l.short.get(&r) {
                unread = Some(why.clone());
            }
            if let Some(f) = l.on(&r).find(|f| f["searchable"] == false) {
                unread = Some(format!("{} ({})", text(&f["path"]), text(&f["reason"])));
            }
        }
        let short = old_short.get(&r).or(everywhere.as_ref());
        let yes = |b: bool, y: &'static str, n: &'static str| if b { y } else { n };
        let (no, state) = skill().state(&[
            yes(old_hits.contains_key(&r), "found", "none"),
            yes(new_at.is_empty(), "none", "found"),
            yes(short.is_some(), "short", "full"),
            yes(unread.is_some(), "not read", "read"),
        ]);
        // Of the patch that this ref contains, or else has most of.
        let count = |p: usize| {
            let of_p = all.iter().zip(&new_rows).filter(|(h, _)| h.patch == p);
            let n = of_p.clone().count();
            (of_p.filter(|(_, s)| s.on(&r).next().is_some()).count(), n)
        };
        let holder = (0..fix.patches.len()).rfind(|p| contains[*p].contains(&r));
        let id = holder.map(|p| c.w.ids[fix.patches[p].fix].clone());
        says(
            "Say \"new text not fully searched\" and name chosen files that were not read, if so.",
        );
        let mut why = match no {
            1 | 2 => {
                let mut why = format!("old text at {}", join(&old_hits[&r]));
                if !new_at.is_empty() {
                    why += &format!("; new text in {}", join(&new_at));
                }
                if let Some(u) = &unread {
                    why += &format!("; not read: {u}");
                }
                why
            }
            3 => short.unwrap().clone(),
            4 => unread.clone().unwrap(),
            _ => {
                let p = holder.or((0..fix.patches.len()).max_by_key(|p| count(*p).0));
                let (k, n) = count(p.unwrap());
                let at = join(&new_at);
                says(
                    "or else of the patch it has most of. `<FILES>` is \"no file\" if nothing was",
                );
                let mut quote = skill().quote("Check by hand.");
                if !any_old {
                    let none = "There was no old text to search.";
                    says(&format!(
                        "If no change had an old text, write \"{none}\" in place of the first"
                    ));
                    let first = "The old text was not found.";
                    assert!(quote.contains(first));
                    quote = quote.replace(first, none);
                }
                quote
                    .replace("<K>", &k.to_string())
                    .replace("<N>", &n.to_string())
                    .replace("<FILES>", if at.is_empty() { "no file" } else { &at })
                    .replace("<CONTAINS>", id.as_deref().unwrap_or("none"))
            }
        };
        if let Some(at) = removed.get(&r) {
            says("For Not covered, also give its removed lines and new text.");
            let still = "`<PATH>:<LINE>`: a line that the fix removed is still there.";
            let head = if no < 3 { "Also at" } else { "Look first at" };
            says(&format!("add: \"{head} {still}\""));
            let stop = if no < 4 { "." } else { "" };
            let line = still.replace("<PATH>:<LINE>", &join(at));
            why += &format!("{stop} {head} {line}");
        }
        if new_short.contains(&r) && state != NotCovered {
            why += "; new text not fully searched";
        }
        let row = Row {
            state,
            no,
            why,
            contains: id,
        };
        rows.insert(r, row);
    }
    Ok(Report {
        rows,
        lines: std::mem::take(&mut c.lines),
        unknown,
        models: std::mem::take(&mut c.models),
        made: std::mem::take(&mut c.made),
        tries: c.attempt,
    })
}

/// Follow the recipe and compare every ref with how it was built.
fn check_with(w: &World, fix: &Fix, hook: Hook) -> Report {
    let r = follow(w, fix, hook).unwrap_or_else(|e| panic!("{e}"));
    let got: BTreeMap<&str, State> = r.rows.iter().map(|(n, r)| (n.as_str(), r.state)).collect();
    let want: BTreeMap<&str, State> = w.want.iter().map(|(n, s)| (n.as_str(), *s)).collect();
    assert_eq!(got, want, "\n{:#?}", r.rows);
    r
}

fn check(w: &World, fix: &Fix) -> Report {
    check_with(w, fix, &mut |_, _, _| {})
}

// ---------------------------------------------------------------- the texts

const LOAD_OLD: &str = "    record = store.get(name)";
const LOAD_NEW: &str = "    record = store.get(name, strict=True)";
const LOAD_ALT: &str = "    entry = db.fetch(name)";
const TEST_OLD: &str = "    if token != expected:";
const TEST_NEW: &str = "    if not hmac.compare_digest(token, expected):";
/// The same flaw in other words.
const TEST_ALT: &str = "    if given != wanted:";

/// `src/auth.py`, with the two lines a fix may change.
fn auth(load: &str, test: &str) -> String {
    format!(
        "import hmac\nimport store\n\ndef load_user(name):\n    key = prepare(name)\n{load}\n    \
         return record\n\ndef audit(event):\n    line = render(event)\n    journal.append(line)\n    \
         journal.flush()\n    return line\n\ndef check_token(user, token):\n    expected = \
         user.token\n{test}\n        raise PermissionDenied()\n    return user\n\ndef \
         close(session):\n    session.clear()\n    return None\n"
    )
}

/// The one-line fix, its refs `v1` (before) and `v2` (the fix), both by
/// construction what they are called.
fn one_line() -> (Repo, Fix) {
    let mut r = Repo::default();
    let old = r.on(
        "refs/tags/v1",
        &[],
        &[("src/auth.py", &auth(LOAD_OLD, TEST_OLD))],
        Exposed,
    );
    let new = r.on(
        "refs/tags/v2",
        &[old],
        &[("src/auth.py", &auth(LOAD_OLD, TEST_NEW))],
        ByHand,
    );
    (r, fix(vec![patch(old, new, &["src/auth.py"])]))
}

// ---------------------------------------------------------------- the cases

/// `v1` before and `v2` after a fix of two separate lines.
fn two_lines() -> (Repo, Fix) {
    let mut r = Repo::default();
    let old = r.on(
        "refs/tags/v1",
        &[],
        &[("src/auth.py", &auth(LOAD_OLD, TEST_OLD))],
        Exposed,
    );
    let new = r.on(
        "refs/tags/v2",
        &[old],
        &[("src/auth.py", &auth(LOAD_NEW, TEST_NEW))],
        ByHand,
    );
    (r, fix(vec![patch(old, new, &["src/auth.py"])]))
}

#[test]
fn a_second_old_copy_is_both_with_both_paths() {
    let (mut r, fix) = one_line();
    let (old, new) = (auth(LOAD_OLD, TEST_OLD), auth(LOAD_OLD, TEST_NEW));
    r.on(
        "refs/heads/vendored",
        &[1],
        &[("src/auth.py", &new), ("vendor/login.py", &old)],
        Both,
    );
    let w = r.serve(Budgets::default());
    let got = check(&w, &fix);
    let row = &got.rows["refs/heads/vendored"];
    assert!(row.why.contains("vendor/login.py:17"), "{}", row.why);
    assert!(row.why.contains("new text in src/auth.py"), "{}", row.why);
    assert!(row.contains.is_some());
}

/// The fix undone, in four ways. Each ref contains the fix commit.
#[test]
fn an_undone_fix_shows_the_old_code() {
    let (mut r, fix) = one_line();
    let old = auth(LOAD_OLD, TEST_OLD);
    let near = old.replace("    return user\n", "    return user.session\n");
    let near = near.replace(
        "def check_token(user, token):",
        "def check_token(user, token, ip):",
    );
    let again = auth(LOAD_OLD, TEST_NEW)
        + "\ndef check_admin(user, token):\n    expected = user.token\n"
        + TEST_OLD
        + "\n        raise PermissionDenied()\n    return user.admin\n";
    r.on("refs/heads/exact", &[1], &[("src/auth.py", &old)], Exposed);
    r.on(
        "refs/heads/line-near-it-changed",
        &[1],
        &[("src/auth.py", &near)],
        Exposed,
    );
    let both = near
        .replace("expected = user.token\n", "expected = user.token()\n")
        .replace("raise PermissionDenied()", "raise PermissionDenied(user)");
    r.on(
        "refs/heads/both-neighbours-changed",
        &[1],
        &[("src/auth.py", &both)],
        Exposed,
    );
    r.on(
        "refs/heads/in-a-second-function",
        &[1],
        &[("src/auth.py", &again)],
        Both,
    );
    let w = r.serve(Budgets::default());
    let got = check(&w, &fix);
    for (name, row) in &got.rows {
        assert_eq!(row.contains.is_some(), name != "refs/tags/v1", "{name}");
    }
}

/// A JavaScript parser whose fix replaces a bare `} else {`.
fn parser(line: &str) -> String {
    format!(
        "function parse(chain, value, options) {{\n    for (var i = chain.length; i > 0; --i) {{\n        \
         var root = chain[i - 1];\n        if (root === '[]') {{\n            leaf = \
         [].concat(value);\n{line}\n            leaf = Object.create(null);\n            \
         leaf[root] = value;\n        }}\n    }}\n    return leaf;\n}}\n\nfunction pick(a) \
         {{\n        if (a) {{\n            return first(a);\n        }} else {{\n            \
         return second(a);\n        }}\n}}\n"
    )
}
const ELSE_OLD: &str = "        } else {";
const ELSE_NEW: &str = "        } else if (root !== '__proto__') {";

/// The changed line alone is everywhere, so the text needs its neighbours.
/// `test/parse.js` has the patched file's name and the fix leaves it alone.
#[test]
fn a_common_changed_line_is_no_false_undone_fix() {
    let test = "it('parses', function () {\n    expect(parse('a=b')).to.eql({ a: 'b' });\n});\n";
    let mut r = Repo::default();
    let old = r.on(
        "refs/tags/v1",
        &[],
        &[("lib/parse.js", &parser(ELSE_OLD)), ("test/parse.js", test)],
        Exposed,
    );
    let new = r.on(
        "refs/tags/v2",
        &[old],
        &[("lib/parse.js", &parser(ELSE_NEW)), ("test/parse.js", test)],
        ByHand,
    );
    // Later work on the fixed line, with the same bare line in it.
    let later = parser(ELSE_NEW)
        + "\nfunction last(b) {\n        if (b) {\n            return third(b);\n        } else {\n            \
           return fourth(b);\n        }\n}\n";
    r.on(
        "refs/tags/v3",
        &[new],
        &[("lib/parse.js", &later), ("test/parse.js", test)],
        ByHand,
    );
    r.on(
        "refs/heads/renamed",
        &[old],
        &[
            ("lib/parse.js", &parser(ELSE_OLD).replace("leaf", "obj")),
            ("test/parse.js", test),
        ],
        ByHand,
    );
    let w = r.serve(Budgets::default());
    check(&w, &fix(vec![patch(old, new, &["lib/parse.js"])]));
}

/// Two functions that share the changed line and `same` lines on each side
/// of it. The fix changes the first one only.
fn twins(same: usize, first: &str) -> String {
    let near = [
        "    total = amount(order)",
        "    limit = quota(order)",
        "    check = rules(order)",
    ];
    let after = [
        "        reject(order, reason)",
        "    ship(order, total)",
        "    log(order, total)",
    ];
    let one = |name: &str, line: &str| {
        let mut l = vec![format!("def {name}(order):")];
        for i in (0..3).rev() {
            let own = if i < same { "" } else { name };
            l.push(format!("{}{own}", near[i]));
        }
        l.push(line.to_string());
        for (i, a) in after.iter().enumerate() {
            let own = if i < same { "" } else { name };
            l.push(format!("{a}{own}"));
        }
        l.join("\n") + "\n\n\n\n\n\n\n\n"
    };
    one("retail", first) + &one("partner", TWIN_OLD)
}
const TWIN_OLD: &str = "    if total > limit:";
const TWIN_NEW: &str = "    if total >= limit or total < 0:";

/// The fixed file still has the old text in another function. The recipe
/// must notice, take more lines, and not call the fixed ref undone.
#[test]
fn a_text_that_the_fix_itself_keeps_is_made_longer() {
    let (old_text, new_text) = (twins(1, TWIN_OLD), twins(1, TWIN_NEW));
    let mut r = Repo::default();
    let old = r.on("refs/tags/v1", &[], &[("order.py", &old_text)], Exposed);
    let new = r.on("refs/tags/v2", &[old], &[("order.py", &new_text)], ByHand);
    r.on(
        "refs/tags/v3",
        &[new],
        &[("order.py", &new_text), ("README", "Orders\n")],
        ByHand,
    );
    r.on(
        "refs/heads/undone",
        &[new],
        &[("order.py", &old_text), ("README", "Orders\n")],
        Exposed,
    );
    // Undone, and the second line above it is new: only the shorter text
    // is still there, once more than in the fixed file.
    let near = old_text.replacen("quota(order)retail", "quota(order, now)", 1);
    assert_ne!(near, old_text);
    r.on(
        "refs/heads/undone-and-near-it-changed",
        &[new],
        &[("order.py", &near)],
        NotCovered,
    );
    // A third function has the shorter text.
    let third = twins(1, TWIN_OLD).replace("partner", "export");
    let third = new_text.clone() + third.split_once("def export").unwrap().1;
    r.on(
        "refs/heads/old-code-in-a-third-function",
        &[new],
        &[("order.py", &third)],
        NotCovered,
    );
    r.on(
        "refs/heads/copied",
        &[old],
        &[("order.py", &new_text)],
        ByHand,
    );
    let w = r.serve(Budgets::default());
    let got = check(&w, &fix(vec![patch(old, new, &["order.py"])]));
    let why = &got.rows["refs/heads/old-code-in-a-third-function"].why;
    assert!(why.starts_with("shorter old text at order.py:"), "{why}");
}

/// All 3 unchanged lines on each side are shared too: no text can tell the
/// two functions apart, so a ref that has the text is not judged by it.
#[test]
fn a_text_that_no_line_tells_apart_is_not_covered() {
    let file = |load: &str, order: &str| auth(load, TEST_OLD) + "\n\n\n\n\n" + &twins(3, order);
    let mut r = Repo::default();
    let old = r.on(
        "refs/tags/v1",
        &[],
        &[("app.py", &file(LOAD_OLD, TWIN_OLD))],
        Exposed,
    );
    let new = r.on(
        "refs/tags/v2",
        &[old],
        &[("app.py", &file(LOAD_NEW, TWIN_NEW))],
        NotCovered,
    );
    // A backport that lacks exactly the change that cannot be told.
    r.on(
        "refs/heads/partial",
        &[old],
        &[("app.py", &file(LOAD_NEW, TWIN_OLD))],
        NotCovered,
    );
    let w = r.serve(Budgets::default());
    let got = check(&w, &fix(vec![patch(old, new, &["app.py"])]));
    let shared = "the fixed file has this text too";
    assert_eq!(got.rows["refs/tags/v2"].why, shared);
    let why = &got.rows["refs/heads/partial"].why;
    let look = format!("{shared}. Look first at `app.py:");
    assert!(why.starts_with(&look), "{why}");
}

/// Each release line has its own text for the same fix.
#[test]
fn release_lines_with_different_text_are_judged_together() {
    let v2 = |t: &str| auth(LOAD_ALT, t).replace("user.token", "user.secret()");
    let (alt_old, alt_new) = (TEST_ALT, "    if not same_bytes(given, wanted):");
    let mut r = Repo::default();
    let old2 = r.on(
        "refs/tags/v2.0",
        &[],
        &[("src/auth.py", &v2(alt_old))],
        Exposed,
    );
    let new2 = r.on(
        "refs/tags/v2.1",
        &[old2],
        &[("src/auth.py", &v2(alt_new))],
        ByHand,
    );
    let old3 = r.on(
        "refs/tags/v3.0",
        &[old2],
        &[("src/auth.py", &auth(LOAD_OLD, TEST_OLD))],
        Exposed,
    );
    let new3 = r.on(
        "refs/tags/v3.1",
        &[old3],
        &[("src/auth.py", &auth(LOAD_OLD, TEST_NEW))],
        ByHand,
    );
    r.at("refs/heads/support/2", old2, Exposed);
    let w = r.serve(Budgets::default());
    let (two, three) = (
        patch(old2, new2, &["src/auth.py"]),
        patch(old3, new3, &["src/auth.py"]),
    );
    check(&w, &fix(vec![two, three.clone()]));
    // Without the other line's patch its refs cannot be told apart.
    let only = follow(&w, &fix(vec![three]), &mut |_, _, _| {}).unwrap();
    assert_eq!(only.rows["refs/tags/v2.0"].state, ByHand);
    assert_eq!(only.rows["refs/tags/v2.1"].state, ByHand);
}

/// An older line's fix is smaller, and a ref of the newer line has only that
/// half. What it lacks is judged by its own line's patch.
#[test]
fn a_patch_of_another_release_line_hides_nothing() {
    let f = |l: &str, t: &str| auth(l, t);
    let one = |t: &str| "import hmac\n".to_string() + f("", t).split_once("def audit").unwrap().1;
    let mut r = Repo::default();
    let old1 = r.on("refs/tags/v1.0", &[], &[("a.py", &one(TEST_OLD))], Exposed);
    let new1 = r.on(
        "refs/tags/v1.1",
        &[old1],
        &[("a.py", &one(TEST_NEW))],
        ByHand,
    );
    let old2 = r.on(
        "refs/tags/v2.0.0",
        &[old1],
        &[("a.py", &f(LOAD_OLD, TEST_OLD))],
        Exposed,
    );
    let half = [
        ("a.py", f(LOAD_ALT, TEST_NEW)),
        ("a.py", f(LOAD_OLD, TEST_NEW)),
    ];
    for (i, want) in [(0, ByHand), (1, Both)] {
        let name = format!("refs/tags/v2.0.{}", i + 1);
        r.on(&name, &[old2, new1], &[(half[i].0, &half[i].1)], want);
    }
    let new2 = r.on(
        "refs/tags/v2.1",
        &[old2],
        &[("a.py", &f(LOAD_NEW, TEST_NEW))],
        ByHand,
    );
    let w = r.serve(Budgets::default());
    let patches = vec![patch(old1, new1, &["a.py"]), patch(old2, new2, &["a.py"])];
    check(&w, &fix(patches));
}

/// One line's old text is ordinary code in the other line's fixed file.
#[test]
fn an_old_text_that_another_lines_fixed_file_has_is_made_longer() {
    let (one_old, one_new) = (auth(LOAD_OLD, TEST_ALT), auth(LOAD_NEW, TEST_ALT));
    let two = |t: &str| {
        let other = format!("\ndef peek(name):\n    log(name)\n{LOAD_OLD}\n    return None\n");
        auth(LOAD_ALT, t) + &other
    };
    let mut r = Repo::default();
    let old1 = r.on("refs/tags/v1.0", &[], &[("a.py", &one_old)], Exposed);
    let new1 = r.on("refs/tags/v1.1", &[old1], &[("a.py", &one_new)], ByHand);
    let old2 = r.on(
        "refs/tags/v2.0",
        &[old1],
        &[("a.py", &two(TEST_OLD))],
        Exposed,
    );
    let new2 = r.on(
        "refs/tags/v2.1",
        &[old2],
        &[("a.py", &two(TEST_NEW))],
        ByHand,
    );
    let w = r.serve(Budgets::default());
    let patches = vec![patch(old1, new1, &["a.py"]), patch(old2, new2, &["a.py"])];
    check(&w, &fix(patches));
}

/// Hunks that only add and only take out lines, in one fix.
#[test]
fn add_only_and_delete_only_hunks_work() {
    let file = |guard: &str, dump: &str| {
        auth(LOAD_ALT, TEST_ALT)
            .replace(
                "    key = prepare(name)\n",
                &format!("    key = prepare(name)\n{guard}"),
            )
            .replace(
                "    session.clear()\n",
                &format!("    session.clear()\n{dump}"),
            )
    };
    let (guard, dump) = ("    require_name(key)\n", "    print(session.secret)\n");
    let mut r = Repo::default();
    let old = r.on(
        "refs/tags/v1",
        &[],
        &[("src/auth.py", &file("", dump))],
        Exposed,
    );
    let new = r.on(
        "refs/tags/v2",
        &[old],
        &[("src/auth.py", &file(guard, ""))],
        ByHand,
    );
    r.on(
        "refs/heads/guard-only",
        &[old],
        &[("src/auth.py", &file(guard, dump))],
        Both,
    );
    r.on(
        "refs/heads/dump-only",
        &[old],
        &[("src/auth.py", &file("", ""))],
        Both,
    );
    let w = r.serve(Budgets::default());
    check(&w, &fix(vec![patch(old, new, &["src/auth.py"])]));
}

/// Lines added at the end of a file have no old text, and the report says so.
#[test]
fn lines_only_added_at_the_end_of_a_file_replaced_nothing() {
    let old_text = auth(LOAD_OLD, TEST_OLD);
    let new_text = old_text.clone() + "\nregister(check_token)\n";
    let mut r = Repo::default();
    let old = r.on("refs/tags/v1", &[], &[("src/auth.py", &old_text)], ByHand);
    let new = r.on(
        "refs/tags/v2",
        &[old],
        &[("src/auth.py", &new_text)],
        ByHand,
    );
    let w = r.serve(Budgets::default());
    let got = check(&w, &fix(vec![patch(old, new, &["src/auth.py"])]));
    let line = "not searched: lines added in src/auth.py";
    assert!(got.lines.contains(line), "{:?}", got.lines);
}

/// More than 50 refs, each with a binary file: `skipped[]` overflows while
/// the answers are complete, and nothing is asked again.
#[test]
fn more_than_fifty_refs_with_path_only_files_keep_their_states() {
    let (mut r, fix) = one_line();
    let kinds = [
        (auth(LOAD_OLD, TEST_OLD), Exposed),
        (auth(LOAD_OLD, TEST_NEW), ByHand),
        (auth(LOAD_OLD, TEST_ALT), ByHand),
    ];
    for i in 0..60 {
        let (body, want) = &kinds[i % 3];
        let mut list = files(&[("src/auth.py", body)]);
        list.push(("logo.png".into(), format!("\0{i}").into_bytes()));
        let c = r.commit_raw(&[0], list);
        r.at(&format!("refs/heads/b{i:02}"), c, *want);
    }
    let w = r.serve(Budgets::default());
    let got = check(&w, &fix);
    assert!(
        got.lines.contains("more entries not listed"),
        "{:?}",
        got.lines
    );
    assert!(
        !got.made.iter().any(|l| l.ends_with("-part")),
        "{:?}",
        got.made
    );
}

/// No ref is on the fix commit, and the comparison is not fully read: the ref
/// is no model ref. A plain file name is the control.
#[test]
fn a_comparison_that_stays_short_gives_no_model_ref() {
    for (name, whole) in [("notes.txt", true), ("\"note\\377.txt\"", false)] {
        let mut r = Repo::default();
        let (old_text, new_text) = (auth(LOAD_OLD, TEST_OLD), auth(LOAD_OLD, TEST_NEW));
        let old = r.on("refs/tags/v1", &[], &[("src/auth.py", &old_text)], Exposed);
        let new = r.commit(&[old], &[("src/auth.py", &new_text)]);
        let mut later = files(&[("src/auth.py", &new_text)]);
        later.push((name.to_string(), b"note\n".to_vec()));
        let tip = r.commit_raw(&[new], later);
        r.at("refs/heads/main", tip, ByHand);
        let w = r.serve(Budgets::default());
        let got = check(&w, &fix(vec![patch(old, new, &["src/auth.py"])]));
        assert_eq!(!got.models.is_empty(), whole, "{name}");
        let told = got.lines.contains("no model ref for src/auth.py");
        assert_eq!(told, !whole, "{:?}", got.lines);
    }
}

/// The comparison has several pages, and only the last one says that the
/// patched file changed.
#[test]
fn a_comparison_in_pages_is_read_to_the_end() {
    let with = |main: &str, note: &str| {
        let mut l = files(&[("src/auth.py", main)]);
        for i in 0..30 {
            let path = format!("cases/{i:02}/auth.py");
            l.push((path, format!("{note} {i}\n").into_bytes()));
        }
        l
    };
    let new_text = auth(LOAD_OLD, TEST_NEW);
    let mut r = Repo::default();
    let old = r.commit_raw(&[], with(&auth(LOAD_OLD, TEST_OLD), "case"));
    r.at("refs/tags/v1", old, Exposed);
    let new = r.commit_raw(&[old], with(&new_text, "case"));
    let later = new_text.replace("session.clear()", "session.close()");
    let tip = r.commit_raw(&[new], with(&later, "the case"));
    r.at("refs/heads/main", tip, ByHand);
    let w = r.serve(Budgets {
        response_bytes: 5_500,
        ..Budgets::default()
    });
    let got = check(&w, &fix(vec![patch(old, new, &["src/auth.py"])]));
    assert!(got.made.contains(&"changed-next".to_string()));
    assert!(got.models.is_empty(), "{:?}", got.models);
}

/// The words for a ref without old text.
#[test]
fn a_rewritten_fix_says_what_was_found_and_names_the_commit() {
    let (mut r, fix) = two_lines();
    let rewritten = auth(LOAD_NEW, "    if not same_bytes(given, wanted):");
    r.on(
        "refs/heads/main",
        &[1],
        &[("src/auth.py", &rewritten)],
        ByHand,
    );
    let w = r.serve(Budgets::default());
    let got = check(&w, &fix);
    let row = &got.rows["refs/heads/main"];
    assert_eq!(row.no, 5);
    let words = format!(
        "**Check by hand.** The old text was not found. This does not show that the fix is there. \
         New text found: `1` of `2` changes, in `src/auth.py`; it may be older than the fix. Fix commit: `{}`.",
        w.ids[1]
    );
    assert_eq!(row.why, words);
}

/// The patched file is stored by path only on some refs.
#[test]
fn a_patched_file_that_was_not_read_is_not_covered() {
    let (mut r, fix) = one_line();
    let new = auth(LOAD_OLD, TEST_NEW).into_bytes();
    let binary = |text: &str| [b"\0".as_slice(), text.as_bytes()].concat();
    // The fix is in a copy, and the patched file cannot be read.
    let unread = r.commit_raw(
        &[1],
        vec![
            ("src/auth.py".into(), binary(&auth(LOAD_OLD, TEST_OLD))),
            ("lib/login.py".into(), new.clone()),
        ],
    );
    r.at("refs/heads/unread", unread, NotCovered);
    // Old code found elsewhere wins, and the unread file is still named.
    let found = r.commit_raw(
        &[1],
        vec![
            ("src/auth.py".into(), binary("x")),
            ("lib/login.py".into(), auth(LOAD_OLD, TEST_OLD).into_bytes()),
        ],
    );
    r.at("refs/heads/unread-and-old-code", found, Exposed);
    let other = r.commit_raw(
        &[1],
        vec![
            ("src/auth.py".into(), new),
            ("logo.png".into(), binary("logo")),
        ],
    );
    r.at("refs/heads/another-file-unread", other, ByHand);
    let w = r.serve(Budgets::default());
    let got = check(&w, &fix);
    let row = &got.rows["refs/heads/unread"];
    assert_eq!((row.no, row.why.as_str()), (4, "src/auth.py (binary)"));
    let why = &got.rows["refs/heads/unread-and-old-code"].why;
    assert!(why.ends_with("not read: src/auth.py (binary)"), "{why}");
}

/// A file that is over the server's reading budget holds a line of one
/// text, so that this search stays short on its ref, whatever is
/// asked. `line` picks which text.
fn budget_case(line: &str, on_short: State) -> Report {
    let (mut r, fix) = one_line();
    let big = format!("{line}\n{}", "# filler filler filler\n".repeat(1_000));
    let own = auth(LOAD_OLD, TEST_ALT);
    r.on(
        "refs/heads/short",
        &[0],
        &[("src/auth.py", &own), ("notes.txt", &big)],
        on_short,
    );
    r.on("refs/heads/plain", &[0], &[("src/auth.py", &own)], ByHand);
    let w = r.serve(Budgets {
        verify_bytes_batch: 8_000,
        ..Budgets::default()
    });
    check(&w, &fix)
}

#[test]
fn a_new_text_search_that_stays_short_is_told() {
    let got = budget_case(TEST_NEW, ByHand);
    let row = &got.rows["refs/heads/short"];
    assert!(row.why.ends_with("new text not fully searched"), "{row:?}");
    assert!(got.made.contains(&"search-part".to_string()));
}

#[test]
fn an_old_text_search_that_stays_short_is_not_covered() {
    let got = budget_case(TEST_OLD, NotCovered);
    let row = &got.rows["refs/heads/short"];
    assert_eq!((row.no, row.why.as_str()), (3, "budget"));
}

/// More hits than `k`: the first ref takes them all, and the rest is found
/// by asking in parts.
#[test]
fn a_search_cut_by_k_is_narrowed_to_the_full_answer() {
    let (mut r, fix) = one_line();
    let hit = format!("    expected = user.token\n{TEST_OLD}\n        raise PermissionDenied()\n");
    let many = hit.repeat(10_001);
    r.on("refs/heads/a", &[0], &[("gen/checks.py", &many)], Exposed);
    r.on(
        "refs/heads/b",
        &[0],
        &[("src/auth.py", &auth(LOAD_OLD, TEST_OLD))],
        Exposed,
    );
    r.on(
        "refs/heads/c",
        &[0],
        &[("src/auth.py", &auth(LOAD_OLD, TEST_ALT))],
        ByHand,
    );
    let w = r.serve(Budgets {
        response_bytes: 64 << 20,
        ..Budgets::default()
    });
    let got = check(&w, &fix);
    assert!(got.made.contains(&"search-part".to_string()));
}

/// The answer is longer than one page of an agent's client
/// (`page::PAGE_BYTES`): the server leaves rows out of it and says so, in
/// the JSON as in the text. Every reader asks in parts, and gets the same
/// states.
#[test]
fn an_answer_longer_than_a_page_is_asked_in_parts() {
    let (mut r, fix) = one_line();
    for i in 0..130 {
        r.at(&format!("refs/heads/b{i:03}"), 0, Exposed);
        r.at(&format!("refs/tags/t{i:03}"), 0, Exposed);
    }
    let w = r.serve(Budgets::default());
    for text_only in [false, true] {
        let got = check(
            &w,
            &Fix {
                text_only,
                ..fix.clone()
            },
        );
        let parts = got.made.contains(&"search-part".to_string());
        assert!(parts, "text_only {text_only}");
    }
}

/// The answer is complete and its text is cut: a frozen tool set, whose
/// answers are not fitted to a page, still gives that (`full1`, the frozen
/// one with every tool the recipe calls). A reader of the JSON has all of
/// it and does not ask in parts; a reader of the text only asks in parts,
/// and gets the same states.
#[test]
fn a_complete_answer_with_a_cut_text_is_asked_in_parts() {
    let (mut r, fix) = one_line();
    for i in 0..130 {
        r.at(&format!("refs/heads/b{i:03}"), 0, Exposed);
        r.at(&format!("refs/tags/t{i:03}"), 0, Exposed);
    }
    assert!(Arm::Full1.frozen_copy().is_some());
    let w = r.serve_on(Arm::Full1, Budgets::default());
    for text_only in [false, true] {
        let got = check(
            &w,
            &Fix {
                text_only,
                ..fix.clone()
            },
        );
        let parts = got.made.contains(&"search-part".to_string());
        assert_eq!(parts, text_only);
    }
}

/// Forty branches in four kinds, for the size cuts.
fn forty() -> (Repo, Fix) {
    let (mut r, fix) = one_line();
    let kinds = [
        (vec![("src/auth.py", auth(LOAD_OLD, TEST_OLD))], Exposed),
        (vec![("src/auth.py", auth(LOAD_OLD, TEST_NEW))], ByHand),
        (vec![("src/auth.py", auth(LOAD_OLD, TEST_ALT))], ByHand),
        (
            vec![
                ("src/auth.py", auth(LOAD_OLD, TEST_NEW)),
                ("vendor/login.py", auth(LOAD_OLD, TEST_OLD)),
            ],
            Both,
        ),
    ];
    for i in 0..40 {
        let (list, want) = &kinds[i % 4];
        let list: Vec<(&str, &str)> = list.iter().map(|(p, b)| (*p, b.as_str())).collect();
        let half = if i < 20 { "a" } else { "b" };
        r.on(&format!("refs/heads/{half}/{i:02}"), &[0], &list, *want);
    }
    (r, fix)
}

/// A response that holds about 12 rows: `list_refs`, `where_else` and
/// `glob` are all cut, and narrowing gives the full answer's states.
#[test]
fn cuts_by_size_are_narrowed_to_the_full_answer() {
    let (r, mut fix) = forty();
    fix.split.insert("branch", "refs/heads/a/*");
    let w = r.serve(Budgets {
        response_bytes: 2_800,
        ..Budgets::default()
    });
    let got = check(&w, &fix);
    for l in ["refs-part", "search-part", "files-part"] {
        assert!(got.made.iter().any(|m| m == l), "{l}");
    }
    assert!(got.lines.is_empty(), "{:?}", got.lines);
}

/// The list itself stays cut: the refs that are missing from it are told as
/// a line, never as a state.
#[test]
fn a_ref_list_that_stays_cut_is_told() {
    let (r, mut fix) = forty();
    // Everything is in one half.
    fix.split.insert("branch", "refs/heads/*/*");
    let mut w = r.serve(Budgets {
        response_bytes: 2_800,
        ..Budgets::default()
    });
    let got = follow(&w, &fix, &mut |_, _, _| {}).unwrap();
    assert!(got.lines.contains("more refs exist than the list shows"));
    assert!(got.rows.len() < w.want.len());
    w.want.retain(|n, _| got.rows.contains_key(n));
    check(&w, &fix);
}

/// One ref has more files of the patched name than an answer holds.
#[test]
fn a_file_listing_that_stays_cut_is_not_covered() {
    let (mut r, fix) = one_line();
    let new = auth(LOAD_OLD, TEST_NEW);
    let mut list = files(&[("src/auth.py", &new)]);
    for i in 0..40 {
        list.push((format!("cases/{i:02}/auth.py"), b"case\n".to_vec()));
    }
    let c = r.commit_raw(&[1], list);
    r.at("refs/heads/many", c, NotCovered);
    r.on("refs/heads/few", &[1], &[("src/auth.py", &new)], ByHand);
    let w = r.serve(Budgets {
        response_bytes: 2_800,
        ..Budgets::default()
    });
    let got = check(&w, &fix);
    let row = &got.rows["refs/heads/many"];
    assert_eq!((row.no, row.why.as_str()), (4, "cap"));
}

/// A ref that is synced and not indexed yet, one that a limit left out, and
/// one that does not exist.
#[test]
fn refs_without_an_index_are_not_covered_or_unknown() {
    let (r, mut fix) = one_line();
    let mut w = r.serve(Budgets::default());
    let new = "refs/heads/new";
    let left_out = "refs/tags/v0";
    let mut names = w.names.clone();
    names.extend([new.to_string(), left_out.to_string()]);
    w.classes(&names, &[]);
    let at = UnixMillis(T0 as i64 * 1000 - 30_000);
    w.store.tip_observed(&w.key, new, Some(&"a".repeat(40)), at);
    w.store.drop_ref(&w.key, left_out, DropReason::RefCap);
    w.want.insert(new.into(), NotCovered);
    let got = check(&w, &fix);
    assert_eq!(got.rows[new].why, "ref_not_indexed");
    // Refs left out by a limit are told only when they are named.
    fix.expected = [left_out, "refs/tags/v9", "refs/tags/v2"]
        .map(String::from)
        .to_vec();
    w.want.insert(left_out.into(), NotCovered);
    let got = check(&w, &fix);
    assert_eq!(got.rows[left_out].why, "ref_not_indexed");
    assert_eq!(got.unknown, ["refs/tags/v9"]);
}

/// The index is behind the code host: old code that was found stays found,
/// and nothing else can be said.
#[test]
fn a_stale_index_leaves_only_what_was_found() {
    let (mut r, fix) = one_line();
    r.on(
        "refs/heads/renamed",
        &[0],
        &[("src/auth.py", &auth(LOAD_OLD, TEST_ALT))],
        NotCovered,
    );
    r.want.insert("refs/tags/v2".into(), NotCovered);
    let w = r.serve(Budgets::default());
    let now = T0 as i64 * 1000;
    let poll = PollFacts {
        last_poll_at: Some(UnixMillis(now - 80_000_000)),
        interval_s: Some(60.0),
        consecutive_failures: 5,
        confirmed_at: None,
    };
    w.store
        .poll(&w.key, UnixMillis(now - 90_000_000), Some(poll));
    let got = check(&w, &fix);
    assert_eq!(got.rows["refs/tags/v2"].why, "index_stale");
}

/// Permissions of one host are not known: what the reader sees may be too
/// little, and the report says so.
#[test]
fn unknown_permissions_are_told() {
    let (mut r, fix) = one_line();
    r.on(
        "refs/heads/renamed",
        &[0],
        &[("src/auth.py", &auth(LOAD_OLD, TEST_ALT))],
        ByHand,
    );
    let w = r.serve(Budgets::default());
    // Another host, on which the reader has no account.
    let other = HostId::new("other").unwrap();
    w.store.host(&other, HostKind::Gitea);
    w.store.sweep(&other, UnixMillis(T0 as i64 * 1000));
    let got = check(&w, &fix);
    assert!(got.lines.contains("perm_stale"), "{:?}", got.lines);
}

/// The call that searches for a new text, for the access cases.
fn is_new_search(label: &str, args: &Value) -> bool {
    label == "search"
        && args["target"]["snippet"]
            .as_str()
            .unwrap()
            .contains(TEST_NEW)
}

/// Access is lost before the search for the new text and comes back after
/// it. The first try is void; the second is stable and complete.
#[test]
fn access_lost_and_regained_makes_the_try_void() {
    let (mut r, fix) = one_line();
    let new = auth(LOAD_OLD, TEST_NEW);
    r.on("refs/heads/main", &[1], &[("src/auth.py", &new)], ByHand);
    let w = r.serve(Budgets::default());
    let got = check_with(&w, &fix, &mut |attempt, label, args| {
        let lost = attempt == 1 && is_new_search(label, args);
        w.hide(if lost { &["refs/heads/main"] } else { &[] });
    });
    assert_eq!(got.tries, 2);
}

/// The other way round: hidden while the old text is searched. Without the
/// rule about one view, old code would be missed.
#[test]
fn old_code_hidden_during_the_old_search_is_found_in_the_end() {
    let (mut r, fix) = one_line();
    let (old, new) = (auth(LOAD_OLD, TEST_OLD), auth(LOAD_OLD, TEST_NEW));
    r.on(
        "refs/heads/main",
        &[1],
        &[("src/auth.py", &new), ("vendor/login.py", &old)],
        Both,
    );
    let w = r.serve(Budgets::default());
    let got = check_with(&w, &fix, &mut |attempt, label, args| {
        let lost = attempt == 1 && label == "search" && !is_new_search(label, args);
        w.hide(if lost { &["refs/heads/main"] } else { &[] });
    });
    assert_eq!(got.tries, 2);
}

/// Access is lost for good: the second try gives a complete table without
/// that ref.
#[test]
fn access_lost_for_good_gives_a_table_without_the_ref() {
    let (mut r, fix) = one_line();
    let old = auth(LOAD_OLD, TEST_OLD);
    r.on("refs/heads/main", &[1], &[("src/auth.py", &old)], Exposed);
    r.want.remove("refs/heads/main");
    let w = r.serve(Budgets::default());
    let got = check_with(&w, &fix, &mut |_, label, args| {
        if is_new_search(label, args) {
            w.hide(&["refs/heads/main"]);
        }
    });
    assert_eq!(got.tries, 2);
}

#[test]
fn a_view_that_keeps_changing_gives_no_table() {
    let (r, fix) = one_line();
    let w = r.serve(Budgets::default());
    let (mut last, mut n) = (0, 0);
    let got = follow(&w, &fix, &mut |attempt, _, _| {
        last = attempt;
        n += 1;
        w.hide(if n % 2 == 0 { &["refs/tags/v1"] } else { &[] });
    });
    let Err(says) = got else {
        panic!("a table from a view that keeps changing");
    };
    assert!(says.contains("The check did not finish."), "{says}");
    assert!(says.ends_with("No state is given."), "{says}");
    assert_eq!(last, 3);
}

/// `[` in a directory or file name is an ordinary character there and a
/// pattern in a glob. The states must not depend on the path.
#[test]
fn pattern_characters_in_a_path_change_nothing() {
    for path in ["app/slug/auth.py", "app/[slug]/auth.py", "app/[id].{x}.py"] {
        let (old_text, new_text) = (auth(LOAD_OLD, TEST_OLD), auth(LOAD_OLD, TEST_NEW));
        let again = format!(
            "{new_text}\ndef check_admin(user, token):\n    expected = user.token\n{TEST_OLD}\n        \
             raise PermissionDenied()\n    return user.admin\n"
        );
        let mut r = Repo::default();
        let old = r.on("refs/tags/v1", &[], &[(path, &old_text)], Exposed);
        let new = r.on("refs/tags/v2", &[old], &[(path, &new_text)], ByHand);
        r.on("refs/heads/undone", &[new], &[(path, &old_text)], Exposed);
        r.on("refs/heads/main", &[new], &[(path, &again)], Both);
        // A name that the pattern matches and that is another file.
        let near = path.replace(['[', ']', '{', '}'], "_");
        if near != path {
            let list = [(path, new_text.as_str()), (near.as_str(), "x = 1\n")];
            r.on("refs/heads/near", &[new], &list, ByHand);
        }
        let w = r.serve(Budgets::default());
        check(&w, &fix(vec![patch(old, new, &[path])]));
    }
}

/// No ref has the file as the fix left it, so nothing shows whether the
/// fixed file has the old text too. What is found is told, with that note.
#[test]
fn without_a_model_ref_the_report_says_so() {
    for (before, after, want) in [
        (auth(LOAD_OLD, TEST_OLD), auth(LOAD_OLD, TEST_NEW), ByHand),
        (twins(1, TWIN_OLD), twins(1, TWIN_NEW), Both),
    ] {
        let mut r = Repo::default();
        let old = r.on("refs/tags/v1", &[], &[("src/auth.py", &before)], Exposed);
        let new = r.commit(&[old], &[("src/auth.py", &after)]);
        let later = after + "\n# later\n";
        r.on("refs/heads/main", &[new], &[("src/auth.py", &later)], want);
        let w = r.serve(Budgets::default());
        let got = check(&w, &fix(vec![patch(old, new, &["src/auth.py"])]));
        let told = got.lines.contains("no model ref for src/auth.py");
        assert!(told, "{:?}", got.lines);
    }
}

/// One search is over the reading budget on one ref and over the answer's
/// size on others. The reason names the first only.
#[test]
fn a_budget_answer_with_rows_missing_is_cut() {
    let (mut r, mut fix) = forty();
    let big = format!("{TEST_OLD}\n{}", "# filler filler filler\n".repeat(1_000));
    r.on(
        "refs/tags/zz-short",
        &[0],
        &[
            ("src/auth.py", &auth(LOAD_OLD, TEST_ALT)),
            ("notes.txt", &big),
        ],
        NotCovered,
    );
    fix.split.insert("branch", "refs/heads/a/*");
    let w = r.serve(Budgets {
        verify_bytes_batch: 8_000,
        response_bytes: 2_800,
        ..Budgets::default()
    });
    let got = check(&w, &fix);
    assert_eq!(got.rows["refs/tags/zz-short"].why, "budget");
}

/// The fix of one release line took two commits. A ref with one of them
/// only still has the other's old line, or the flaw in other words.
#[test]
fn several_fix_commits_on_one_line_are_one_patch() {
    let mut r = Repo::default();
    let file = |l: &str, t: &str| auth(l, t);
    let old = r.on(
        "refs/tags/v1",
        &[],
        &[("src/auth.py", &file(LOAD_OLD, TEST_OLD))],
        Exposed,
    );
    let half = r.commit(&[old], &[("src/auth.py", &file(LOAD_NEW, TEST_OLD))]);
    r.at("refs/heads/first-commit", half, Both);
    let last = r.on(
        "refs/tags/v2",
        &[half],
        &[("src/auth.py", &file(LOAD_NEW, TEST_NEW))],
        ByHand,
    );
    r.on(
        "refs/heads/first-commit-only",
        &[half],
        &[("src/auth.py", &file(LOAD_NEW, TEST_ALT))],
        ByHand,
    );
    r.on(
        "refs/heads/second-commit-only",
        &[old],
        &[("src/auth.py", &file(LOAD_ALT, TEST_NEW))],
        ByHand,
    );
    let w = r.serve(Budgets::default());
    check(&w, &fix(release_line(old, &[half, last], &["src/auth.py"])));
}

/// A chosen file without a text patch (it was binary before the fix) is a
/// change that cannot be checked.
#[test]
fn a_chosen_file_without_a_patch_is_not_covered() {
    let table = "limits = {'name': 64}\n";
    let mut r = Repo::default();
    let mut list = files(&[("src/auth.py", &auth(LOAD_OLD, TEST_OLD))]);
    list.push(("src/table.py".into(), [b"\0", table.as_bytes()].concat()));
    let old = r.commit_raw(&[], list);
    let new = r.on(
        "refs/tags/v2",
        &[old],
        &[
            ("src/auth.py", &auth(LOAD_OLD, TEST_NEW)),
            ("src/table.py", table),
        ],
        NotCovered,
    );
    let w = r.serve(Budgets::default());
    let got = check(
        &w,
        &fix(vec![patch(old, new, &["src/auth.py", "src/table.py"])]),
    );
    let why = &got.rows["refs/tags/v2"].why;
    assert_eq!(why, "a change in src/table.py could not be searched");
}

/// Directories were skipped when the server was set up: every answer says
/// `complete: false`, and each text and comparison was still fully read.
#[test]
fn a_server_with_skipped_directories_gives_the_same_states() {
    let (old_text, new_text) = (twins(1, TWIN_OLD), twins(1, TWIN_NEW));
    let mut r = Repo {
        setup_skipped: true,
        ..Repo::default()
    };
    let test = "def test_order():\n    assert retail(ORDER)\n";
    let old = r.on(
        "refs/tags/v1",
        &[],
        &[("order.py", &old_text), ("test/order.py", test)],
        Exposed,
    );
    let new = r.on(
        "refs/tags/v2",
        &[old],
        &[("order.py", &new_text), ("test/order.py", test)],
        ByHand,
    );
    let w = r.serve(Budgets::default());
    let got = check(&w, &fix(vec![patch(old, new, &["order.py"])]));
    assert!(got.lines.contains("setup_skipped"), "{:?}", got.lines);
}

/// The search is by bytes, so an old line that the fix makes longer is also
/// in the new one.
#[test]
fn a_changed_line_at_a_files_edge_is_searched() {
    let head = "import { esc, wrap } from './text.js';\n\n";
    let old_line = "export const show = (s) => wrap(s)";
    let new_line = "export const show = (s) => wrap(s) + end(s)";
    let other = "// export const show = (s) => wrap(esc(s))";
    // With no line below it, the old line cannot be told from the new one.
    for (after, want) in [("", NotCovered), ("const kind = 1;\n", ByHand)] {
        let text = |l: &str| format!("{head}{l}\n{after}");
        let mut r = Repo::default();
        let first = if want == ByHand { Exposed } else { NotCovered };
        let old = r.on("refs/tags/v1", &[], &[("show.js", &text(old_line))], first);
        let new = r.on(
            "refs/tags/v2",
            &[old],
            &[("show.js", &text(new_line))],
            want,
        );
        r.on(
            "refs/heads/other",
            &[old],
            &[("show.js", &text(other))],
            want,
        );
        let w = r.serve(Budgets::default());
        check(&w, &fix(vec![patch(old, new, &["show.js"])]));
    }
}

#[test]
fn a_file_with_crlf_lines_keeps_its_states() {
    let crlf = |t: &str| auth(LOAD_OLD, t).replace('\n', "\r\n");
    let mut r = Repo::default();
    let old = r.on("refs/tags/v1", &[], &[("a.py", &crlf(TEST_OLD))], Exposed);
    let new = r.on("refs/tags/v2", &[old], &[("a.py", &crlf(TEST_NEW))], ByHand);
    let w = r.serve(Budgets::default());
    check(&w, &fix(vec![patch(old, new, &["a.py"])]));
}

/// The fix is in a file with carriage returns and a branch has none, or the
/// other way round, for one removed line and for two.
#[test]
fn other_line_ends_hide_no_old_text() {
    let text = |l: &str| format!("def save(r):\n    row = to_row(r)\n{l}    return put(row)\n");
    let one = "    print(row.password)\n";
    let two = "    print(row.password)\n    print(row.token)\n";
    for removed in [one, two] {
        for (from, to) in [("\n", "\r\n"), ("\r\n", "\n")] {
            let ends = |t: &str, e: &str| t.replace('\n', e);
            let mut r = Repo::default();
            let old_text = ends(&text(removed), from);
            let old = r.on("refs/tags/v1", &[], &[("a.py", &old_text)], Exposed);
            let new_text = ends(&text("    seal(row)\n"), from);
            let new = r.on("refs/tags/v2", &[old], &[("a.py", &new_text)], ByHand);
            let other = ends(&text(removed), to);
            r.on("refs/heads/ends", &[old], &[("a.py", &other)], Exposed);
            let w = r.serve(Budgets::default());
            check(&w, &fix(vec![patch(old, new, &["a.py"])]));
        }
    }
}

/// A patch shows a byte that is not UTF-8 as U+FFFD, which no file has.
#[test]
fn a_text_with_a_byte_that_is_not_utf8_is_searched_without_it() {
    for (above, old_line, new_line, want) in [
        // The part after the byte, though the part before it may be longer.
        (
            "a = 1",
            r#"m = "caf~ " + raw(user)"#,
            r#"m = "caf~ " + esc(user)"#,
            Exposed,
        ),
        (
            "a = 1",
            r#"message_of_the_day = "caf~" + raw(user)"#,
            r#"message_of_the_day = "caf~" + esc(user)"#,
            Exposed,
        ),
        // Only the line above has it, and the text needs that line.
        (
            "note = 'caf~ and more'",
            "path = base + name",
            "path = base + name.strip()",
            Exposed,
        ),
        // No part of the line itself says enough.
        (
            "a = 1",
            r#"m = "~" + x(u)"#,
            r#"m = "~" + y(u)"#,
            NotCovered,
        ),
        (
            "a = 1",
            r#"m = "caf~ ole""#,
            r#"m = "cafe ole""#,
            NotCovered,
        ),
    ] {
        let file = |l: &str| {
            let t = format!("import os\n{above}\n{l}\nshow_the_page(u)\n");
            let b = t.bytes().map(|b| if b == b'~' { 0xe9 } else { b });
            vec![("l.py".to_string(), b.collect())]
        };
        let mut r = Repo::default();
        let old = r.commit_raw(&[], file(old_line));
        r.at("refs/tags/v1", old, want);
        let new = r.commit_raw(&[old], file(new_line));
        let after = if want == Exposed { ByHand } else { want };
        r.at("refs/tags/v2", new, after);
        let w = r.serve(Budgets::default());
        check(&w, &fix(vec![patch(old, new, &["l.py"])]));
    }
}

/// The removed line alone says too little, and a branch has it between other
/// lines. It is no proof of old code, so it is named and changes no state.
#[test]
fn a_removed_line_between_other_lines_is_named() {
    let other = "def last(b):\n    halt(b)\n    if total > limit:\n        stop(b)\n";
    let above = "first = one(a)";
    for (old_line, new_line, extra) in [
        // Rule 1, rule 2, and rule 3: another function has the line too.
        ("  i <= n;", "  i < n;", ""),
        ("  path = base + name", "  path = base + name.strip()", ""),
        (TWIN_OLD, TWIN_NEW, other),
    ] {
        let text = |a: &str, l: &str, b: &str| format!("def f(a):\n    {a}\n{l}\n        {b}\n");
        let mut r = Repo::default();
        let (was, is) = (
            text(above, old_line, "two(a)"),
            text(above, new_line, "two(a)"),
        );
        let (was, is) = (was + extra, is + extra);
        let old = r.on("refs/tags/v1", &[], &[("f.py", &was)], Exposed);
        let new = r.on("refs/tags/v2", &[old], &[("f.py", &is)], ByHand);
        let moved = text("three(a)", old_line, "four(a)");
        r.on("refs/heads/moved", &[old], &[("f.py", &moved)], ByHand);
        // Beside the old text, the same line stands between other lines too.
        let beside = format!("{was}{moved}");
        r.on("refs/heads/beside", &[old], &[("f.py", &beside)], Exposed);
        let second = format!("f.py:{}", was.lines().count() + 3);
        // In a file with another name the line says nothing.
        let list = [("f.py", "pass\n"), ("g.py", moved.as_str())];
        r.on("refs/heads/elsewhere", &[old], &list, ByHand);
        let w = r.serve(Budgets::default());
        let got = check(&w, &fix(vec![patch(old, new, &["f.py"])]));
        let named = |r: &str, at: &str| got.rows[r].why.contains(&format!("Look first at `{at}"));
        assert!(named("refs/heads/moved", "f.py:3`"), "{:?}", got.rows);
        let why = &got.rows["refs/heads/beside"].why;
        assert!(why.contains(&second), "{second}: {why}");
        assert!(!named("refs/tags/v2", "") && !named("refs/heads/elsewhere", ""));
    }
}

/// The fix only adds lines at the end of a file: nothing could be searched,
/// and no ref may read as if something had been.
#[test]
fn a_fix_without_old_text_says_so() {
    let was = "def f(a):\n    return one(a)\n";
    let is = format!("{was}\ndef guard(a):\n    return checked(a)\n");
    let mut r = Repo::default();
    let old = r.on("refs/tags/v1", &[], &[("f.py", was)], ByHand);
    let new = r.on("refs/tags/v2", &[old], &[("f.py", &is)], ByHand);
    let w = r.serve(Budgets::default());
    let got = check(&w, &fix(vec![patch(old, new, &["f.py"])]));
    assert!(got.lines.contains("not searched: lines added in f.py"));
    for row in got.rows.values() {
        assert!(
            row.why.contains("There was no old text to search."),
            "{}",
            row.why
        );
        assert!(!row.why.contains("was not found"), "{}", row.why);
    }
}

/// One ref, or the whole repository, is behind. What was found stays, and
/// nothing else is said of a ref that is behind.
#[test]
fn a_ref_that_is_behind_leaves_only_what_was_found() {
    let ago = |s: i64| UnixMillis((T0 as i64 - s) * 1000);
    for (reason, all) in [("ref_stale", false), ("sync_error", true)] {
        let (mut r, fix) = one_line();
        let new = auth(LOAD_OLD, TEST_NEW);
        let rest = if all { NotCovered } else { ByHand };
        r.on(
            "refs/heads/main",
            &[1],
            &[("src/auth.py", &new)],
            NotCovered,
        );
        r.want.insert("refs/tags/v2".into(), rest);
        let w = r.serve(Budgets::default());
        match reason {
            "ref_stale" => {
                let c = "a".repeat(40);
                w.store
                    .tip_observed(&w.key, "refs/heads/main", Some(&c), ago(100));
            }
            _ => {
                w.store
                    .sync_error(&w.key, Some(ago(100)), &["refs/tags/v1"]);
            }
        }
        let got = check(&w, &fix);
        assert_eq!(got.rows["refs/heads/main"].why, reason);
    }
}

// ----------------------------------------------------------- the skill file

/// Exactly one row of the table fits each of the 16 combinations of answers
/// ([`Skill::state`] asserts it), and no old code or gap is lost.
#[test]
fn the_state_table_is_total_and_keeps_its_promises() {
    let mut used = BTreeSet::new();
    for i in 0..16 {
        let a: Answers = std::array::from_fn(|n| VALUES[n][i >> n & 1]);
        let (no, state) = skill().state(&a);
        used.insert(no);
        let want = match a {
            ["found", "found", ..] => Both,
            ["found", ..] => Exposed,
            [_, _, "full", "read"] => ByHand,
            _ => NotCovered,
        };
        assert_eq!(state, want, "{a:?}");
    }
    assert_eq!(used.len(), skill().table.len(), "a row that never fits");
}

/// Every call of the skill, those that no case above needs too, is accepted
/// by the server as it stands.
#[test]
fn the_server_accepts_every_call_in_the_skill() {
    let (r, _) = one_line();
    let w = r.serve(Budgets::default());
    let p = Principal::user(WHO);
    let run = |label: &str, subs: Subs| {
        let (tool, args) = &skill().calls[label];
        let args = fill(args, &subs);
        tools::call(&w.core, &p, tool, &args, CancelToken::new())
            .unwrap_or_else(|e| panic!("{label}: {}", e.to_json()))
            .structured
    };
    // One view: every call shows `generation`, and every call of a check
    // after the first sends its snapshot.
    for (label, (_, args)) in &skill().calls {
        assert_eq!(args["response_format"], "detailed", "{label}");
        // The calls that the others are made from.
        let free = ["patch", "refs"].contains(&label.as_str());
        assert_eq!(args.get("snapshot").is_none(), free, "{label}");
    }
    let snapshot = text(&run("refs", vec![("REPO", One(REPO))])["snapshot"]);
    // "Other repositories": call `search` without two of its arguments.
    says("Send call `search` once more for each old text, without `scope` and `snapshot`.");
    let mut args = fill(
        &skill().calls["search"].1,
        &vec![
            ("REPO", One(REPO)),
            ("SNAPSHOT", One("")),
            ("TEXT", One(TEST_OLD)),
        ],
    );
    for k in ["scope", "snapshot"] {
        args.as_object_mut().unwrap().remove(k).unwrap();
    }
    let v = tools::call(&w.core, &p, "where_else", &args, CancelToken::new()).unwrap();
    assert_eq!(v.structured["results"]["occurrence_count"], 1);
    for label in skill().calls.keys() {
        let v = run(
            label,
            vec![
                ("REPO", One(REPO)),
                ("SNAPSHOT", One(&snapshot)),
                ("PARENT_COMMIT", One(&w.ids[0])),
                ("FIX_COMMIT", One(&w.ids[1])),
                ("KIND", One("tag")),
                ("REF_GLOB", One("!refs/tags/v1*")),
                ("REF", One("refs/tags/v2")),
                ("FILE_NAME", One("auth.py")),
                ("TEXT", One(TEST_OLD)),
            ],
        );
        assert_eq!(v["complete"], true, "{label}: {v}");
    }
}

/// The reasons that leave old code unseen have the effect that says so.
#[test]
fn the_reasons_have_the_effects_that_show_a_gap() {
    for (effect, reasons) in [
        (
            Effect::OneRef,
            &[
                "budget",
                "non_utf8_path",
                "tree_unavailable",
                "ref_not_indexed",
                "ref_stale",
                "unknown_ref",
            ][..],
        ),
        (
            Effect::EveryRef,
            &["sync_error", "index_stale", "repo_held", "repo_unavailable"],
        ),
        (Effect::Cut, &["k_limit", "cap", "overflow"]),
        (
            Effect::Line,
            &["perm_stale", "setup_skipped", "refs_unnameable"],
        ),
    ] {
        for r in reasons {
            assert_eq!(skill().effects.get(*r), Some(&effect), "{r}");
        }
    }
}

/// The changes of a hunk written out by hand.
fn hunk(lines: &str) -> Vec<Change> {
    let cut = |l: &str| (l.chars().next().unwrap(), l[1..].to_string());
    changes(0, "a", &lines.lines().map(cut).collect::<Vec<_>>())
}

/// Step 3's texts: where they begin and end, and the limits.
#[test]
fn each_rule_for_a_text_does_its_part() {
    let two = hunk(" a\n-b\n+c\n d\n-e\n f\n g");
    assert_eq!(two.len(), 2);
    // Up to the next change, and to the end of the hunk.
    let old = |h: &Change, n: usize| h.texts(n).map(|t| t.0);
    assert_eq!(old(&two[0], 0).unwrap(), "b");
    assert_eq!(old(&two[0], 1).unwrap(), "a\nb\nd");
    assert_eq!(old(&two[0], 2), None);
    assert_eq!(old(&two[1], 2).unwrap(), "d\ne\nf\ng");
    assert!(hunk(" a\n+b\n c")[0].only_adds() && !two[0].only_adds());
    // Without U+FFFD: the longest part that is not in the other side.
    let bad = "a first part\u{FFFD}a longer second part\u{FFFD}the longest part, unchanged";
    let part = plain(bad, "the longest part, unchanged").unwrap();
    assert_eq!(part, "a longer second part");
    // Rule 1: 11 characters, then 12.
    assert!(!long_line("a\n  bbbbbbbbbbb \nc") && long_line("a\n bbbbbbbbbbbb"));
    assert!(fits(&"x\n".repeat(63)) && !fits(&"x\n".repeat(64)));
    assert!(fits(&"x".repeat(4096)) && !fits(&"x".repeat(4097)));
    // The new text grows until it says something of its own.
    let new = |s: &str| hunk(s)[0].new_text();
    assert_eq!(
        new(" a\n-b\n+a new line of it\n d").unwrap(),
        "a\na new line of it\nd"
    );
    let grown = "a long line of it\na\nc\nd";
    assert_eq!(new(" a long line of it\n a\n-b\n+c\n d").unwrap(), grown);
    assert_eq!(
        new("-one long line\n-another long line\n+one long line"),
        None
    );
}

/// The skill's reason table names the server's own path-only reasons.
#[test]
fn every_path_only_reason_of_the_server_is_in_the_skill() {
    for r in lanternfish_server::meta::PATH_ONLY_REASONS {
        assert_eq!(skill().effects.get(r), Some(&Effect::Line), "{r}");
    }
}

/// The skill never calls a ref fixed, and says what the states do not mean.
#[test]
fn the_skill_says_what_the_states_do_not_mean() {
    for s in [
        "It does not mean \"vulnerable\"",
        "| **Exposed** | The old text was found: code that the fix replaced. It does not mean",
        "| **Both** | Old text and new text were found: two copies, or a part of the fix. |",
        "| **Not covered** | Something was not fully read or could not be searched. The reason is \
         given. |",
        "| **Check by hand** | The old text was not found. It does not mean that the fix is \
         there. |",
        "New text found: `<K>` of `<N>` changes, in `<FILES>`; it may be older than the fix.",
        "(deeper indent is found, shallower is not)",
        "ask the user for a patch with renames.",
        "It is no proof, because the line may be common, but step 5 names it.",
        "**This recipe finds gaps. It certifies nothing.** No state says that a ref has the fix.",
        "**It misses vulnerable code that is worded differently.**",
        "**Every Check by hand ref is work to do.**",
        "The parent of a merge commit is its first parent.",
        "A file that the fix adds has no old text: leave it out. List what you leave out.",
        "1. Exposed or Both, and the ref contains a fix commit: the fix was undone, badly merged, \
         or missed a copy.\n2. Exposed, tags before branches.\n3. Both.\n4. Not covered.\n5. Check \
         by hand: refs with removed lines first, then refs without a fix commit.\n",
    ] {
        assert!(skill().text.contains(s), "{s}");
    }
    let states: Vec<String> = table(&skill().text, "State")
        .into_iter()
        .map(|r| r[0].clone())
        .collect();
    let four = [
        "State",
        "**Exposed**",
        "**Both**",
        "**Not covered**",
        "**Check by hand**",
    ];
    assert_eq!(states, four);
    for no in ["Fixed", " safe", "is fixed", "not vulnerable"] {
        assert!(!skill().text.contains(no), "{no}");
    }
    let readme = std::fs::read_to_string(root().join("docs/agents/README.md")).unwrap();
    assert!(readme.contains("(skills/lanternfish-fix-coverage/SKILL.md)"));
}

/// Two changes in one hunk: a ref with one of them done still has the other
/// old line word for word.
#[test]
fn two_changes_in_one_hunk_are_found_one_by_one() {
    let text = |a: &str, b: &str| {
        format!(
            "def pay(order):\n    total = amount(order)\n{a}\n    limit = quota(order)\n{b}\n    ship(order)\n"
        )
    };
    let (a_old, a_new) = ("    check(total)", "    check(total, order.user)");
    let (b_old, b_new) = ("    charge(order.card)", "    charge(order.card, limit)");
    let mut r = Repo::default();
    let old = r.on(
        "refs/tags/v1",
        &[],
        &[("pay.py", &text(a_old, b_old))],
        Exposed,
    );
    let new = r.on(
        "refs/tags/v2",
        &[old],
        &[("pay.py", &text(a_new, b_new))],
        ByHand,
    );
    r.on(
        "refs/heads/first-only",
        &[old],
        &[("pay.py", &text(a_new, b_old))],
        Both,
    );
    r.on(
        "refs/heads/second-only",
        &[old],
        &[("pay.py", &text(a_old, b_new))],
        Both,
    );
    let w = r.serve(Budgets::default());
    check(&w, &fix(vec![patch(old, new, &["pay.py"])]));
}

/// The removed line alone is ordinary code in a file that the fix leaves
/// alone: no fixed ref may look undone.
#[test]
fn a_removed_line_that_other_files_have_is_no_undone_fix() {
    let other = format!("def peek(token, expected):\n    log(token)\n{TEST_OLD}\n        warn()\n");
    let (old_text, new_text) = (auth(LOAD_OLD, TEST_OLD), auth(LOAD_OLD, TEST_NEW));
    let mut r = Repo::default();
    let old = r.on(
        "refs/tags/v1",
        &[],
        &[("src/auth.py", &old_text), ("src/peek.py", &other)],
        Exposed,
    );
    let new = r.on(
        "refs/tags/v2",
        &[old],
        &[("src/auth.py", &new_text), ("src/peek.py", &other)],
        ByHand,
    );
    let w = r.serve(Budgets::default());
    check(&w, &fix(vec![patch(old, new, &["src/auth.py"])]));
}

/// The fix missed a vendored copy, so its own ref still has the old code.
#[test]
fn a_copy_that_the_fix_missed_is_found_on_the_fixed_ref() {
    let (old_text, new_text) = (auth(LOAD_OLD, TEST_OLD), auth(LOAD_OLD, TEST_NEW));
    let mut r = Repo::default();
    let old = r.on(
        "refs/tags/v1",
        &[],
        &[("src/auth.py", &old_text), ("vendor/login.py", &old_text)],
        Exposed,
    );
    let new = r.on(
        "refs/tags/v2",
        &[old],
        &[("src/auth.py", &new_text), ("vendor/login.py", &old_text)],
        Both,
    );
    let w = r.serve(Budgets::default());
    let got = check(&w, &fix(vec![patch(old, new, &["src/auth.py"])]));
    let why = &got.rows["refs/tags/v2"].why;
    assert!(why.contains("old text at vendor/login.py:"), "{why}");
}

/// A deleted line that stands one line higher on a branch, word for word.
#[test]
fn a_removed_line_is_found_without_its_neighbours() {
    let text = |a: &str, b: &str| {
        format!("def save(record):\n{a}    row = to_row(record)\n{b}    return store.put(row)\n")
    };
    let dump = "    print(record.password)\n";
    let mut r = Repo::default();
    let old = r.on(
        "refs/tags/v1",
        &[],
        &[("save.py", &text("", dump))],
        Exposed,
    );
    let new = r.on(
        "refs/tags/v2",
        &[old],
        &[("save.py", &text("", ""))],
        ByHand,
    );
    r.on(
        "refs/heads/higher",
        &[old],
        &[("save.py", &text(dump, ""))],
        Both,
    );
    let w = r.serve(Budgets::default());
    check(&w, &fix(vec![patch(old, new, &["save.py"])]));
}

/// What the search skill says of a default branch that moved to a ref which
/// policy leaves out: a reader with permissions per ref gets the old one,
/// with no notice. (A reader of the whole repository gets `repo_held`:
/// `leak_synced::a_moved_default_branch_is_followed_or_disclosed`.)
#[test]
fn a_default_branch_that_policy_drops_is_not_told_to_a_reader_by_ref() {
    let mut r = Repo::default();
    let c = r.commit(&[], &[("a.c", "int old_default;\n")]);
    r.at("refs/heads/main", c, ByHand);
    let w = r.serve(Budgets::default());
    let new = "refs/heads/next".to_string();
    w.store.repo_meta(&w.key, REPO, Some(&new));
    w.store.drop_ref(&w.key, &new, DropReason::PolicyExcluded);
    let names: Vec<String> = w.names.iter().cloned().chain([new.clone()]).collect();
    w.classes(&names, &[]);
    let ask = |args: Value| {
        let who = Principal::user(WHO);
        tools::call(&w.core, &who, "search_code", &args, CancelToken::new())
            .unwrap()
            .structured
    };
    let v = ask(json!({"query": "old_default"}));
    assert_eq!(v["results"][0]["ref"], "refs/heads/main", "{v}");
    assert_eq!(v["complete"], true, "{v}");
    assert_eq!(v["skipped"], json!([]), "{v}");
    // Asked for by name, it is told.
    let v = ask(json!({"query": "old_default", "refs": [new]}));
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(v["skipped"][0]["reason"], "ref_not_indexed", "{v}");
}
