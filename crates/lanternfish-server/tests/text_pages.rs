//! Pages that end where their text does: they keep the limits of an
//! answer, hold little more memory than the whole page, and leave the texts
//! of the evaluation arms alone.
//!
//! Heap bytes are counted with a global allocator, per thread, so the tests
//! can run at once.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use lanternfish_core::{Engine, Manifest, RepoEntry};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::history::HistoryConfig;
use lanternfish_server::page::PAGE_BYTES;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools::{self, MAX_TEXT_BYTES, ToolOutput};
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{RefSetVisibility, Visibility, VisibleView};
use serde_json::{Value, json};

#[path = "support/cached.rs"]
mod cached;
#[path = "support/raw_repo.rs"]
mod raw_repo;
use raw_repo::{ENVELOPE_BYTES, PLAIN, REPO, Repo, bytes, output};

struct Counting;

thread_local! {
    static CURRENT: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn count(bytes: isize) {
    // A thread that ends has no counters left: not counted.
    let _ = CURRENT.try_with(|c| {
        c.set(c.get() + bytes);
        let _ = PEAK.try_with(|p| p.set(p.get().max(c.get())));
    });
}

// SAFETY: forwards to the system allocator; only counts bytes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(-(layout.size() as isize));
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// The most bytes held at once during `f`, over those held before.
fn peak<T>(f: impl FnOnce() -> T) -> (usize, T) {
    let before = CURRENT.get();
    PEAK.set(before);
    let out = f();
    ((PEAK.get() - before).max(0) as usize, out)
}

const CUT: &str = "\n… (text truncated; structuredContent has the full answer)";

/// The cursor of an answer, wherever it stands.
fn cursor(v: &Value) -> Option<&str> {
    v["results"]["cursor"].as_str().or(v["cursor"].as_str())
}

/// A history whose rows are as large as they get: `n` commits that each
/// change one line of `f`, under a long identity and subject whose
/// characters take six bytes each; the last one also adds 1,500 files and
/// has a message of 70,000 such characters.
fn wide_history(g: &Repo, n: usize) -> String {
    let long = "\u{1}".repeat(600);
    let mut lines: Vec<String> = (0..n).map(|i| format!("old {i}")).collect();
    let mut at: Vec<String> = Vec::new();
    for i in 0..n {
        lines[i] = format!("new {i}");
        let f = g.blob(&(lines.join("\n") + "\n"));
        let mut files = vec![("f".to_owned(), f)];
        let mut message = long.clone();
        if i + 1 == n {
            let blob = g.blob("x\n");
            files.extend((0..1500).map(|k| (format!("file-{k:05}"), blob.clone())));
            message = "\u{1}".repeat(70_000);
        }
        at = vec![g.commit(&g.tree(&files), &at, (&long, &long), &message, i)];
    }
    at.remove(0)
}

/// Commits of [`wide_history`] here.
const WIDE: usize = 120;

/// Every page of every paged history tool, in both formats, keeps to the
/// response limit and the text limit, and building it holds at most a few
/// copies of a page more than building the page that ignores its text (the
/// web UI's). One test for each call.
mod a_page_cut_to_its_text_keeps_the_limits {
    use super::*;

    macro_rules! calls {
        ($($name:ident: $tool:literal, $args:expr;)*) => {
            $(#[test] fn $name() { check($tool, $args); })*
        };
    }
    // `$args` takes the last commit and the one before it.
    calls! {
        list_commits: "list_commits", |_, _| json!({"repo": REPO, "k": 200});
        file_history: "file_history", |_, _| json!({"repo": REPO, "path": "f", "k": 200});
        blame: "blame", |_, _| json!({"repo": REPO, "path": "f"});
        line_history: "line_history", |_, _| json!({
            "repo": REPO, "path": "f", "start_line": 1, "end_line": WIDE, "k": 200
        });
        read_commit_with_patches: "read_commit", |tip, _| json!({
            "repo": REPO, "commit": tip, "patch": true, "k": 10_000
        });
        read_commit: "read_commit", |tip, _| json!({"repo": REPO, "commit": tip, "k": 10_000});
        compare_revisions_with_patches: "compare_revisions", |tip, before| json!({
            "repo": REPO, "base": before, "head": tip, "patch": true, "k": 10_000
        });
        compare_revisions: "compare_revisions", |tip, before| json!({
            "repo": REPO, "base": before, "head": tip, "k": 10_000
        });
        search_code: "search_code", |_, _| json!({
            "query": "type:commit", "syntax": "zoekt", "k": 200
        });
    }

    fn check(tool: &str, args: fn(&str, &str) -> Value) {
        /// Over the page that is not cut.
        const MORE: usize = 8 << 20;
        let (d, ids) = cached::with_ids("wide", |d| {
            let g = Repo::new_at(d.join("r.git"));
            let tip = wide_history(&g, WIDE);
            let before = g.piped(&["rev-parse", &format!("{tip}^")], b"");
            vec![tip, before]
        });
        let g = Repo::open(d.join("r.git"));
        let (tip, before) = (&ids[0], &ids[1]);
        let args = args(tip, before);
        let core = g.core(tip);
        let limit = Budgets::default().response_bytes + ENVELOPE_BYTES;
        let bob = Principal::user("bob");
        let mut over = Vec::new();
        let ui = || tools::call_as(&core, &bob, tool, &args, CancelToken::new(), true);
        ui().unwrap_or_else(|e| panic!("{tool}: {}", e.to_json()));
        // The second call finds the caches the first one filled.
        let (whole, _) = peak(ui);
        for format in ["concise", "detailed"] {
            let mut args = args.clone();
            args["response_format"] = json!(format);
            let (mut pages, mut most, mut size) = (0, 0, 0);
            loop {
                let (held, out) = peak(|| output(&core, tool, &args));
                most = most.max(held);
                size = size.max(bytes(&out.structured));
                assert!(out.text.len() <= MAX_TEXT_BYTES, "{tool} {format}");
                let r = &out.structured["results"];
                let rows = ["commits", "lines", "changes"]
                    .iter()
                    .find_map(|k| r.get(*k)?.as_array())
                    .or(r.as_array())
                    .unwrap();
                let whole = !out.text.contains("text truncated");
                assert!(whole || rows.len() == 1, "{tool} {format}: page {pages}");
                pages += 1;
                assert!(pages < 1000, "{tool} {format}: no progress");
                match cursor(&out.structured) {
                    Some(c) => args["cursor"] = json!(c),
                    None => break,
                }
            }
            println!(
                "{tool} {format}: {pages} pages, most {size} bytes, \
                 peak {most} bytes, not cut {whole} bytes"
            );
            if size > limit || most > whole + MORE {
                over.push(format!("{tool} {format}: {size} bytes, {most} / {whole}"));
            }
        }
        assert!(over.is_empty(), "{}", over.join("\n"));
    }
}

/// A server whose caller sees every repository of `m`, with this history
/// configuration and time enough for many git calls.
fn searching(m: &Manifest, idx: &Path, history: HistoryConfig) -> Core {
    searching_as(m, idx, history, Arc::new(sees_all()))
}

/// The caller `bob` sees every repository.
fn sees_all() -> RefSetVisibility {
    let now = ManualClock::fixed().now();
    RefSetVisibility::from_rules([("bob", &["fixtures/*"][..])], now).unwrap()
}

/// [`searching`] with this visibility.
fn searching_as(
    m: &Manifest,
    idx: &Path,
    history: HistoryConfig,
    vis: Arc<dyn Visibility>,
) -> Core {
    m.validate().unwrap();
    if !idx.exists() {
        std::fs::create_dir_all(idx).unwrap();
        SpikeEngine::legacy_d2().index(m, idx).unwrap();
    }
    let clock = Arc::new(ManualClock::fixed());
    let wall = Some(Duration::from_secs(100));
    Core::with_config(
        Arc::new(StaticSource::new(Arc::new(
            SpikeSnapshot::open(m, idx, 1).unwrap(),
        ))),
        vis,
        clock,
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            budgets: Budgets {
                wall_interactive: wall,
                wall_batch: wall,
                ..Default::default()
            },
            history,
            ..Default::default()
        },
    )
}

/// `n` repositories named `fixtures/<name><number><pad>` over the mirror of
/// `g`, with `main` at `tip`.
fn copies(g: &Repo, tip: &str, name: &str, n: usize, pad: &str) -> Vec<RepoEntry> {
    let one = g.manifest(tip).repos.remove(0);
    (0..n)
        .map(|r| RepoEntry {
            repo_id: format!("fixtures/{name}{r:02}{pad}"),
            ..one.clone()
        })
        .collect()
}

fn commit_search(format: &str) -> Value {
    json!({"query": "type:commit", "syntax": "zoekt", "k": 200, "response_format": format})
}

/// Every page of a commit search, following the cursor. None has its text
/// cut.
fn search_pages(core: &Core, format: &str) -> Vec<ToolOutput> {
    let mut args = commit_search(format);
    let mut pages = Vec::new();
    loop {
        assert!(pages.len() < 100, "{format}: no progress");
        let out = output(core, "search_code", &args);
        assert!(out.text.len() <= MAX_TEXT_BYTES, "{format}");
        assert!(
            !out.text.contains("text truncated"),
            "{format}: page {}",
            pages.len()
        );
        let next = cursor(&out.structured).map(str::to_owned);
        pages.push(out);
        match next {
            Some(c) => args["cursor"] = json!(c),
            None => return pages,
        }
    }
}

/// How often `what` is in the texts of `pages`.
fn seen(pages: &[ToolOutput], what: &str) -> usize {
    pages.iter().map(|p| p.text.matches(what).count()).sum()
}

/// The commits the pages count as left out for `reason`, in entries whose
/// hint holds `hint`. A concise text names each entry and its count.
fn left_out(pages: &[ToolOutput], format: &str, reason: &str, hint: &str) -> u64 {
    let mut all = 0;
    for p in pages {
        for e in p.structured["skipped"].as_array().unwrap() {
            let of_hint = e["suggested"]["hint"].as_str().unwrap().contains(hint);
            if e["reason"] != reason || !of_hint {
                continue;
            }
            let n = e["count"].as_u64().unwrap();
            let repo = e["scope"]["repo"].as_str().unwrap();
            if format == "concise" {
                // An entry of a walk that stopped says how far it came.
                let until = match e["walked_until"].as_i64() {
                    Some(t) => format!(" walked_until {t}"),
                    None => String::new(),
                };
                let line = format!("skipped: {reason} {repo} ({n}){until}; ");
                assert!(p.text.contains(&line), "{line}");
            }
            all += n;
        }
    }
    all
}

/// [`Repo::commits`] and [`Repo::blobs`] write what [`Repo::commit`] and
/// [`Repo::blob`] write one by one: the same files in the repository, byte
/// for byte, and no other.
#[test]
fn commits_of_one_stream_are_those_written_one_by_one() {
    fn files(dir: &Path, out: &mut Vec<(std::path::PathBuf, Vec<u8>)>, root: &Path) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                files(&p, out, root);
            } else {
                let name = p.strip_prefix(root).unwrap().to_owned();
                out.push((name, std::fs::read(&p).unwrap()));
            }
        }
    }
    let (one, each) = (Repo::new(), Repo::new());
    let texts = ["x\n".to_owned(), String::new(), "a\r\nb".to_owned()];
    assert_eq!(one.blobs(&texts), texts.each_ref().map(|t| each.blob(t)));
    let all: Vec<_> = (0..130)
        .map(|i| (format!("c{i:03}. {}\n", "s".repeat(i)), 10 * i))
        .collect();
    let tip = one.commits(&one.file("f", "x\n"), PLAIN, &all);
    let tree = each.file("f", "x\n");
    let mut at: Vec<String> = Vec::new();
    for (message, n) in &all {
        at = vec![each.commit(&tree, &at, PLAIN, message, *n)];
    }
    assert_eq!(tip, at[0]);
    let [a, b] = [&one, &each].map(|g| {
        let mut out = Vec::new();
        files(&g.git_dir, &mut out, &g.git_dir);
        out.sort();
        out
    });
    let names = |v: &[(std::path::PathBuf, Vec<u8>)]| -> Vec<_> {
        v.iter().map(|(n, _)| n.clone()).collect()
    };
    assert_eq!(names(&a), names(&b));
    assert_eq!(a, b);
}

