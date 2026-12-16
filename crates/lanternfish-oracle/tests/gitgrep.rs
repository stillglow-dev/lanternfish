//! `git grep` on every (golden query, repo, ref) of the fixture corpus
//! reproduces `fixtures/golden.json` restricted to that ref, without going
//! through the manifest walk.

mod common;

use std::time::{Duration, Instant};

use lanternfish_core::{HitKey, fixtures};
use lanternfish_oracle::gitgrep::{GitGrepOutcome, search_ref};

#[test]
fn git_grep_reproduces_golden_per_ref() {
    let data = tempfile::tempdir().unwrap();
    let m = fixtures::build(&data.path().join("fixtures")).unwrap();
    let mut failures = Vec::new();
    let mut pairs = 0;
    for case in fixtures::golden().unwrap() {
        let q = &case.query;
        let truth = case.expected_set();
        for repo in &m.repos {
            if !q.filters.matches_repo(&repo.repo_id) {
                continue;
            }
            for rf in &repo.refs {
                pairs += 1;
                let want: Vec<HitKey> = truth
                    .keys()
                    .filter(|k| k.repo == repo.repo_id && k.ref_name == rf.name)
                    .cloned()
                    .collect();
                let deadline = Instant::now() + Duration::from_secs(60);
                match search_ref(
                    repo,
                    rf,
                    &lanternfish_core::SkipRules::LEGACY_D2,
                    q,
                    deadline,
                )
                .unwrap()
                {
                    GitGrepOutcome::Done(got) if got == want => {}
                    other => failures.push(format!(
                        "{} {:?} {}@{}: want {want:?}, got {other:?}",
                        q.id, q.pattern, repo.repo_id, rf.name
                    )),
                }
            }
        }
    }
    assert!(pairs > 100, "{pairs}");
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// Git's PCRE2 JIT has a fixed 32 KiB stack: `^(?:ab)*ZC` on a 1 MiB
/// `abab…ZC` line makes plain `git grep -P` die with "JIT stack limit
/// reached" (GNU grep and rg answer it). The retry with `(*NO_JIT)` must
/// answer it exactly instead of failing or being judged a disagreement.
#[test]
fn jit_stack_limit_is_retried_without_jit() {
    let dir = tempfile::tempdir().unwrap();
    let mut line = b"ab".repeat((1 << 20) / 2 - 2);
    line.extend_from_slice(b"ZC\n");
    let m = common::synthetic_repo(
        dir.path(),
        &[("long.txt", &line), ("short.txt", b"ZC\nabZC\nxZC\n")],
    );
    let repo = &m.repos[0];
    let rf = &repo.refs[0];
    let q = common::query(
        "jit",
        lanternfish_core::QueryClass::C7,
        "^(ab)*ZC",
        true,
        true,
        None,
    );
    let deadline = Instant::now() + Duration::from_secs(120);
    let got = search_ref(
        repo,
        rf,
        &lanternfish_core::SkipRules::LEGACY_D2,
        &q,
        deadline,
    )
    .unwrap();
    let key = |path: &str, n: u64| HitKey {
        repo: repo.repo_id.clone(),
        ref_name: rf.name.clone(),
        path: path.to_owned(),
        line_number: n,
    };
    let want = vec![key("long.txt", 1), key("short.txt", 1), key("short.txt", 2)];
    assert_eq!(got, GitGrepOutcome::Done(want));
}
