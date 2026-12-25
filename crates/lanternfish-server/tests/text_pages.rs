//! Pages that end where their text does: they keep the limits of an
//! answer, hold little more memory than the whole page, and leave the texts
//! of the evaluation arms alone.
//!
//! Heap bytes are counted with a global allocator, per thread, so the tests
//! can run at once.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

use lanternfish_core::Engine;
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{SpikeSnapshot, StaticSource};
use lanternfish_server::tools::{self, MAX_TEXT_BYTES, ToolOutput};
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::RefSetVisibility;
use serde_json::{Value, json};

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

/// Every page of every paged history tool, in both formats, keeps to the
/// response limit and the text limit, and building it holds at most a few
/// copies of a page more than building the page that ignores its text (the
/// web UI's).
#[test]
fn a_page_cut_to_its_text_keeps_the_limits() {
    /// Over the page that is not cut.
    const MORE: usize = 8 << 20;
    let g = Repo::new();
    let n = 120;
    let tip = wide_history(&g, n);
    let before = g.piped(&["rev-parse", &format!("{tip}^")], b"");
    let core = g.core(&tip);
    let limit = Budgets::default().response_bytes + ENVELOPE_BYTES;
    let bob = Principal::user("bob");
    let mut over = Vec::new();
    for (tool, args) in [
        ("list_commits", json!({"repo": REPO, "k": 200})),
        ("file_history", json!({"repo": REPO, "path": "f", "k": 200})),
        ("blame", json!({"repo": REPO, "path": "f"})),
        (
            "line_history",
            json!({"repo": REPO, "path": "f", "start_line": 1, "end_line": n, "k": 200}),
        ),
        (
            "read_commit",
            json!({"repo": REPO, "commit": tip, "patch": true, "k": 10_000}),
        ),
        (
            "read_commit",
            json!({"repo": REPO, "commit": tip, "k": 10_000}),
        ),
        (
            "compare_revisions",
            json!({"repo": REPO, "base": before, "head": tip, "patch": true, "k": 10_000}),
        ),
        (
            "compare_revisions",
            json!({"repo": REPO, "base": before, "head": tip, "k": 10_000}),
        ),
        (
            "search_code",
            json!({"query": "type:commit", "syntax": "zoekt", "k": 200}),
        ),
    ] {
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
    }
    assert!(over.is_empty(), "{}", over.join("\n"));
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
    let one = m.repos.remove(0);
    for r in 0..REPOS {
        let mut repo = one.clone();
        repo.repo_id = format!("fixtures/r{r:02}-{}", "n".repeat(150));
        m.repos.push(repo);
    }
    m.validate().unwrap();
    let idx = g.dir.path().join("many");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let clock = Arc::new(ManualClock::fixed());
    let vis = RefSetVisibility::from_rules([("bob", &["fixtures/*"][..])], clock.now()).unwrap();
    let core = Core::with_config(
        Arc::new(StaticSource::new(Arc::new(
            SpikeSnapshot::open(&m, &idx, 1).unwrap(),
        ))),
        Arc::new(vis),
        clock,
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            ..Default::default()
        },
    );
    for format in ["concise", "detailed"] {
        let mut args = json!({"query": "type:commit", "syntax": "zoekt", "k": 200,
                              "response_format": format});
        let mut texts = Vec::new();
        loop {
            assert!(texts.len() < 100, "{format}: no progress");
            let out = output(&core, "search_code", &args);
            assert!(!out.text.contains("text truncated"), "{format}");
            texts.push(out.text);
            match cursor(&out.structured) {
                Some(c) => args["cursor"] = json!(c),
                None => break,
            }
        }
        assert!(texts.len() > 2, "{format}: {} pages", texts.len());
        assert!(texts[0].contains("history_unavailable"), "{format}");
        let all = texts.concat();
        for i in 0..DEEP {
            let seen = all.matches(&format!("c{i:02}. ")).count();
            assert_eq!(seen, REPOS, "{format}: {i}");
        }
    }
}

/// The evaluation arms cut a long `read_file` text where they always did,
/// and name no line to go on with; the default arm's text ends after a
/// whole line and names the next one.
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
    for arm in [Arm::Search, Arm::Search1, Arm::SearchRanked1] {
        let out = read(Some(arm));
        let (kept, facts) = out.text.split_once(&format!("{CUT}{CUT}\n")).unwrap();
        assert!(!out.text.contains("next_offset"), "{arm}");
        let (_, lines) = kept.split_once('\n').unwrap();
        assert!(body(&out)[1..].starts_with(lines), "{arm}");
        let room = MAX_TEXT_BYTES - facts.len() - 2 * CUT.len() - 1;
        assert_eq!(kept.len(), room - CUT.len(), "{arm}");
    }
    let out = read(None);
    let (kept, facts) = out.text.split_once(&format!("{CUT}\n")).unwrap();
    let (_, lines) = kept.split_once('\n').unwrap();
    let rest = body(&out)[1..].strip_prefix(lines).unwrap().to_owned();
    let next = facts.lines().next().unwrap();
    let next = next.strip_prefix("next_offset: ").unwrap();
    assert!(rest.starts_with(&format!("\n{next}: ")));
}