/// Many repositories over one mirror, each with commits that cannot be
/// read between those that can: a page keeps room for the entries that say
/// so, which it learns of while it fills.
#[test]
fn a_commit_search_keeps_room_for_what_it_could_not_read() {
    const REPOS: usize = 24;
    const DEEP: usize = 10;
    let g = Repo::new();
    let tree = g.file("f", "x\n");
    let mut tip = g.commit(&tree, &[], PLAIN, "first\n", 0);
    for i in 0..DEEP {
        // Two encodings: git walks over it, and it has no metadata here.
        let t = 1_700_000_000 + 2 * i + 1;
        let odd = format!(
            "tree {tree}\nparent {tip}\nauthor A <a@x> {t} +0000\n\
             committer A <a@x> {t} +0000\nencoding a\nencoding b\n\nodd\n"
        );
        tip = g.piped(
            &["hash-object", "-t", "commit", "-w", "--stdin"],
            odd.as_bytes(),
        );
        let subject = format!("c{i:02}. {}\n", "s".repeat(300));
        tip = g.commit(&tree, &[tip], PLAIN, &subject, 2 * i + 2);
    }
    let mut m = g.manifest(&tip);
    m.repos = copies(&g, &tip, "r", REPOS, &"n".repeat(150));
    let core = searching(&m, &g.dir.path().join("many"), HistoryConfig::default());
    for format in ["concise", "detailed"] {
        let pages = search_pages(&core, format);
        assert!(pages.len() > 2, "{format}: {} pages", pages.len());
        for i in 0..DEEP {
            assert_eq!(seen(&pages, &format!("c{i:02}. ")), REPOS, "{format}: {i}");
        }
        let n = left_out(&pages, format, "history_unavailable", "");
        assert_eq!(n, (REPOS * DEEP) as u64, "{format}");
    }
}

