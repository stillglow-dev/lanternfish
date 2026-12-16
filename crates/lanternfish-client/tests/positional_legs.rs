//! R99 on scripted envelopes (design `rg-client.md` §4.1a, §6.1): the
//! requests leg B sends for a positional `REPO/PATH`, how its pages fold
//! into the answer, and the shortfalls only leg B has.

mod support;

use lanternfish_client::transport::Reply;
use serde_json::{Value, json};
use support::*;

fn empty() -> Reply {
    ok(env(vec![], true, None, vec![], None))
}

fn in_repo(repo: &str, path: &str, lines: Value, spans: Value) -> Value {
    json!({"repo": repo, "ref": "refs/heads/main", "path": path, "indexed_commit": "c",
           "match_count": 1, "lines": lines, "spans": spans})
}

fn unknown(repo: &str, hint: &str) -> Value {
    json!({"reason": "unknown_ref", "scope": {"repo": repo}, "kind": "scope",
           "suggested": {"hint": hint}})
}

const GENERIC: &str = "no visible repo with that id; repo ids are full, e.g. host/owner/name";

#[test]
fn leg_b_asks_for_each_split_on_leg_a_snapshot() {
    let (r, b, _) = run_script(vec![empty(), empty(), empty()], false, &["hit", "a/b"]);
    assert_eq!(r.code, 1, "{}", r.err());
    assert_eq!(b.len(), 3, "{b:?}");
    // Leg A: unchanged.
    assert_eq!(b[0]["scope"], json!({"path": "{a/b,a/b/**}"}));
    assert_eq!(b[0].get("snapshot"), None);
    // Leg B: one candidate per request, pinned to leg A's snapshot.
    assert_eq!(b[1]["scope"], json!({"repos": ["a"], "path": "{b,b/**}"}));
    assert_eq!(b[2]["scope"], json!({"repos": ["a/b"]}));
    for x in &b[1..] {
        assert_eq!(x["snapshot"], json!("lfs1.s"));
        assert_eq!(x["query"], b[0]["query"]);
    }
    // `./` and a trailing `/` are not segments; no `/` is no leg B.
    let (_, b, _) = run_script(vec![empty()], false, &["hit", "./ab/"]);
    assert_eq!(b.len(), 1);
    // The last split keeps -g's server glob.
    let (_, b, _) = run_script(
        vec![empty(), empty(), empty()],
        false,
        &["-g", "*.go", "hit", "a/b"],
    );
    // (the same glob a run without positionals sends)
    assert_eq!(
        b[2]["scope"],
        json!({"repos": ["a/b"], "path": "{**/*.go}"})
    );
    // --files asks the glob tool: the rest as its pattern.
    let (_, b, _) = run_script(vec![empty(), empty(), empty()], false, &["--files", "a/b"]);
    assert_eq!(b[1]["pattern"], json!("{b,b/**}"));
    assert_eq!(b[1]["scope"], json!({"repos": ["a"]}));
    assert_eq!(b[2]["pattern"], json!("**"));
    // Two positionals that give one (repo, rest) ask once.
    let (_, b, _) = run_script(
        vec![empty(), empty(), empty()],
        false,
        &["hit", "a/b", "./a/b/"],
    );
    assert_eq!(b.len(), 3, "{b:?}");
}

#[test]
fn repo_given_or_quiet_hit_sends_no_leg_b() {
    let (r, b, _) = run_script(vec![empty()], false, &["--repo", "h/x", "hit", "a/b"]);
    assert_eq!(b.len(), 1);
    assert_eq!(r.code, 1);
    let k = json!({"kind": "k_limit"});
    let (r, b, _) = run_script(
        vec![ok(env(vec![row("a/b/x")], false, Some(k), vec![], None))],
        false,
        &["-q", "hit", "a/b"],
    );
    assert_eq!((r.code, b.len()), (0, 1), "{}", r.err());
    // A -q miss in leg A goes on to leg B, which stops at its first row.
    let (r, b, _) = run_script(
        vec![empty(), ok(env(vec![row("x")], true, None, vec![], None))],
        false,
        &["-q", "hit", "a/b"],
    );
    assert_eq!((r.code, b.len()), (0, 2), "{}", r.err());
}

#[test]
fn leg_b_on_another_index_state_exits_2() {
    let mut other = env(vec![], true, None, vec![], None);
    other["generation"] = json!("v1:other");
    let (r, _, _) = run_script(vec![empty(), ok(other)], false, &["hit", "a/b"]);
    assert_eq!(r.code, 2, "{}", r.err());
    assert!(r.err().contains("two index states"), "{}", r.err());
}

