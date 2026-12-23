//! Review M5 (content-rules lane): the serve role over snapshots built
//! under non-legacy caps (1.5, 2 and 4 MiB, those within the content
//! ceiling). For each cap a file one byte under it, one exactly at it and one byte over it: the first two answer
//! by content, the third is path-only with `file_too_large` in every
//! answer that covers it (search, `list_tree`, `read_file`), and blocks a
//! `contains` negative (`verify_claims`). Before D42 only the 1 MiB
//! (`LEGACY_D2`) snapshot was ever served in a test.

#[path = "support/corpus.rs"]
mod corpus;

use std::path::Path;
use std::sync::Arc;

use lanternfish_core::{Engine, Manifest, SkipRules};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::AllVisible;
use serde_json::{Value, json};

const MIB: usize = 1 << 20;

fn sized(marker: &str, size: usize) -> String {
    let mut s = format!("{marker}\n");
    while s.len() < size {
        s.push_str("filler line of the content-caps corpus\n");
    }
    s.truncate(size);
    s
}

fn corpus(root: &Path, cap: usize) -> Manifest {
    corpus::make_corpus(
        root,
        "caps",
        vec![(
            "p/one",
            "main",
            vec![(
                "main",
                vec![
                    ("under.txt", sized("UNDER_CAP_MARKER", cap - 1)),
                    ("at.txt", sized("AT_CAP_MARKER", cap)),
                    ("over.txt", sized("OVER_CAP_MARKER", cap + 1)),
                    ("small.txt", "SMALL_CAP_MARKER\n".into()),
                ],
            )],
        )],
    )
}

fn core_for(m: &Manifest, dir: &Path, rules: &SkipRules) -> Core {
    std::fs::create_dir_all(dir).unwrap();
    let mut e = SpikeEngine::legacy_d2().with_rules(rules.clone());
    e.index(m, dir).unwrap();
    let snap = SpikeSnapshot::open(m, dir, 1).unwrap();
    assert_eq!(snap.content_rules(), rules, "served under its own rules");
    let graph = corpus::build_graph(m, &dir.join("graph.db"));
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        Arc::new(StaticSource::new(Arc::new(snap))),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig {
            toolset: Toolset::new(Arm::Full, Some(DepsDb::open(&graph).unwrap())).unwrap(),
            ..Default::default()
        },
    )
}