/// The same for commits too large to read, whose entry takes the place of
/// the shorter one for a repository that goes on.
#[test]
fn a_commit_search_keeps_room_for_what_was_too_large() {
    const REPOS: usize = 40;
    const DEEP: usize = 4;
    let g = Repo::new();
    let tree = g.file("f", "x\n");
    let large = "m".repeat(70_000);
    let mut tip = g.commit(&tree, &[], PLAIN, "first\n", 0);
    for i in 0..DEEP {
        tip = g.commit(&tree, &[tip], PLAIN, &large, 2 * i + 1);
        let subject = format!("c{i:02}. {}\n", "s".repeat(300));
        tip = g.commit(&tree, &[tip], PLAIN, &subject, 2 * i + 2);
    }
    let mut m = g.manifest(&tip);
    m.repos = copies(&g, &tip, "r", REPOS, "");
    let history = HistoryConfig {
        max_output_bytes: 60_000,
        ..Default::default()
    };
    let core = searching(&m, &g.dir.path().join("many"), history);
    for format in ["concise", "detailed"] {
        let pages = search_pages(&core, format);
        assert!(pages.len() > 1, "{format}: one page");
        for i in 0..DEEP {
            assert_eq!(seen(&pages, &format!("c{i:02}. ")), REPOS, "{format}: {i}");
        }
        let n = left_out(&pages, format, "budget", "exceeds the server byte limit");
        assert_eq!(n, (REPOS * DEEP) as u64, "{format}");
    }
}

