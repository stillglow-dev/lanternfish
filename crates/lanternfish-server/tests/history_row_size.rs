//! The size of a history answer when one row is much larger than usual:
//! a commit that changed very many ranges of a file, one with very many
//! parents, long identities and messages whose characters take six bytes
//! each in JSON, and long earlier paths. Whatever a row holds, the answer
//! keeps to the response limit and says what it left out.

#[path = "support/raw_repo.rs"]
mod raw_repo;

use std::collections::BTreeSet;

use lanternfish_server::admission::Budgets;
use lanternfish_server::core::Core;
use raw_repo::{
    ENVELOPE_BYTES, PLAIN, REPO, Repo, answer, budget_entries, bytes, cursor_pages, output,
    refused_in_error_mode,
};
use serde_json::{Value, json};

/// A history whose line 1 of `f` is followed into `2^levels` ranges: each
/// level is a merge whose two sides place the lines at different offsets
/// of one earlier file. Returns the tip and the commit that changed every
/// one of those lines at once.
fn many_ranges(g: &Repo, levels: usize) -> (String, String) {
    type Line = (bool, String);
    let text = |v: &[Line]| v.iter().map(|(_, l)| format!("{l}\n")).collect::<String>();
    // The followed lines, or the other ones, renamed so each is unique.
    let rename = |v: &[Line], followed: bool, tag: &str| -> Vec<Line> {
        v.iter()
            .enumerate()
            .map(|(i, (t, l))| {
                let l = if *t == followed {
                    format!("{tag}{i}")
                } else {
                    l.clone()
                };
                (*t, l)
            })
            .collect()
    };
    // Contents from the tip down.
    let mut merges: Vec<Vec<Line>> = vec![vec![(true, "tip".into())]];
    let mut sides = Vec::new();
    for k in 0..levels {
        let m = merges.last().unwrap();
        let mut below = Vec::new();
        let mut pair = Vec::new();
        for s in ["a", "b"] {
            let changed = rename(m, true, &format!("{s}{k}-"));
            let spaced = rename(&changed, false, &format!("{s}{k}x"));
            if s == "b" {
                below.push((false, format!("mid{k}")));
            }
            below.extend(spaced.iter().cloned());
            pair.push([text(&spaced), text(&changed)]);
        }
        sides.push(pair);
        merges.push(below);
    }
    // Commits from the oldest up.
    let mut n = 0;
    let mut commit = |content: &str, parents: &[String]| {
        n += 1;
        g.commit(&g.file("f", content), parents, PLAIN, "c\n", n)
    };
    let deepest = merges.last().unwrap();
    let root = commit(&text(&rename(deepest, true, "root")), &[]);
    let wide = commit(&text(deepest), &[root]);
    let mut at = wide.clone();
    for k in (0..levels).rev() {
        let tips: Vec<String> = sides[k]
            .iter()
            .map(|[spaced, changed]| {
                let c = commit(spaced, std::slice::from_ref(&at));
                commit(changed, &[c])
            })
            .collect();
        at = commit(&text(&merges[k]), &tips);
    }
    (at, wide)
}

fn line_args() -> Value {
    json!({"repo": REPO, "path": "f", "start_line": 1, "end_line": 1, "k": 200})
}

