//! End-to-end contract test over the synthetic fixtures: determinism, the
//! occurrence walk, the skip verdicts of every edge case, blob sharing, and
//! the golden queries (checked against a test-only brute-force matcher).
//!
//! Re-bless golden expectations with `LANTERNFISH_BLESS=1 cargo test -p lanternfish-core`
//! and review the diff by hand.

use std::collections::{BTreeMap, HashMap};

use lanternfish_core::fixtures::{self, GoldenCase};
use lanternfish_core::git::GitRepo;
use lanternfish_core::{
    BlobKey, Hit, HitSet, Manifest, Occurrence, SkipReason, Verdict, split_lines, walk_manifest,
};

struct Walked {
    stats: lanternfish_core::WalkStats,
    verdicts: BTreeMap<(String, String, String), Verdict>,
    indexed: Vec<Occurrence>,
    content: HashMap<BlobKey, Vec<u8>>,
}

fn walk(m: &Manifest) -> Walked {
    let mut verdicts = BTreeMap::new();
    let mut indexed = Vec::new();
    let mut content = HashMap::new();
    let stats = walk_manifest(m, &lanternfish_core::SkipRules::LEGACY_D2, |item| {
        let o = item.occ;
        verdicts.insert(
            (o.repo_id.clone(), o.ref_name.clone(), o.path.clone()),
            item.verdict,
        );
        if item.verdict.is_indexed() {
            indexed.push(o.clone());
        }
        if let Some(c) = item.content {
            assert!(
                content.insert(o.blob.clone(), c.to_vec()).is_none(),
                "content handed out twice for {}",
                o.blob
            );
        }
        Ok(())
    })
    .unwrap();
    Walked {
        stats,
        verdicts,
        indexed,
        content,
    }
}

fn brute_force(w: &Walked, case: &GoldenCase) -> HitSet {
    let q = &case.query;
    q.validate().unwrap();
    let re = regex::bytes::Regex::new(&q.effective_regex()).unwrap();
    let mut per_blob: HashMap<&BlobKey, Vec<u64>> = HashMap::new();
    for (k, c) in &w.content {
        let lines: Vec<u64> = split_lines(c)
            .filter(|(_, l)| re.is_match(l))
            .map(|(n, _)| n)
            .collect();
        per_blob.insert(k, lines);
    }
    let mut out = HitSet::new();
    for o in &w.indexed {
        if !q.filters.matches_repo(&o.repo_id) {
            continue;
        }
        for &n in &per_blob[&o.blob] {
            out.insert(Hit {
                repo: o.repo_id.clone(),
                ref_name: o.ref_name.clone(),
                path: o.path.clone(),
                line_number: n,
                line_text: None,
            });
        }
    }
    out
}