/// Repositories whose commits cannot be read at all, which a page learns
/// after its first 128 rows: they are named, every row of the other one is
/// shown once, and the names have their room also where those rows nearly
/// fill the text.
#[test]
fn a_commit_search_keeps_room_for_repositories_that_stop() {
    /// The commits a page reads at once.
    const BATCH: usize = 128;
    const OLDER: usize = 20;
    const STOPPED: usize = 40;
    let old = Repo::new();
    let old_tip = old.commit(&old.file("f", "x\n"), &[], PLAIN, "old\n", 10 * OLDER - 5);
    let git = old.dir.path().join("git");
    let body = format!(
        "#!/bin/sh\nold=; batch=\nfor a in \"$@\"; do case \"$a\" in\n\
         *'{}'*) old=1;;\n--batch) batch=1;;\nesac; done\n\
         if [ -n \"$old\" ] && [ -n \"$batch\" ]; then /bin/cat >/dev/null; exit 1; fi\n\
         exec '{}' \"$@\"\n",
        old.git_dir.display(),
        lanternfish_core::git::git_binary().display()
    );
    std::fs::write(&git, body).unwrap();
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();

    // The newest 128 commits of `new` come before those of the others, and
    // its other ones after them. With `works`, every commit can be read.
    let cores = |subject: usize| {
        let g = Repo::new();
        let tree = g.file("f", "x\n");
        let text = |i: usize| format!("c{i:03}. {}\n", "s".repeat(subject));
        let all: Vec<_> = (0..OLDER + BATCH).map(|i| (text(i), 10 * i)).collect();
        let tip = g.commits(&tree, PLAIN, &all);
        let mut m = g.manifest(&tip);
        m.repos = copies(&g, &tip, "new", 1, "");
        m.repos.extend(copies(&old, &old_tip, "old", STOPPED, ""));
        let idx = g.dir.path().join("many");
        let works = searching(&m, &idx, HistoryConfig::default());
        let stops = HistoryConfig {
            git: Some(git.clone()),
            ..Default::default()
        };
        let stops = searching(&m, &idx, stops);
        (g, works, stops)
    };
    let check = |core: &Core, format: &str| -> Vec<ToolOutput> {
        let pages = search_pages(core, format);
        for i in 0..OLDER + BATCH {
            assert_eq!(seen(&pages, &format!("c{i:03}. ")), 1, "{format}: {i}");
        }
        let last = pages.last().unwrap();
        let named = last.structured["skipped"].as_array().unwrap().iter();
        let named: BTreeSet<&str> = named
            .filter(|e| e["reason"] == "history_unavailable")
            .map(|e| e["scope"]["repo"].as_str().unwrap())
            .collect();
        assert_eq!(named.len(), STOPPED, "{format}");
        for repo in named {
            assert!(repo.starts_with("fixtures/old"), "{format}: {repo}");
            assert!(last.text.contains(repo), "{format}: {repo}");
        }
        assert_eq!(last.structured["complete"], false, "{format}");
        pages
    };

    // Short rows: a page has rows from before and after the stop (the one
    // commit of each stopped repository is between `c020` and `c019`).
    let (_g, _, stops) = cores(50);
    let pages = check(&stops, "concise");
    let across = |p: &ToolOutput| p.text.contains("c020. ") && p.text.contains("c019. ");
    assert!(pages.iter().any(across));
    check(&stops, "detailed");

    // A page of an agent's call is one page of its client
    // (`page::PAGE_BYTES`), in the text and in the JSON, so it is full
    // before it has the 128 rows after which it learns of the stop. The
    // names have their room wherever the page was when it learnt of it:
    // over rows of these sizes the pages end at every distance from the
    // stop, and each is within the page with the names it has.
    let within = |pages: &[ToolOutput], what: &str| {
        for p in pages {
            let (text, json) = (p.text.len(), p.structured.to_string().len());
            assert!(text <= PAGE_BYTES, "{what}: a text of {text} bytes");
            assert!(json <= PAGE_BYTES, "{what}: JSON of {json} bytes");
        }
    };
    let mut lengths = BTreeSet::new();
    for subject in (40..160).step_by(4) {
        let (_g, _, stops) = cores(subject);
        for format in ["concise", "detailed"] {
            let pages = check(&stops, format);
            assert!(pages.len() > 1, "{format} {subject}");
            within(&pages, &format!("{format} {subject}"));
            // The page that names the stopped repositories for the first
            // time, and how many rows it has.
            let stopped = |p: &&ToolOutput| p.text.contains("history_unavailable");
            let first = pages.iter().find(stopped).unwrap();
            lengths.insert(first.structured["results"].as_array().unwrap().len());
        }
    }
    assert!(lengths.len() > 10, "{lengths:?}");
}