fn row_of(v: &Value, id: &str) -> Value {
    v["results"]["commits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["commit"] == id)
        .unwrap_or_else(|| panic!("{id} is not listed"))
        .clone()
}

/// A row whose ranges are more than one answer holds keeps its commit
/// data, gives no ranges with reason `budget`, and is counted in
/// `skipped`; the rows are the same whatever the page size.
#[test]
fn line_history_row_with_too_many_ranges_keeps_its_commit() {
    let g = Repo::new();
    let (tip, wide) = many_ranges(&g, 13);
    let core = g.core(&tip);
    let o = output(&core, "line_history", &line_args());
    let v = o.structured;
    let limit = Budgets::default().response_bytes;
    assert!(bytes(&v) <= limit, "{} bytes", bytes(&v));
    let row = row_of(&v, &wide);
    assert_eq!(row["ranges"], Value::Null);
    assert_eq!(row["reason"], "budget");
    assert_eq!(row["author"]["name"], "A");
    assert_eq!(row["subject"], "c");
    assert!(o.text.contains("(ranges withheld: budget)"), "{}", o.text);
    // The commit and the root before it, which added every line.
    let e = budget_entries(&v);
    assert_eq!(e.len(), 1, "{e:?}");
    assert_eq!(e[0]["count"], 2);
    assert!(
        e[0]["suggested"]["hint"]
            .as_str()
            .unwrap()
            .contains("git log -L"),
        "{e:?}"
    );
    assert_eq!(v["complete"], false);
    assert_eq!(v["truncation_reason"]["kind"], "budget");
    refused_in_error_mode(&core, "line_history", &line_args());

    let mut args = line_args();
    args["k"] = json!(3);
    let mut rows = Vec::new();
    loop {
        let p = answer(&core, "line_history", &args);
        rows.extend(p["results"]["commits"].as_array().unwrap().clone());
        let Some(c) = p["results"]["cursor"].as_str() else {
            break;
        };
        args["cursor"] = json!(c);
    }
    assert_eq!(json!(rows), v["results"]["commits"]);
}

/// A row with many ranges that one answer does hold is served whole.
#[test]
fn line_history_row_that_fits_keeps_every_range() {
    let g = Repo::new();
    let (tip, wide) = many_ranges(&g, 10);
    let v = answer(&g.core(&tip), "line_history", &line_args());
    let row = row_of(&v, &wide);
    assert_eq!(row["ranges"].as_array().unwrap().len(), 1 << 10);
    assert_eq!(row.get("reason"), None);
    assert!(budget_entries(&v).is_empty(), "{}", v["skipped"]);
}

/// `list_commits` and `read_commit` serve the first 100 parents of a
/// commit with more, with the full number and a mark, a `budget` entry
/// and `complete: false`. A commit with exactly 100 is served whole.
#[test]
fn a_commit_with_more_than_a_hundred_parents_says_the_list_is_cut() {
    let g = Repo::new();
    let t = g.file("f", "x\n");
    let old: Vec<String> = (0..101)
        .map(|n| g.commit(&t, &[], PLAIN, "p\n", n))
        .collect();
    let at_limit = g.commit(&t, &old[..100], PLAIN, "hundred\n", 200);
    let mut parents = old.clone();
    parents[0] = at_limit.clone();
    let over = g.commit(&t, &parents, PLAIN, "over\n", 201);
    let core = g.core(&over);

    let args = json!({"repo": REPO, "k": 200});
    let v = answer(&core, "list_commits", &args);
    let row = row_of(&v, &over);
    assert_eq!(row["parents"], json!(parents[..100]));
    assert_eq!(row["parent_count"], 101);
    assert_eq!(row["parents_cut"], true);
    let whole = row_of(&v, &at_limit);
    assert_eq!(whole["parents"], json!(old[..100]));
    assert_eq!(whole.get("parent_count"), None);
    assert_eq!(whole.get("parents_cut"), None);
    let e = budget_entries(&v);
    assert_eq!(e.len(), 1, "{e:?}");
    assert_eq!(e[0]["count"], 1);
    assert_eq!(v["complete"], false);
    assert_eq!(v["truncation_reason"]["kind"], "budget");
    refused_in_error_mode(&core, "list_commits", &args);
    // A page that stops for `k` still names its continuation.
    let v = answer(&core, "list_commits", &json!({"repo": REPO, "k": 1}));
    assert_eq!(v["truncation_reason"]["kind"], "k_limit");
    assert_eq!(v["truncation_reason"]["also"], json!(["budget"]));
    assert_eq!(budget_entries(&v).len(), 1);
    assert!(v["results"]["cursor"].is_string());

    let args = json!({"repo": REPO, "commit": over});
    let v = answer(&core, "read_commit", &args);
    assert_eq!(v["results"]["parents"], json!(parents[..100]));
    assert_eq!(v["results"]["parent_count"], 101);
    assert_eq!(v["results"]["parents_cut"], true);
    assert_eq!(v["results"]["diff_against"], "first parent");
    assert_eq!(budget_entries(&v).len(), 1);
    assert_eq!(v["complete"], false);
    assert_eq!(v["truncation_reason"]["kind"], "budget");
    refused_in_error_mode(&core, "read_commit", &args);
    let v = answer(
        &core,
        "read_commit",
        &json!({"repo": REPO, "commit": at_limit}),
    );
    assert_eq!(v["results"]["parents"].as_array().unwrap().len(), 100);
    assert_eq!(v["results"].get("parents_cut"), None);
    assert_eq!(v["complete"], true, "{}", v["skipped"]);
}

/// The note on an author that holds U+FFFD is part of the page: a page that
/// is full with it holds a commit less, not more bytes.
#[test]
fn a_page_of_commits_leaves_room_for_the_query_note() {
    let g = Repo::new();
    let t = g.file("f", "x\n");
    let who = ("caf\u{FFFD}", "a@x");
    let mut tip = g.commit(&t, &[], who, "c\n", 0);
    for n in 1..40 {
        tip = g.commit(&t, &[tip], who, "c\n", n);
    }
    for limit in (3000..3400).step_by(20) {
        let core = g.core_limited(&tip, limit, OUTPUT);
        let v = answer(
            &core,
            "list_commits",
            &json!({"repo": REPO, "author": "caf\u{FFFD}", "k": 40}),
        );
        let commits = &v["results"]["commits"];
        let n = commits.as_array().unwrap().len();
        assert!((2..40).contains(&n), "{n}");
        let note = v["query_note"].as_str().unwrap();
        let all = bytes(commits) + CURSOR_BYTES + note.len();
        assert!(all <= limit, "{all} bytes, over {limit}");
    }
}

/// The message counts by its size in JSON, and what it takes is not
/// given to the changed files a second time: the page is within the
/// limit, and the pages still list every file once.
#[test]
fn read_commit_counts_its_message_and_identities() {
    let g = Repo::new();
    let blob = g.blob("x\n");
    let files: Vec<(String, String)> = (0..1500)
        .map(|i| (format!("file-{i:05}"), blob.clone()))
        .collect();
    let message = "\u{1}".repeat(70_000);
    let long = "\u{1}".repeat(600);
    let id = g.commit(&g.tree(&files), &[], (&long, &long), &message, 1);
    let core = g.core(&id);
    let limit = Budgets::default().response_bytes;
    let mut args = json!({"repo": REPO, "commit": id, "patch": true, "k": 10_000});
    let mut paths = Vec::new();
    loop {
        let v = answer(&core, "read_commit", &args);
        assert!(bytes(&v) <= limit + ENVELOPE_BYTES, "{} bytes", bytes(&v));
        assert_eq!(v["results"]["message_cut"], true);
        assert_eq!(v["complete"], false);
        for c in v["results"]["changes"].as_array().unwrap() {
            assert!(c["patch"].is_string(), "{c}");
            paths.push(c["path"].as_str().unwrap().to_owned());
        }
        let Some(c) = v["results"]["cursor"].as_str() else {
            assert_eq!(v["truncation_reason"]["kind"], "cap");
            break;
        };
        args["cursor"] = json!(c);
    }
    let want: Vec<String> = files.into_iter().map(|(p, _)| p).collect();
    assert_eq!(paths, want);
}

/// A file of `n` lines, each last changed by its own commit, under one
/// long identity whose characters take six bytes each in JSON.
fn one_commit_per_line(g: &Repo, n: usize) -> String {
    let long = "\u{1}".repeat(600);
    let mut lines: Vec<String> = (0..n).map(|i| format!("old {i}")).collect();
    let mut at: Vec<String> = Vec::new();
    for i in 0..n {
        lines[i] = format!("new {i}");
        let t = g.file("f", &(lines.join("\n") + "\n"));
        at = vec![g.commit(&t, &at, (&long, &long), &long, i)];
    }
    at.remove(0)
}

/// Rows listed without their ranges are counted on the page that lists
/// them: the row that did not fit a page is counted on the next one only.
#[test]
fn line_history_counts_withheld_ranges_on_their_own_page() {
    let g = Repo::new();
    let mut at: Vec<String> = Vec::new();
    for i in 0..24 {
        let text = ["one\ntwo\n", "one\0\ntwo\n"][i % 2];
        at = vec![g.commit(&g.file("f", text), &at, PLAIN, "c\n", i)];
    }
    // The tip is text again.
    let tip = g.commit(&g.file("f", "one\ntwo\n"), &at, PLAIN, "c\n", 24);
    let core = g.core_limited(&tip, 1500, OUTPUT);
    let args = json!({"repo": REPO, "path": "f", "start_line": 1, "end_line": 2, "k": 200});
    let pages = cursor_pages(&core, "line_history", &args);
    assert!(pages.len() > 2, "{} pages", pages.len());
    let mut withheld = 0;
    for v in &pages {
        let rows = v["results"]["commits"].as_array().unwrap();
        let without = rows.iter().filter(|r| r["reason"].is_string()).count() as u64;
        let counted: u64 = v["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["reason"] != "merge_side_history")
            .map(|e| e["count"].as_u64().unwrap())
            .sum();
        assert_eq!(counted, without, "{v}");
        withheld += without;
    }
    assert!(withheld > 20, "{withheld}");
}

/// Follow `blame` from line 1 by the answer's own hint to the last line.
fn blame_pages(core: &Core) -> Vec<Value> {
    let mut out = Vec::new();
    let mut from = 1;
    loop {
        let v = answer(
            core,
            "blame",
            &json!({"repo": REPO, "path": "f", "start_line": from}),
        );
        let end = v["results"]["end_line"].as_u64().unwrap();
        assert!(end >= from, "no progress at line {from}");
        let last = end == v["results"]["total_lines"].as_u64().unwrap();
        if !last {
            assert_eq!(v["complete"], false);
            let hint = v["truncation_reason"]["hint"].as_str().unwrap();
            assert!(hint.contains(&format!("start_line {}", end + 1)), "{hint}");
        }
        out.push(v);
        if last {
            return out;
        }
        from = end + 1;
    }
}

/// The commits a blame names count with its lines: it stops at the line
/// that does not fit, and the next call starts there.
#[test]
fn blame_counts_the_commits_its_lines_name() {
    let g = Repo::new();
    let core = g.core(&one_commit_per_line(&g, 60));
    let limit = Budgets::default().response_bytes;
    let pages = blame_pages(&core);
    assert!(pages.len() > 1);
    let mut lines = Vec::new();
    for v in &pages {
        assert!(bytes(v) <= limit + ENVELOPE_BYTES, "{} bytes", bytes(v));
        for l in v["results"]["lines"].as_array().unwrap() {
            let c = l["commit"].as_str().unwrap();
            assert!(v["results"]["commits"][c].is_object(), "{l}");
            lines.push(l["line"].as_u64().unwrap());
        }
    }
    assert_eq!(lines, (1..=60).collect::<Vec<u64>>());
}

/// The first line is always served, with its commit. An earlier path
/// longer than any path a call can name is cut and marked, so that line
/// fits too, and the answer says so.
#[test]
fn blame_cuts_an_earlier_path_no_call_can_name() {
    let g = Repo::new();
    let long = "p".repeat(300_000);
    let body = "one\ntwo\nthree\nfour\nfive\nsix\n";
    let first = g.commit(&g.file(&long, body), &[], PLAIN, "c\n", 1);
    let t = g.file("f", &body.replace("one", "ONE"));
    let tip = g.commit(&t, std::slice::from_ref(&first), PLAIN, "c\n", 2);
    let core = g.core(&tip);
    let args = json!({"repo": REPO, "path": "f"});
    let v = answer(&core, "blame", &args);
    assert!(bytes(&v) <= ENVELOPE_BYTES * 2, "{} bytes", bytes(&v));
    let r = &v["results"];
    assert_eq!(r["lines"].as_array().unwrap().len(), 6);
    assert_eq!(r["lines"][0].get("orig_path"), None);
    assert_eq!(r["lines"][0].get("orig_path_cut"), None);
    assert_eq!(r["lines"][1]["orig_path"], long[..4096]);
    assert_eq!(r["lines"][1]["orig_path_cut"], true);
    let previous = &r["commits"][&tip]["previous"];
    assert_eq!(previous["commit"], first);
    assert_eq!(previous["path"], long[..4096]);
    assert_eq!(previous["path_cut"], true);
    let e = budget_entries(&v);
    assert_eq!(e.len(), 1, "{e:?}");
    assert_eq!(e[0]["count"], 6);
    assert_eq!(v["complete"], false);
    assert_eq!(v["truncation_reason"]["kind"], "budget");
    refused_in_error_mode(&core, "blame", &args);
}

/// More output than any of these histories makes git write.
const OUTPUT: u64 = 1 << 30;
/// Commits one `list_commits` call walks.
const WALKED: usize = 200_000;
/// What a page keeps free for its cursor.
const CURSOR_BYTES: usize = 160;

/// A row is served whole when it and a cursor take exactly the response
/// limit, and without its ranges one byte below. What it takes then is
/// what counts: the page goes on with the rows after it.
#[test]
fn line_history_decides_a_row_by_its_exact_size() {
    let g = Repo::new();
    let (tip, wide) = many_ranges(&g, 8);
    let args = line_args();
    let whole = answer(&g.core(&tip), "line_history", &args);
    let row = row_of(&whole, &wide);
    assert_eq!(row["ranges"].as_array().unwrap().len(), 1 << 8);
    let size = bytes(&row) + 1;

    let served = |response_bytes: usize| -> Vec<Value> {
        let core = g.core_limited(&tip, response_bytes, OUTPUT);
        cursor_pages(&core, "line_history", &args)
    };
    let find = |pages: &[Value]| -> (usize, Value) {
        pages
            .iter()
            .enumerate()
            .find_map(|(i, v)| {
                let rows = v["results"]["commits"].as_array().unwrap();
                rows.iter()
                    .find(|r| r["commit"] == wide)
                    .map(|r| (i, r.clone()))
            })
            .unwrap()
    };
    assert_eq!(find(&served(size + CURSOR_BYTES)).1, row);
    let below = served(size + CURSOR_BYTES - 1);
    let (at, cut) = find(&below);
    assert_eq!(cut["ranges"], Value::Null);
    assert_eq!(cut["reason"], "budget");
    assert!(at < below.len());
    // Every page is full: the first row of the next one did not fit it.
    let rows = |v: &Value| v["results"]["commits"].as_array().unwrap().clone();
    for w in below.windows(2) {
        let used: usize = rows(&w[0]).iter().map(|r| bytes(r) + 1).sum();
        let next = bytes(&rows(&w[1])[0]) + 1;
        assert!(
            used + next + CURSOR_BYTES > size + CURSOR_BYTES - 1,
            "a page stopped at {used} bytes before a row of {next}"
        );
    }
}

/// A page that is short for another reason too, a walk that stopped or a
/// commit too large to check, says both in its one entry.
#[test]
fn a_cut_row_and_another_shortfall_are_both_disclosed() {
    // list_commits: a commit with too many parents, then more commits by
    // someone else than one call walks.
    let g = Repo::new();
    let t = g.file("f", "x\n");
    let mut chain = String::new();
    for n in 0..WALKED + 10 {
        chain.push_str(&format!(
            "commit refs/heads/chain\ncommitter B <b@x> {} +0000\ndata 1\nc\n",
            1_600_000_000 + n
        ));
    }
    g.piped(&["fast-import", "--quiet"], chain.as_bytes());
    let at = g.piped(&["rev-parse", "refs/heads/chain"], b"");
    let tip = g.commit(&t, &vec![at; 101], PLAIN, "over\n", 300);
    let args = json!({"repo": REPO, "author": "A", "k": 200});
    let v = answer(&g.core(&tip), "list_commits", &args);
    let e = budget_entries(&v);
    assert_eq!(e.len(), 1, "{e:?}");
    let hint = e[0]["suggested"]["hint"].as_str().unwrap();
    assert!(hint.contains("continue the history walk"), "{hint}");
    assert!(hint.contains("more than 100 parents"), "{hint}");
    assert_eq!(e[0]["count"], 1);

    // line_history: over the rows with too many ranges, a commit that also
    // changes more paths than a comparison lists, and one that undoes it.
    let g = Repo::new();
    let (many, _) = many_ranges(&g, 13);
    let blob = g.blob("x");
    let mut entry = format!("100644 blob {blob}");
    for _ in 0..5 {
        let listing: String = (0..10)
            .map(|i| format!("{entry}\t{i}{}\n", "n".repeat(60_000)))
            .collect();
        entry = format!("040000 tree {}", g.piped(&["mktree"], listing.as_bytes()));
    }
    let f = g.blob("again\n");
    let wide = g.piped(
        &["mktree"],
        format!("{entry}\td\n100644 blob {f}\tf\n").as_bytes(),
    );
    let big = g.commit(&wide, &[many], PLAIN, "c\n", 200);
    let tip = g.commit(
        &g.file("f", "again\n"),
        std::slice::from_ref(&big),
        PLAIN,
        "c\n",
        201,
    );
    let v = answer(&g.core(&tip), "line_history", &line_args());
    assert_eq!(row_of(&v, &big)["reason"], "not_checked");
    let e = budget_entries(&v);
    assert_eq!(e.len(), 1, "{e:?}");
    let hint = e[0]["suggested"]["hint"].as_str().unwrap();
    assert!(hint.contains("not_checked"), "{hint}");
    assert!(hint.contains("git log -L"), "{hint}");
    assert_eq!(e[0]["count"], 1 + 2);

    // The same comparison asked for by itself stops too, and says so.
    let args = json!({"repo": REPO, "base": tip, "head": "main"});
    assert_eq!(
        answer(&g.core(&tip), "compare_revisions", &args)["complete"],
        true
    );
    let v = answer(
        &g.core(&tip),
        "read_commit",
        &json!({"repo": REPO, "commit": big}),
    );
    assert_eq!(v["complete"], false);
    assert!(!budget_entries(&v).is_empty(), "{}", v["skipped"]);
}

/// The lines a patch leaves out and those it shows are all of them.
#[test]
fn a_shortened_patch_counts_every_line_it_drops() {
    let g = Repo::new();
    let first = g.commit(&g.file("f", "x\n"), &[], PLAIN, "c\n", 1);
    let text: String = (0..1_000).map(|i| format!("{i}\n")).collect();
    let files = [
        ("f".to_owned(), g.blob("x\n")),
        ("new".to_owned(), g.blob(&text)),
    ];
    let tip = g.commit(&g.tree(&files), &[first], PLAIN, "c\n", 2);
    let args = json!({"repo": REPO, "commit": tip, "patch": true});
    let v = answer(&g.core(&tip), "read_commit", &args);
    let c = &v["results"]["changes"][0];
    let shown = c["patch"].as_str().unwrap();
    let shown = shown.lines().filter(|l| l.starts_with('+')).count() as u64;
    assert!(shown < 1_000);
    assert_eq!(shown + c["cut_lines"].as_u64().unwrap(), 1_000);
}

/// The lines of one blame answer take at most half the response limit,
/// and all of that half when there are more; with a limit nothing fits in,
/// one line a call is still served, with its commit.
#[test]
fn blame_gives_its_lines_half_the_answer_and_never_none() {
    let g = Repo::new();
    let text: String = (0..1_000)
        .map(|i| format!("{i:04}{}\n", "x".repeat(300)))
        .collect();
    let tip = g.commit(&g.file("f", &text), &[], PLAIN, "c\n", 1);
    let args = json!({"repo": REPO, "path": "f"});
    let limit = 100_000;
    let v = answer(&g.core_limited(&tip, limit, OUTPUT), "blame", &args);
    let sizes: Vec<usize> = v["results"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| bytes(l) + 1)
        .collect();
    let lines: usize = sizes.iter().sum();
    assert!(lines <= limit / 2, "{lines}");
    assert!(lines + sizes[0] + 8 > limit / 2, "{lines}");

    let g = Repo::new();
    let tip = one_commit_per_line(&g, 3);
    let pages = blame_pages(&g.core_limited(&tip, 1, OUTPUT));
    assert_eq!(pages.len(), 3);
    for v in &pages {
        let lines = v["results"]["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 1);
        let commit = lines[0]["commit"].as_str().unwrap();
        assert!(v["results"]["commits"][commit].is_object());
    }
}

/// The longest path a call can name is served whole, one byte more is cut.
#[test]
fn blame_cuts_an_earlier_path_only_past_the_longest_name() {
    for (len, was) in [(4096, false), (4097, true)] {
        let g = Repo::new();
        let long = "p".repeat(len);
        let first = g.commit(&g.file(&long, "one\ntwo\nthree\n"), &[], PLAIN, "c\n", 1);
        let t = g.file("f", "ONE\ntwo\nthree\n");
        let tip = g.commit(&t, &[first], PLAIN, "c\n", 2);
        let v = answer(&g.core(&tip), "blame", &json!({"repo": REPO, "path": "f"}));
        let l = &v["results"]["lines"][1];
        assert_eq!(l["orig_path"], long[..4096], "{len}");
        assert_eq!(l["orig_path_cut"] == true, was, "{len}");
        assert_eq!(v["complete"], !was, "{len}");
    }
}

/// A long message leaves no patch out that fits the answer without it, and
/// says how to get what it does leave out with an argument the tool has.
#[test]
fn read_commit_does_not_lose_a_patch_to_its_message() {
    let g = Repo::new();
    let text = |tag: &str| -> String {
        (0..390)
            .map(|i| format!("{tag}{i:04}{}\n", "y".repeat(390)))
            .collect()
    };
    let first = g.commit(&g.file("f", "x\n"), &[], PLAIN, "c\n", 1);
    let t = g.file("f", &text("n"));
    let plain = g.commit(&t, std::slice::from_ref(&first), PLAIN, "c\n", 2);
    let message = "\u{1}".repeat(70_000);
    let long = g.commit(&t, &[first], PLAIN, &message, 2);
    let tip = g.commit(&t, &[plain.clone(), long.clone()], PLAIN, "c\n", 3);
    let core = g.core(&tip);
    let read = |id: &str| {
        let args = json!({"repo": REPO, "commit": id, "patch": true});
        answer(&core, "read_commit", &args)
    };
    let want = read(&plain)["results"]["changes"][0]["patch"].clone();
    assert!(want.is_string(), "the patch fits by itself");
    let v = read(&long);
    assert_eq!(v["results"]["changes"][0]["patch"], want);
    assert_eq!(v["results"]["message_cut"], true);
    assert_eq!(v["complete"], false);
    assert!(!v.to_string().contains("path_glob"), "{v}");
}

/// Every page of `tool` for `args`, following the answer's cursor.
fn pages(core: &Core, tool: &str, args: &Value) -> Vec<Value> {
    if tool == "blame" {
        return blame_pages(core);
    }
    cursor_pages(core, tool, args)
}

/// The key of each row of a page, in order.
fn keys(tool: &str, v: &Value) -> Vec<String> {
    let r = &v["results"];
    let (rows, key) = match tool {
        "blame" => (&r["lines"], "line"),
        "read_commit" => (&r["changes"], "path"),
        "search_code" => (r, "commit"),
        _ => (&r["commits"], "commit"),
    };
    rows.as_array()
        .unwrap()
        .iter()
        .map(|x| x[key].to_string())
        .collect()
}

/// Every history tool over rows of unusual size: each page is within the
/// response limit and the fixed allowance, an answer that left something
/// out is not complete, and all pages together give every row once.
#[test]
fn history_answers_keep_to_the_response_limit() {
    let limit = Budgets::default().response_bytes + ENVELOPE_BYTES;
    let mut over = Vec::new();
    let mut check = |case: &str, core: &Core, tool: &str, args: Value, rows: usize, ks: &[u64]| {
        let mut seen: Option<Vec<String>> = None;
        for k in ks {
            let mut a = args.clone();
            a["k"] = json!(k);
            let all = pages(core, tool, &a);
            let most = all.iter().map(bytes).max().unwrap();
            println!(
                "{case}: {tool} k={k}: {} pages, most {most} bytes",
                all.len()
            );
            if most > limit {
                over.push(format!("{case}: {tool} k={k}: {most} bytes"));
            }
            for (i, v) in all.iter().enumerate() {
                let r = &v["results"];
                let cut = r["message_cut"] == true
                    || r["parents_cut"] == true
                    || r["commits"].as_array().is_some_and(|c| {
                        c.iter()
                            .any(|c| c["parents_cut"] == true || c["reason"] == "budget")
                    });
                if cut || i + 1 < all.len() {
                    assert_eq!(v["complete"], false, "{case}: {tool}");
                }
            }
            let got: Vec<String> = all.iter().flat_map(|v| keys(tool, v)).collect();
            let once: BTreeSet<&String> = got.iter().collect();
            assert_eq!(
                (got.len(), once.len()),
                (rows, rows),
                "{case}: {tool} k={k}"
            );
            assert_eq!(
                seen.get_or_insert_with(|| got.clone()),
                &got,
                "{case}: {tool}"
            );
        }
    };
    let ks: &[u64] = &[7, 200];
    let commits = json!({"repo": REPO});
    let path = json!({"repo": REPO, "path": "f"});
    let search = json!({"query": "type:commit", "syntax": "zoekt"});

    // Many ranges in one row: 13 merges that change the followed lines
    // (the four commits on the sides of each do not), over the commit that
    // changed every one of them and the root.
    let g = Repo::new();
    let (tip, _) = many_ranges(&g, 13);
    let core = g.core(&tip);
    let lines = json!({"repo": REPO, "path": "f", "start_line": 1, "end_line": 1});
    check("ranges", &core, "line_history", lines, 13 + 2, ks);
    check(
        "ranges",
        &core,
        "list_commits",
        commits.clone(),
        13 * 5 + 2,
        ks,
    );

    // Many parents, a long message and identity, and many files.
    let g = Repo::new();
    let long = "\u{1}".repeat(600);
    let blob = g.blob("x\n");
    let files: Vec<(String, String)> = (0..1500)
        .map(|i| (format!("file-{i:05}"), blob.clone()))
        .collect();
    let root = g.commit(&g.file("f", "x\n"), &[], (&long, &long), &long, 1);
    let message = "\u{1}".repeat(70_000);
    let many = vec![root; 20_000];
    let tip = g.commit(&g.tree(&files), &many, (&long, &long), &message, 2);
    let core = g.core(&tip);
    check(
        "parents",
        &core,
        "list_commits",
        commits.clone(),
        2,
        &[1, 200],
    );
    let read = json!({"repo": REPO, "commit": tip});
    check(
        "parents",
        &core,
        "read_commit",
        read.clone(),
        1501,
        &[400, 10_000],
    );
    let mut patch = read;
    patch["patch"] = json!(true);
    check("parents", &core, "read_commit", patch, 1501, &[400, 10_000]);

    // Long identities and subjects, one commit per line.
    let g = Repo::new();
    let core = g.core(&one_commit_per_line(&g, 60));
    check("identities", &core, "blame", path.clone(), 60, &[1]);
    check("identities", &core, "file_history", path, 60, ks);
    check("identities", &core, "list_commits", commits, 60, ks);
    check("identities", &core, "search_code", search, 60, ks);
    let lines = json!({"repo": REPO, "path": "f", "start_line": 1, "end_line": 60});
    check("identities", &core, "line_history", lines, 60, ks);

    assert!(over.is_empty(), "over {limit} bytes:\n{}", over.join("\n"));
}

/// An earlier path can be both too long and not valid UTF-8. It is cut and
/// marked, and marked as altered only where the part that is shown is.
#[test]
fn blame_marks_an_earlier_path_that_is_cut_and_altered() {
    for (at, altered) in [(10, true), (5_000, false)] {
        let g = Repo::new();
        let body = "one\ntwo\n";
        let mut name = vec![b'p'; 6_000];
        name[at] = 0xe9;
        let entry = format!("100644 blob {}\t", g.blob(body));
        let tree = g.piped(
            &["mktree", "-z"],
            &[entry.as_bytes(), &name, b"\0"].concat(),
        );
        let first = g.commit(&tree, &[], PLAIN, "c\n", 1);
        let t = g.file("f", "ONE\ntwo\n");
        let tip = g.commit(&t, std::slice::from_ref(&first), PLAIN, "c\n", 2);
        let v = answer(&g.core(&tip), "blame", &json!({"repo": REPO, "path": "f"}));
        let line = &v["results"]["lines"][1];
        assert!(line["orig_path"].as_str().unwrap().len() <= 4096);
        assert_eq!(line["orig_path_cut"], true);
        assert_eq!(line["orig_path_lossy"] == true, altered, "byte {at}");
        let previous = &v["results"]["commits"][&tip]["previous"];
        assert_eq!(previous["path_cut"], true);
        assert_eq!(previous["path_lossy"] == true, altered, "byte {at}");
        assert_eq!(v["complete"], false);
    }
}