fn call(core: &Core, tool: &str, args: &Value) -> Value {
    match tools::call(
        core,
        &Principal::user("all"),
        tool,
        args,
        CancelToken::new(),
    ) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

fn ok(v: &Value) -> &Value {
    v.get("ok").unwrap_or_else(|| panic!("{v}"))
}

fn result_paths(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = ok(v)["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].as_str().unwrap_or("").to_string())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// `(reason, count)` of the path-only entries of `skipped[]`.
fn path_only_skips(v: &Value) -> Vec<(String, u64)> {
    let mut out: Vec<(String, u64)> = ok(v)["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| lanternfish_server::meta::is_path_only(s["reason"].as_str().unwrap()))
        .map(|s| {
            (
                s["reason"].as_str().unwrap().to_string(),
                s["count"].as_u64().unwrap(),
            )
        })
        .collect();
    out.sort();
    out
}

#[test]
fn files_at_every_cap_boundary_are_served_or_disclosed() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    // Caps within the content ceiling (4 MiB joins when it is lifted).
    for cap in [MIB + MIB / 2, 2 * MIB, 4 * MIB]
        .into_iter()
        .filter(|&c| c as u64 <= lanternfish_core::HARD_MAX_CONTENT_BYTES)
    {
        let rules = SkipRules::with_max_content_bytes(cap as u64).unwrap();
        let root = dir.path().join(format!("cap-{cap}"));
        let m = corpus(&root.join("corpus"), cap);
        let c = core_for(&m, &root.join("index"), &rules);
        let what = |s: &str| format!("cap {cap}: {s}");

        // Content answers: at cap-1 and at the cap, never one byte over.
        for (marker, path) in [
            ("UNDER_CAP_MARKER", "under.txt"),
            ("AT_CAP_MARKER", "at.txt"),
            ("SMALL_CAP_MARKER", "small.txt"),
        ] {
            let v = call(&c, "search_code", &json!({"query": marker}));
            assert_eq!(result_paths(&v), [path], "{}", what(marker));
        }
        let v = call(&c, "search_code", &json!({"query": "OVER_CAP_MARKER"}));
        assert_eq!(result_paths(&v), Vec::<String>::new(), "{}", what("over"));
        // Under a path predicate the over-cap file is disclosed, once.
        let v = call(
            &c,
            "search_code",
            &json!({"query": "OVER_CAP_MARKER", "scope": {"repos": ["p/one"], "path": "**"}}),
        );
        assert_eq!(result_paths(&v), Vec::<String>::new(), "{}", what("over"));
        assert_eq!(ok(&v)["complete"], json!(true), "{}", what("complete"));
        assert_eq!(
            path_only_skips(&v),
            [("file_too_large".to_string(), 1)],
            "{}",
            what("skipped")
        );

        // Listings: the reason on the over-cap file only.
        let v = call(&c, "list_tree", &json!({"repo": "p/one", "depth": 3}));
        let entries = ok(&v)["results"]["entries"].as_array().unwrap();
        let reason = |p: &str| {
            entries
                .iter()
                .find(|e| e["path"] == p)
                .unwrap_or_else(|| panic!("{p}: {v}"))
                .get("reason")
                .cloned()
                .unwrap_or(Value::Null)
        };
        assert_eq!(
            reason("over.txt"),
            json!("file_too_large"),
            "{}",
            what("ls")
        );
        for p in ["under.txt", "at.txt", "small.txt"] {
            assert_eq!(reason(p), Value::Null, "{}", what(p));
        }

        // read_file: content at the cap; the over-cap file is not text,
        // with its reason.
        let v = call(
            &c,
            "read_file",
            &json!({"repo": "p/one", "path": "at.txt", "limit": 1}),
        );
        assert!(
            v["text"].as_str().unwrap().contains("AT_CAP_MARKER"),
            "{}: {v}",
            what("read at")
        );
        let v = call(
            &c,
            "read_file",
            &json!({"repo": "p/one", "path": "over.txt"}),
        );
        assert!(
            v.to_string().contains("file_too_large"),
            "{}: {v}",
            what("read over")
        );
        assert!(
            !v.to_string().contains("OVER_CAP_MARKER"),
            "{}: {v}",
            what("read over content")
        );

        // Claims: a `contains` negative over the repo is blocked by the
        // path-only file; scoped to the at-cap file it is decided; the
        // at-cap content supports a positive claim.
        let claim = |subject: Value| {
            let v = call(
                &c,
                "verify_claims",
                &json!({"claims": [{"repo": "p/one", "kind": "contains", "subject": subject}]}),
            );
            ok(&v)["results"][0].clone()
        };
        let r = claim(json!({"query": "NoSuchThingAnywhere"}));
        assert_eq!(r["verdict"], json!("unverifiable"), "{}: {r}", what("neg"));
        assert_eq!(
            r["reason_code"],
            json!("path_only_in_scope"),
            "{}: {r}",
            what("neg reason")
        );
        let r = claim(json!({"query": "NoSuchThingAnywhere", "scope": {"path": "at.txt"}}));
        assert_eq!(
            r["verdict"],
            json!("contradicted"),
            "{}: {r}",
            what("scoped")
        );
        let r = claim(json!({"query": "AT_CAP_MARKER"}));
        assert_eq!(r["verdict"], json!("supported"), "{}: {r}", what("pos"));
    }
}

/// Review LOW: a `compare_revisions` patch is computed over at most
/// `PATCH_MAX_INPUT_LINES` lines (both sides), so its memory does not grow
/// with the content cap. A file of newlines over the bound gets a `null`
/// patch with reason `budget`, disclosed in `skipped[]` (`complete:
/// false`); a small change beside it keeps its patch.
#[test]
fn a_patch_over_the_line_bound_is_left_out_and_disclosed() {
    use lanternfish_server::compare::PATCH_MAX_INPUT_LINES;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let many = "\n".repeat(PATCH_MAX_INPUT_LINES / 2 + 1);
    assert!(many.len() < MIB, "indexed under LEGACY_D2");
    let m = corpus::make_corpus(
        &dir.path().join("corpus"),
        "lines",
        vec![(
            "p/one",
            "main",
            vec![
                (
                    "main",
                    vec![
                        ("lines.txt", format!("{many}old\n")),
                        ("a.txt", "A_OLD\n".into()),
                        ("z.txt", "Z_OLD\n".into()),
                    ],
                ),
                (
                    "next",
                    vec![
                        ("lines.txt", format!("{many}new\n")),
                        ("a.txt", "A_NEW\n".into()),
                        ("z.txt", "Z_NEW\n".into()),
                    ],
                ),
            ],
        )],
    );
    let c = core_for(&m, &dir.path().join("index"), &SkipRules::LEGACY_D2);
    let v = call(
        &c,
        "compare_revisions",
        &json!({"repo": "p/one", "base": "main", "head": "next", "patch": true}),
    );
    let rows = ok(&v)["results"]["changes"].as_array().unwrap();
    let row = |p: &str| {
        rows.iter()
            .find(|r| r["path"] == p)
            .unwrap_or_else(|| panic!("{p}: {v}"))
            .clone()
    };
    let lines = row("lines.txt");
    assert_eq!(lines["patch"], Value::Null, "{v}");
    assert_eq!(lines["reason"], json!("budget"), "{v}");
    let a = row("a.txt");
    assert!(a["patch"].as_str().unwrap().contains("+A_NEW"), "{v}");
    assert_eq!(ok(&v)["complete"], json!(false), "{v}");
    let budget: Vec<&Value> = ok(&v)["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "budget")
        .collect();
    assert_eq!(budget.len(), 1, "{v}");
    assert_eq!(budget[0]["count"], json!(1), "{v}");
    assert!(
        budget[0]["suggested"]["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("lines"),
        "{v}"
    );
    // On a page that `k` ends, the patch left out is named next to `k`;
    // the page before it has one cut.
    let mut a = json!({"repo": "p/one", "base": "main", "head": "next", "patch": true, "k": 1});
    for (path, also) in [("a.txt", None), ("lines.txt", Some(json!(["budget"])))] {
        let v = call(&c, "compare_revisions", &a);
        let e = ok(&v);
        assert_eq!(e["results"]["changes"][0]["path"], json!(path), "{v}");
        assert_eq!(e["truncation_reason"]["kind"], "k_limit", "{v}");
        assert_eq!(e["truncation_reason"].get("also"), also.as_ref(), "{v}");
        a["cursor"] = e["results"]["cursor"].clone();
    }
}

/// Owner ruling (Stage 2): a "never index content" glob behaves exactly
/// like `file_too_large` in every tool, with no third behaviour. One
/// excluded file and one over-cap file, both changed between `main` and
/// `next`: `read_file` refuses both with the same error, differing only in
/// path and reason; `compare_revisions` leaves both patches out with the
/// reason on the row, disclosed in `skipped[]`, never silently (as for
/// any path-only file, `complete` stays true).
#[test]
fn an_excluded_file_is_treated_exactly_like_an_over_cap_file() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let cap = 64 * 1024;
    let m = corpus::make_corpus(
        &dir.path().join("corpus"),
        "excl",
        vec![(
            "p/one",
            "main",
            vec![
                (
                    "main",
                    vec![
                        ("over.txt", sized("OVER_OLD_MARKER", cap + 1)),
                        ("vendor/x.txt", "EXCL_OLD_MARKER\n".into()),
                        ("a.txt", "A_OLD\n".into()),
                    ],
                ),
                (
                    "next",
                    vec![
                        ("over.txt", sized("OVER_NEW_MARKER", cap + 1)),
                        ("vendor/x.txt", "EXCL_NEW_MARKER\n".into()),
                        ("a.txt", "A_NEW\n".into()),
                    ],
                ),
            ],
        )],
    );
    let rules = SkipRules::with_max_content_bytes(cap as u64)
        .unwrap()
        .with_globs(vec![], vec!["vendor/**".into()])
        .unwrap();
    let c = core_for(&m, &dir.path().join("index"), &rules);

    // read_file: one error shape for both.
    let read = |path: &str| call(&c, "read_file", &json!({"repo": "p/one", "path": path}));
    let over = read("over.txt");
    let excl = read("vendor/x.txt");
    for (v, marker) in [(&over, "OVER_NEW_MARKER"), (&excl, "EXCL_NEW_MARKER")] {
        assert!(v.get("err").is_some(), "{v}");
        assert!(!v.to_string().contains(marker), "{v}");
    }
    assert_eq!(
        over["err"]["error"]["reason"],
        json!("file_too_large"),
        "{over}"
    );
    assert_eq!(
        excl["err"]["error"]["reason"],
        json!("excluded_by_config"),
        "{excl}"
    );
    let same = |v: &Value, path: &str, reason: &str| {
        v.to_string()
            .replace(path, "PATH")
            .replace(reason, "REASON")
    };
    assert_eq!(
        same(&over, "over.txt", "file_too_large"),
        same(&excl, "vendor/x.txt", "excluded_by_config"),
        "the excluded refusal is the over-cap refusal"
    );

    // compare_revisions: both patches left out with their reason, both
    // disclosed; the small change keeps its patch.
    let v = call(
        &c,
        "compare_revisions",
        &json!({"repo": "p/one", "base": "main", "head": "next", "patch": true}),
    );
    let rows = ok(&v)["results"]["changes"].as_array().unwrap();
    let row = |p: &str| {
        rows.iter()
            .find(|r| r["path"] == p)
            .unwrap_or_else(|| panic!("{p}: {v}"))
            .clone()
    };
    for (p, reason) in [
        ("over.txt", "file_too_large"),
        ("vendor/x.txt", "excluded_by_config"),
    ] {
        let r = row(p);
        assert_eq!(r["patch"], Value::Null, "{p}: {v}");
        assert_eq!(r["reason"], json!(reason), "{p}: {v}");
    }
    assert!(
        row("a.txt")["patch"].as_str().unwrap().contains("+A_NEW"),
        "{v}"
    );
    for marker in [
        "OVER_OLD_MARKER",
        "OVER_NEW_MARKER",
        "EXCL_OLD_MARKER",
        "EXCL_NEW_MARKER",
    ] {
        assert!(!v.to_string().contains(marker), "{marker}: {v}");
    }
    assert_eq!(
        path_only_skips(&v),
        [
            ("excluded_by_config".to_string(), 1),
            ("file_too_large".to_string(), 1)
        ],
        "{v}"
    );
    // Path-only patch omissions are disclosed in `skipped[]` and leave
    // `complete` as it is, for both reasons alike (no third behaviour).
    assert_eq!(ok(&v)["complete"], json!(true), "{v}");
}