/// [`sees_all`], where the last fetch of `fixtures/other00` failed.
#[derive(Debug)]
struct OtherFailed;

impl Visibility for OtherFailed {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        let other = snap.repo_by_id("fixtures/other00").unwrap();
        let since = std::time::SystemTime::UNIX_EPOCH;
        let view = sees_all().view(p, snap)?;
        Ok(view.with_sync_errors(snap, vec![(other, since)]))
    }
}

/// A commit search tells of the state of the repositories it searched. One
/// that only a commit's subject names is not among them: it adds no entry,
/// and so takes no room that the page did not count.
#[test]
fn a_subject_does_not_bring_another_repository_into_the_answer() {
    let g = Repo::new();
    let tree = g.file("f", "x\n");
    let mut at: Vec<String> = Vec::new();
    for i in 0..4 {
        let subject = format!("fixtures/other00@main:x {i}\n");
        at = vec![g.commit(&tree, &at, PLAIN, &subject, i)];
    }
    let mut m = g.manifest(&at[0]);
    m.repos = copies(&g, &at[0], "one", 1, "");
    m.repos.extend(copies(&g, &at[0], "other", 1, ""));
    let idx = g.dir.path().join("many");
    let core = searching_as(&m, &idx, HistoryConfig::default(), Arc::new(OtherFailed));
    // How many pages, and how many of them have the entry.
    let entries = |more: Value| -> (usize, usize) {
        let mut args = commit_search("concise");
        args["k"] = json!(2);
        for (key, value) in more.as_object().unwrap() {
            args[key] = value.clone();
        }
        let (mut pages, mut with) = (0, 0);
        loop {
            let v = output(&core, "search_code", &args).structured;
            pages += 1;
            assert!(v.to_string().contains("fixtures/other00@main:x"), "{v}");
            let skipped = v["skipped"].as_array().unwrap();
            let named = skipped
                .iter()
                .any(|e| e["reason"] == "sync_error" && e["scope"]["repo"] == "fixtures/other00");
            with += usize::from(named);
            match cursor(&v) {
                Some(c) => args["cursor"] = json!(c),
                None => {
                    assert_eq!(v["complete"], !named, "{v}");
                    return (pages, with);
                }
            }
        }
    };
    // Searched itself, its state is told on every page.
    assert_eq!(entries(json!({})), (4, 4));
    let only = json!({"scope": {"repos": ["fixtures/one00"]}});
    assert_eq!(entries(only), (2, 0));
    let only = json!({"query": "type:commit repo:one00"});
    assert_eq!(entries(only), (2, 0));
}