#[test]
fn fixtures_contract() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let m = fixtures::build(a.path()).unwrap();
    let m2 = fixtures::build(b.path()).unwrap();

    // Determinism: identical except for the resolved mirror paths.
    let strip = |m: &Manifest| {
        let mut m = m.clone();
        for r in &mut m.repos {
            r.mirror_path = r.mirror_path.file_name().unwrap().into();
        }
        m
    };
    assert_eq!(strip(&m), strip(&m2));

    // Manifest shape.
    let ids: Vec<_> = m.repos.iter().map(|r| r.repo_id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "fixtures/alpha",
            "fixtures/alpha-fork",
            "fixtures/edge",
            "fixtures/vendorer"
        ]
    );
    assert_eq!(m.ref_count(), 5 + 3 + 1 + 1);
    assert_eq!(
        m.repo("fixtures/vendorer").unwrap().default_branch,
        "refs/heads/trunk"
    );

    // list_refs agrees with the script's manifest (annotated tag peeled).
    for r in &m.repos {
        let git = GitRepo::open(&r.mirror_path).unwrap();
        assert_eq!(git.list_refs().unwrap(), r.refs, "{}", r.repo_id);
        assert_eq!(
            git.head_ref().unwrap().as_deref(),
            Some(r.default_branch.as_str())
        );
    }
    let alpha = m.repo("fixtures/alpha").unwrap();
    let rf = |n: &str| alpha.refs.iter().find(|r| r.name == n).unwrap().clone();
    assert_eq!(
        rf("refs/tags/v1.0").commit,
        rf("refs/heads/release-1.0").commit
    );

    let w = walk(&m);
    assert_eq!(w.stats.repos, 4);
    assert_eq!(w.stats.refs, 10);
    assert_eq!(w.stats.occurrences, 26 + 15 + 18 + 3);
    assert_eq!(w.stats.unique_blobs, 8 + 1 + 11 + 2);
    assert_eq!(w.stats.unique_blobs as usize, w.content.len());

    // Edge-case verdicts.
    let edge = |p: &str| w.verdicts[&("fixtures/edge".into(), "refs/heads/main".into(), p.into())];
    use SkipReason::*;
    for (p, v) in [
        ("assets/model.bin", Verdict::PathOnly(LfsPointer)),
        ("bad-\u{FFFD}.txt", Verdict::Skip(NonUtf8Path)),
        ("binary.bin", Verdict::PathOnly(Binary)),
        ("dangling_link", Verdict::PathOnly(Symlink)),
        ("link_to_crlf", Verdict::PathOnly(Symlink)),
        ("too_large.txt", Verdict::PathOnly(TooLarge)),
        ("vendor/submodule", Verdict::Skip(Submodule)),
        ("crlf.txt", Verdict::Index),
        ("dir with space/a b.txt", Verdict::Index),
        ("empty.txt", Verdict::Index),
        ("exactly_1mib.txt", Verdict::Index),
        ("late_nul.txt", Verdict::Index),
        ("long_line.txt", Verdict::Index),
        ("no_trailing_newline.txt", Verdict::Index),
        ("only_newlines.txt", Verdict::Index),
        ("punct.go", Verdict::Index),
        ("script.sh", Verdict::Index),
        ("unicode.txt", Verdict::Index),
    ] {
        assert_eq!(edge(p), v, "{p}");
    }
    let expect_skipped: BTreeMap<SkipReason, u64> = [
        (LfsPointer, 1),
        (NonUtf8Path, 1),
        (Binary, 1),
        (Symlink, 2),
        (TooLarge, 1),
        (Submodule, 1),
    ]
    .into_iter()
    .collect();
    assert_eq!(w.stats.skipped, expect_skipped);

    // Blob sharing: fork (release-1.0) and vendored copy share alpha's blob.
    let blob_of = |repo: &str, r: &str, p: &str| {
        w.indexed
            .iter()
            .find(|o| o.repo_id == repo && o.ref_name == r && o.path == p)
            .unwrap()
            .blob
            .clone()
    };
    let alpha_http = blob_of("fixtures/alpha", "refs/heads/main", "src/http_client.go");
    assert_eq!(
        alpha_http,
        blob_of(
            "fixtures/vendorer",
            "refs/heads/trunk",
            "vendor/github.com/acme/alpha/src/http_client.go"
        )
    );
    assert_eq!(
        alpha_http,
        blob_of(
            "fixtures/alpha-fork",
            "refs/heads/release-1.0",
            "src/http_client.go"
        )
    );
    assert_ne!(
        alpha_http,
        blob_of(
            "fixtures/alpha-fork",
            "refs/heads/main",
            "src/http_client.go"
        )
    );

    // Golden queries.
    let mut cases = fixtures::golden().unwrap();
    let bless = std::env::var_os("LANTERNFISH_BLESS").is_some();
    let mut failures = Vec::new();
    for case in &mut cases {
        let got = brute_force(&w, case);
        if bless {
            case.expected = got.keys().cloned().collect();
        } else if got != case.expected_set() {
            failures.push(format!(
                "{}: {:?}",
                case.query.id,
                HitSet::diff(&case.expected_set(), &got)
            ));
        }
    }
    if bless {
        let json = serde_json::to_string_pretty(&cases).unwrap() + "\n";
        std::fs::write(fixtures::golden_path(), json).unwrap();
    }
    assert!(
        failures.is_empty(),
        "golden mismatches:\n{}",
        failures.join("\n")
    );
}
