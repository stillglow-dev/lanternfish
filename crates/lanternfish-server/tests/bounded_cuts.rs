//! An answer that is bounded in what a row holds, and cut in how many rows
//! it has, says both: a list of parents, an earlier path, a message or a
//! listing that was cut never hides behind the end of the page, nor the end
//! of the page behind them.

#[path = "support/raw_repo.rs"]
mod raw_repo;

use lanternfish_server::admission::Budgets;
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::toolset::Toolset;
use raw_repo::{
    ENVELOPE_BYTES, PLAIN, REPO, Repo, answer, budget_entries, bytes, refused_in_error_mode,
};
use serde_json::{Value, json};

fn core(g: &Repo, tip: &str, budgets: Budgets) -> Core {
    let cfg = CoreConfig {
        budgets,
        toolset: Toolset::default().with_history(true).unwrap(),
        ..Default::default()
    };
    g.core_of(tip, cfg)
}

fn limited(response_bytes: usize) -> Budgets {
    Budgets {
        response_bytes,
        ..Budgets::default()
    }
}

/// The cuts an answer names: `kind`, then `also`.
fn cuts(v: &Value) -> Vec<&str> {
    let t = &v["truncation_reason"];
    let also = t["also"].as_array().into_iter().flatten();
    std::iter::once(&t["kind"])
        .chain(also)
        .filter_map(Value::as_str)
        .collect()
}

/// Checks the cuts, and that an answer with any is not complete and is
/// refused where a short answer is not wanted.
fn assert_cuts(core: &Core, tool: &str, args: &Value, want: &[&str]) -> Value {
    let v = answer(core, tool, args);
    assert_eq!(cuts(&v), want, "{tool} {args}: {:.2000}", v.to_string());
    assert_eq!(v["complete"], want.is_empty(), "{tool} {args}");
    if want.contains(&"budget") {
        assert!(!budget_entries(&v).is_empty(), "{tool} {args}");
        refused_in_error_mode(core, tool, args);
    }
    v
}

/// Six files with names no call can name, then six ordinary ones; the
/// second commit changes them all and has 101 parents and a long message.
fn history() -> (Repo, String, String) {
    let g = Repo::new();
    let tree = |text: &str| {
        let b = g.blob(text);
        let long = (0..6).map(|i| (format!("a{i}{}", "p".repeat(5_000)), b.clone()));
        let short = (0..6).map(|i| (format!("b{i}"), b.clone()));
        g.tree(&long.chain(short).collect::<Vec<_>>())
    };
    let (old, new) = (tree("needle one\n"), tree("needle two\n"));
    let parents: Vec<String> = (0..101)
        .map(|n| g.commit(&old, &[], PLAIN, "p\n", n))
        .collect();
    let tip = g.commit(&new, &parents, PLAIN, &"m".repeat(70_000), 200);
    (g, parents[0].clone(), tip)
}

#[test]
fn a_page_of_changes_names_its_end_and_what_its_rows_leave_out() {
    let (g, base, tip) = history();
    let c = core(&g, &tip, Budgets::default());
    let args = |k: usize| json!({"repo": REPO, "base": base, "head": "main", "k": k});
    assert_cuts(&c, "compare_revisions", &args(100), &["budget"]);
    let first = assert_cuts(&c, "compare_revisions", &args(6), &["k_limit", "budget"]);
    // The page after the long names leaves nothing out.
    let mut rest = args(5);
    rest["cursor"] = first["results"]["cursor"].clone();
    assert_cuts(&c, "compare_revisions", &rest, &["k_limit"]);
    let c = core(&g, &tip, limited(10_000));
    assert_cuts(&c, "compare_revisions", &args(100), &["cap", "budget"]);
}

#[test]
fn a_commit_names_its_page_its_parents_and_its_message() {
    let (g, _, tip) = history();
    let c = core(&g, &tip, Budgets::default());
    let args = |k: usize| json!({"repo": REPO, "commit": tip, "k": k});
    let v = assert_cuts(&c, "read_commit", &args(100), &["budget", "cap"]);
    assert_eq!(v["results"]["message_cut"], true);
    let all = ["k_limit", "budget", "cap"];
    let v = assert_cuts(&c, "read_commit", &args(1), &all);
    assert!(v["results"]["cursor"].is_string());
    assert!(bytes(&v) <= Budgets::default().response_bytes + ENVELOPE_BYTES);

    let args = |k: usize| json!({"repo": REPO, "k": k});
    assert_cuts(&c, "list_commits", &args(200), &["budget"]);
    assert_cuts(&c, "list_commits", &args(1), &["k_limit", "budget"]);
}

/// A message that made room for a patch, on a page that `k` ended.
#[test]
fn a_message_that_made_room_is_named_next_to_the_end_of_the_page() {
    let g = Repo::new();
    let text = format!("{}\n", "y".repeat(390)).repeat(390);
    let files: Vec<(String, String)> = (0..2).map(|i| (format!("f{i}"), g.blob(&text))).collect();
    let id = g.commit(&g.tree(&files), &[], PLAIN, &"\u{1}".repeat(30_000), 1);
    let c = core(&g, &id, Budgets::default());
    let args = json!({"repo": REPO, "commit": id, "patch": true, "k": 1});
    let v = assert_cuts(&c, "read_commit", &args, &["k_limit", "cap"]);
    assert_eq!(v["results"]["message_cut"], true);
    assert!(v["results"]["changes"][0]["patch"].is_string());
    assert!(v["results"]["message"].as_str().unwrap().len() < 2_000);
}

#[test]
fn a_blame_names_its_end_and_the_paths_it_cut() {
    let g = Repo::new();
    let body: String = (0..40).map(|i| format!("line {i}\n")).collect();
    let first = g.file(&"p".repeat(5_000), &body);
    let first = g.commit(&first, &[], PLAIN, "c\n", 1);
    let t = g.file("f", &body.replace("line 0\n", "changed\n"));
    let tip = g.commit(&t, &[first], PLAIN, "c\n", 2);
    let args = json!({"repo": REPO, "path": "f"});
    let c = core(&g, &tip, Budgets::default());
    assert_cuts(&c, "blame", &args, &["cap", "budget"]);
    let mut few = args.clone();
    few["end_line"] = json!(3);
    assert_cuts(&c, "blame", &few, &["budget"]);
}

#[test]
fn a_list_of_places_names_both_ends_and_marks_the_paths() {
    let (g, _, tip) = history();
    let c = core(&g, &tip, limited(10_000));
    let target = json!({"snippet": "needle two"});
    for (tool, args) in [
        ("glob", json!({"pattern": "**", "k": 5})),
        ("where_else", json!({"target": target, "k": 5})),
    ] {
        let v = answer(&c, tool, &args);
        assert_eq!(cuts(&v), ["cap", "k_limit"], "{tool}");
        assert_eq!(v["complete"], false, "{tool}");
        assert!(!budget_entries(&v).is_empty(), "{tool}: a path is cut");
        assert!(bytes(&v) <= 10_000 + ENVELOPE_BYTES, "{tool}");
    }
}