/// The frozen evaluation arms cut a long `read_file` text where they always
/// did, and name no line to go on with; the default arm's window, and a
/// live evaluation arm's, ends after a whole line where one page of the
/// client is full (`page::PAGE_BYTES`), and names the next one.
#[test]
fn the_evaluation_arms_keep_their_cut_texts() {
    let g = Repo::new();
    let content: String = (1..=700)
        .map(|i| format!("{i:04} {}\n", "x".repeat(200)))
        .collect();
    let tip = g.commit(&g.file("f", &content), &[], PLAIN, "c\n", 1);
    let args = json!({"repo": REPO, "path": "f"});
    let read = |arm: Option<Arm>| -> ToolOutput {
        let set = match arm {
            Some(arm) => Toolset::new(arm, None).unwrap(),
            None => Toolset::default(),
        };
        output(&g.core_with(&tip, set), "read_file", &args)
    };
    let body = |out: &ToolOutput| -> String {
        let lines = out.structured["results"]["lines"].as_array().unwrap();
        let line = |l: &Value| format!("\n{}: {}", l[0], l[1].as_str().unwrap());
        let text: String = lines.iter().map(line).collect();
        assert!(text.len() > MAX_TEXT_BYTES);
        text
    };
    for arm in [Arm::Search1, Arm::SearchRanked1] {
        let out = read(Some(arm));
        let (kept, facts) = out.text.split_once(&format!("{CUT}{CUT}\n")).unwrap();
        assert!(!out.text.contains("next_offset"), "{arm}");
        let (_, lines) = kept.split_once('\n').unwrap();
        assert!(body(&out)[1..].starts_with(lines), "{arm}");
        let room = MAX_TEXT_BYTES - facts.len() - 2 * CUT.len() - 1;
        assert_eq!(kept.len(), room - CUT.len(), "{arm}");
    }
    let whole = body(&read(Some(Arm::Search1)));
    for arm in [None, Some(Arm::Search)] {
        let out = read(arm);
        assert!(!out.text.contains(CUT), "{arm:?}");
        assert!(
            out.text.len() <= lanternfish_server::page::PAGE_BYTES,
            "{arm:?}"
        );
        // Every line of the window is in the text, and the line it names
        // is the one after them, in the text and in the JSON.
        let shown = out.structured["results"]["lines"].as_array().unwrap();
        let line = |l: &Value| format!("\n{}: {}", l[0], l[1].as_str().unwrap());
        let lines: String = shown.iter().map(line).collect();
        assert!(out.text.contains(&lines), "{arm:?}");
        let rest = whole.strip_prefix(&lines).unwrap();
        let next = out
            .text
            .lines()
            .find_map(|l| l.strip_prefix("next_offset: "));
        let next = next.unwrap();
        assert!(rest.starts_with(&format!("\n{next}: ")), "{arm:?}");
        assert_eq!(out.structured["results"]["next_offset"].to_string(), next);
        assert_eq!(out.structured["complete"], false, "{arm:?}");
    }
}