#[test]
fn completeness_is_both_legs() {
    let budget = json!({"kind": "budget", "hint": "narrow"});
    let (r, _, _) = run_script(
        vec![
            ok(env(vec![row("a/b/x")], true, None, vec![], None)),
            ok(env(vec![], false, Some(budget), vec![], None)),
            empty(),
        ],
        false,
        &["hit", "a/b"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    assert!(
        r.err().contains("INCOMPLETE (exit 3): budget cut"),
        "{}",
        r.err()
    );
}

#[test]
fn an_unknown_candidate_is_not_noise_in_the_answer() {
    let plain = run_script(
        vec![empty(), empty(), empty()],
        false,
        &["--why", "hit", "a/b"],
    )
    .0;
    let noisy = run_script(
        vec![
            empty(),
            ok(env(vec![], true, None, vec![unknown("a", GENERIC)], None)),
            ok(env(vec![], true, None, vec![unknown("a/b", GENERIC)], None)),
        ],
        false,
        &["--why", "hit", "a/b"],
    )
    .0;
    assert_eq!(noisy.code, 1, "{}", noisy.err());
    assert_eq!((noisy.out(), noisy.err()), (plain.out(), plain.err()));
    // With rows: the same output as without leg B's noise.
    let (r, _, _) = run_script(
        vec![
            ok(env(vec![row("a/b/x")], true, None, vec![], None)),
            ok(env(vec![], true, None, vec![unknown("a", GENERIC)], None)),
            ok(env(vec![], true, None, vec![unknown("a/b", GENERIC)], None)),
        ],
        false,
        &["hit", "a/b"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    assert_eq!(r.out(), "h/r/a/b/x:x hit\n");
}

#[test]
fn an_ambiguous_candidate_exits_3() {
    let amb = unknown("a/b", "ambiguous shorthand; use one of: g/a/b, h/a/b");
    for rows in [vec![], vec![row("a/b/x")]] {
        let (r, _, _) = run_script(
            vec![
                ok(env(rows.clone(), true, None, vec![], None)),
                empty(),
                ok(env(vec![], true, None, vec![amb.clone()], None)),
            ],
            false,
            &["hit", "a/b"],
        );
        assert_eq!(r.code, 3, "{}", r.err());
        assert!(
            r.err().contains(
                "`a/b` names more than one repository; pass the full id with --repo (ambiguous shorthand; use one of: g/a/b, h/a/b)"
            ),
            "{}",
            r.err()
        );
        let last = r.err().lines().last().unwrap().to_string();
        assert!(last.contains("1 ambiguous repository shorthand"), "{last}");
    }
    // A drifted hint reads as an unknown candidate: ignored (the residual
    // risk the server's pinned hint test guards, design §11).
    let drift = unknown("a/b", "several repositories match: g/a/b, h/a/b");
    let (r, _, _) = run_script(
        vec![
            empty(),
            empty(),
            ok(env(vec![], true, None, vec![drift], None)),
        ],
        false,
        &["hit", "a/b"],
    );
    assert_eq!(r.code, 1, "{}", r.err());
}

#[test]
fn a_malformed_candidate_is_never_sent_and_invalid_repo_exits_2() {
    // `b c` has whitespace: a path may, a repository id may not. Only
    // the split `a` + `b c` is asked.
    let (r, b, _) = run_script(vec![empty(), empty()], false, &["hit", "a/b c"]);
    assert_eq!(r.code, 1, "{}", r.err());
    assert_eq!(b.len(), 2, "{b:?}");
    assert_eq!(
        b[1]["scope"],
        json!({"repos": ["a"], "path": "{b c,b c/**}"})
    );
    // The server refusing a candidate is an error, not a skipped reading.
    let err = json!({"error": {"code": "invalid_repo", "detail": "rule: dot_segment"}});
    let (r, _, _) = run_script(
        vec![empty(), status(400, err, vec![])],
        false,
        &["hit", "a/b"],
    );
    assert_eq!(r.code, 2, "{}", r.err());
    assert!(r.err().contains("invalid_repo"), "{}", r.err());
}

#[test]
fn a_deep_path_is_read_up_to_the_deepest_repository_id() {
    // A 9-segment Java path: every split is tried, and nothing is short,
    // so it exits 1 (or 0) as before R99.
    let java = "src/main/java/com/acme/billing/core/api/Foo.java";
    let (r, b, _) = run_script(vec![empty(); 10], false, &["hit", java]);
    assert_eq!((r.code, b.len()), (1, 10), "{}", r.err());
    assert!(!r.err().contains("INCOMPLETE"), "{}", r.err());
    let (r, _, _) = run_script(
        vec![
            ok(env(vec![row("x")], true, None, vec![], None)),
            empty(),
            empty(),
            empty(),
            empty(),
            empty(),
            empty(),
            empty(),
            empty(),
            empty(),
        ],
        false,
        &["hit", java],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    // 22 segments (a GitLab id: host, top group, 19 subgroups, project):
    // every split, no shortfall.
    let seg = |n: usize| {
        (0..n)
            .map(|i| format!("s{i}"))
            .collect::<Vec<_>>()
            .join("/")
    };
    let p22 = seg(22);
    let (r, b, _) = run_script(vec![empty(); 23], false, &["hit", &p22]);
    assert_eq!((r.code, b.len()), (1, 23), "{}", r.err());
    // 23: the repository part stops at 22 segments, and the footer says so.
    let p23 = seg(23);
    let (r, b, _) = run_script(vec![empty(); 23], false, &["hit", &p23]);
    assert_eq!(b.len(), 23, "{b:?}");
    assert_eq!(b[22]["scope"]["repos"], json!([seg(22)]));
    assert_eq!(r.code, 3, "{}", r.err());
    let last = r.err().lines().last().unwrap().to_string();
    assert!(
        last.contains(&format!(
            "`{p23}` read as REPO/PATH only for repository ids of up to 22 segments"
        )),
        "{last}"
    );
}

#[test]
fn dedupe_keeps_a_second_distinct_line() {
    let a_row = in_repo("h/q", "f", json!([[1, "x hit"]]), json!([[[2, 5]]]));
    let b_row = in_repo(
        "h/q",
        "f",
        json!([[1, "x hit"], [2, "y hit"]]),
        json!([[[2, 5]], [[2, 5]]]),
    );
    let (r, _, _) = run_script(
        vec![
            ok(env(vec![a_row.clone()], true, None, vec![], None)),
            ok(env(vec![b_row.clone()], true, None, vec![], None)),
            ok(env(vec![a_row.clone()], true, None, vec![], None)),
        ],
        false,
        &["hit", "q/f"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    assert_eq!(r.out(), "h/q/f:x hit\nh/q/f:y hit\n");
    // -l: the path alone.
    let (r, _, _) = run_script(
        vec![
            ok(env(vec![a_row.clone()], true, None, vec![], None)),
            ok(env(vec![b_row], true, None, vec![], None)),
            empty(),
        ],
        false,
        &["-l", "hit", "q/f"],
    );
    assert_eq!(r.out(), "h/q/f\n");
}

#[test]
fn count_by_repo_marks_a_repository_counted_both_ways() {
    let c = |repo: &str, n: u64| json!({"repo": repo, "ref": "refs/heads/main", "match_count": n, "exact": true});
    let (r, _, _) = run_script(
        vec![
            ok(env(vec![c("h/q", 2)], true, None, vec![], None)),
            ok(env(
                vec![c("h/q", 3), c("h/z", 1)],
                true,
                None,
                vec![],
                None,
            )),
            empty(),
        ],
        false,
        &["--count-by-repo", "hit", "q/f"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    assert_eq!(r.out(), "h/q@refs/heads/main:~3\nh/z@refs/heads/main:1\n");
    // Two leg B readings of one repository (`q` + `f`, and `q/f`): rests
    // that cover different paths would sum, so the larger count is only a
    // lower bound there too.
    let (r, _, _) = run_script(
        vec![
            empty(),
            ok(env(vec![c("h/q", 2)], true, None, vec![], None)),
            ok(env(vec![c("h/q", 3)], true, None, vec![], None)),
        ],
        false,
        &["--count-by-repo", "hit", "q/f"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    assert_eq!(r.out(), "h/q@refs/heads/main:~3\n");
    // Counted by one request only: exact.
    let (r, _, _) = run_script(
        vec![
            empty(),
            ok(env(vec![c("h/q", 3)], true, None, vec![], None)),
            empty(),
        ],
        false,
        &["--count-by-repo", "hit", "q/f"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    assert_eq!(r.out(), "h/q@refs/heads/main:3\n");
}

#[test]
fn envelope_marks_leg_b_pages_that_add_rows() {
    let (r, _, _) = run_script(
        vec![
            empty(),
            ok(env(vec![row("x")], true, None, vec![], None)),
            ok(env(vec![], true, None, vec![unknown("a/b", GENERIC)], None)),
        ],
        false,
        &["--json=envelope", "hit", "a/b"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    let pages: Vec<Value> = r
        .out()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(pages.len(), 2, "{}", r.out());
    assert_eq!(pages[0].get("lfrg"), None);
    assert_eq!(
        pages[1]["lfrg"],
        json!({"leg": "repo", "positional": "a/b"})
    );
    assert_eq!(pages[1]["results"][0]["path"], json!("x"));
}

#[test]
fn a_leg_b_expiry_after_streaming_exits_2() {
    let expired = json!({"error": {"code": "snapshot_expired"}});
    let (r, _, _) = run_script(
        vec![
            ok(env(vec![row("a/b/x")], true, None, vec![], None)),
            status(409, expired, vec![]),
        ],
        false,
        &["hit", "a/b"],
    );
    assert_eq!(r.code, 2, "{}", r.err());
    assert!(r.err().contains("index moved on"), "{}", r.err());
    assert!(!r.err().contains("--snapshot"), "{}", r.err());
}

fn no_default(repo: &str) -> Value {
    json!({"reason": "no_visible_default", "scope": {"repo": repo},
           "suggested": {"param": "refs", "hint": "visible refs: refs/heads/dev"}})
}

/// Review M1, design decision: a candidate that resolved to a visible
/// repository whose default branch is hidden went unsearched. With no row
/// anywhere, an absence check must not pass: exit 3 (not 2: leg A did
/// search). With rows, informational, as for leg A.
#[test]
fn a_resolved_candidate_without_a_visible_default_is_a_shortfall_without_rows() {
    for args in [&["hit", "acme/x"][..], &["-q", "hit", "acme/x"]] {
        let (r, _, _) = run_script(
            vec![
                empty(),
                empty(),
                ok(env(vec![], true, None, vec![no_default("h/acme/x")], None)),
            ],
            false,
            args,
        );
        assert_eq!(r.code, 3, "{args:?}: {}", r.err());
        assert!(
            r.err().contains(
                "`acme/x` resolved to a repository whose default branch you cannot see; not searched"
            ),
            "{}",
            r.err()
        );
        if args[0] != "-q" {
            let last = r.err().lines().last().unwrap().to_string();
            assert!(last.starts_with("lfrg: INCOMPLETE (exit 3):"), "{last}");
        }
    }
    // --json's summary says the answer is not complete (R99 re-read LOW).
    let (r, _, _) = run_script(
        vec![
            empty(),
            empty(),
            ok(env(vec![], true, None, vec![no_default("h/acme/x")], None)),
        ],
        false,
        &["--json", "hit", "acme/x"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    let summary: Value = serde_json::from_str(r.out().lines().last().unwrap()).unwrap();
    assert_eq!(summary["type"], "summary", "{}", r.out());
    assert_eq!(
        summary["data"]["lanternfish"]["complete"],
        json!(false),
        "{summary}"
    );
    // With a row printed: still a shortfall (R113 review M-1, as M2 for
    // --repo): the user named the repository and it went unsearched;
    // incomplete beats a hit (D95).
    let (r, _, _) = run_script(
        vec![
            ok(env(vec![row("acme/x/f")], true, None, vec![], None)),
            empty(),
            ok(env(vec![], true, None, vec![no_default("h/acme/x")], None)),
        ],
        false,
        &["hit", "acme/x"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    assert!(
        r.err().contains(
            "`acme/x` resolved to a repository whose default branch you cannot see; not searched"
        ),
        "{}",
        r.err()
    );
    let last = r.err().lines().last().unwrap().to_string();
    assert!(last.starts_with("lfrg: INCOMPLETE (exit 3):"), "{last}");
}

/// R113 review M-1: a reader that leaves while a later candidate's row
/// prints, after a candidate resolved unsearched: 3, not 0.
#[test]
fn an_unsearched_candidate_before_a_hit_on_a_closed_pipe_exits_3() {
    // Requests: leg A, (acme, x), (acme/x), (acme, x/f), ...
    let s = std::sync::Arc::new(Script {
        replies: std::sync::Mutex::new(vec![
            empty(),
            empty(),
            ok(env(vec![], true, None, vec![no_default("h/acme/x")], None)),
            ok(env(vec![row("x/f")], true, None, vec![], None)),
            empty(),
            empty(),
        ]),
        bodies: std::sync::Mutex::new(vec![]),
    });
    let mut sys = Mem {
        fake: Some(s),
        pipe: Some(Pipe {
            cap: 4,
            buf: vec![],
        }),
        ..Mem::default()
    };
    sys.env
        .insert("LANTERNFISH_SERVER".into(), "https://s.example.test".into());
    sys.env.insert("LANTERNFISH_TOKEN".into(), "T".into());
    let r = lfrg_with(&mut sys, &["hit", "acme/x", "acme/x/f"]);
    assert_eq!(r.code, 3, "{}", r.err());
}

/// Review LOW 2: an ambiguous candidate stays a shortfall when a later
/// candidate has rows, for a reader that leaves early and under -q.
#[test]
fn an_ambiguous_candidate_before_a_hit_still_exits_3() {
    let amb = unknown("a/b", "ambiguous shorthand; use one of: g/a/b, h/a/b");
    let script = || {
        vec![
            empty(),
            empty(),
            ok(env(vec![], true, None, vec![amb.clone()], None)),
            ok(env(vec![row("x")], true, None, vec![], None)),
        ]
    };
    // -q: a leg A miss, the ambiguous candidate, then a hit.
    let (r, _, _) = run_script(script(), false, &["-q", "hit", "a/b", "a/b/c"]);
    assert_eq!(r.code, 3, "{}", r.err());
    // A reader that leaves while the hit prints.
    let s = std::sync::Arc::new(Script {
        replies: std::sync::Mutex::new(script()),
        bodies: std::sync::Mutex::new(vec![]),
    });
    let mut sys = Mem {
        fake: Some(s.clone()),
        pipe: Some(Pipe {
            cap: 4,
            buf: vec![],
        }),
        ..Mem::default()
    };
    sys.env
        .insert("LANTERNFISH_SERVER".into(), "https://s.example.test".into());
    sys.env
        .insert("LANTERNFISH_TOKEN".into(), "SECRET-TOKEN-VALUE".into());
    let r = lfrg_with(&mut sys, &["hit", "a/b", "a/b/c"]);
    assert_eq!(r.code, 3, "{}", r.err());
    assert_eq!(r.out(), "h/r/");
}

/// R121 review MEDIUM 1: absence is decided once for the run, not per
/// leg. A path hit in leg A beside a leg B repo with unnameable refs that
/// found nothing (the server says `complete: false` for that absence) is
/// a hit: exit 0, the entry informational. The mirror (leg A's absence
/// carries the entry, leg B has the row) is a hit too. Both legs finding
/// nothing over the entry is incomplete: exit 3, never 1.
#[test]
fn unnameable_refs_beside_a_hit_in_the_other_leg_stay_informational() {
    let un = json!({"reason": "refs_unnameable", "scope": {"repo": "a/b"}, "count": 2,
                    "suggested": {"param": "refs", "hint": "h"}});
    let absence = || ok(env(vec![], false, None, vec![un.clone()], None));
    let hit_b = in_repo("a/b", "x", json!([[1, "x hit"]]), json!([[[2, 5]]]));
    let mut wrong = Vec::new();
    for (name, replies) in [
        (
            "leg A hit, leg B absence",
            vec![
                ok(env(vec![row("a/b/x")], true, None, vec![], None)),
                empty(),
                absence(),
            ],
        ),
        (
            "leg A absence, leg B hit",
            vec![
                absence(),
                empty(),
                ok(env(vec![hit_b.clone()], true, None, vec![un.clone()], None)),
            ],
        ),
    ] {
        let (r, _, _) = run_script(replies, false, &["--all-refs", "hit", "a/b"]);
        if r.code != 0 {
            wrong.push(format!("{name}: exit {}: {}", r.code, r.err()));
        }
    }
    assert!(
        wrong.is_empty(),
        "a hit turned incomplete:\n{}",
        wrong.join("\n")
    );
    let (r, _, _) = run_script(
        vec![absence(), empty(), absence()],
        false,
        &["--all-refs", "hit", "a/b"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    assert!(
        r.err().contains("INCOMPLETE (exit 3)") && r.err().contains("refs_unnameable"),
        "{}",
        r.err()
    );
}
