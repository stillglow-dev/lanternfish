//! Manual R1 exactness check over a pinned T0 manifest and index.
//! No external services or relevance judgments are involved.

use super::rank_reference::{Extra, ref_atoms_of, ref_category, ref_score, ref_whole_word};
use super::{GKey, agent, call, keys};
use lanternfish_core::{BlobReader, GitRepo, Manifest};
use lanternfish_server::admission::Budgets;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::rank::{R1, category};
use lanternfish_server::snapshot::{SnapshotSource, StaticSource};
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::RefSetVisibility;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

fn input(key: &str) -> PathBuf {
    std::env::var_os(key)
        .unwrap_or_else(|| panic!("set {key}"))
        .into()
}

// Scoring boundary classes in pinned Zoekt's index/bits.go and index/score.go.
// This is the WordMatch ranking bonus, distinct from the regex word operator.
fn zoekt_class(b: u8) -> u8 {
    match b {
        b'a'..=b'z' => 0,
        b'A'..=b'Z' => 1,
        b'0'..=b'9' => 2,
        b' ' | b'\n' => 3,
        b'.' | b',' | b';' | b'"' | b'\'' => 4,
        _ => 5,
    }
}

fn zoekt_word(bytes: &[u8], start: usize, end: usize) -> bool {
    end > start
        && (start == 0 || zoekt_class(bytes[start - 1]) != zoekt_class(bytes[start]))
        && (end == bytes.len() || zoekt_class(bytes[end - 1]) != zoekt_class(bytes[end]))
}

/// Count all four combinations on the same literal spans. Use file offsets for
/// Zoekt and line offsets for R1, just as each engine does.
fn word_counts(content: &[u8], re: &regex::bytes::Regex) -> [usize; 4] {
    let mut counts = [0; 4];
    let mut offset = 0;
    for line in content.split(|&b| b == b'\n') {
        for m in re.find_iter(line) {
            let r1 = ref_whole_word(line, m.start(), m.end());
            let z = zoekt_word(content, offset + m.start(), offset + m.end());
            counts[usize::from(r1) * 2 + usize::from(z)] += 1;
        }
        offset += line.len() + 1;
    }
    counts
}

#[test]
#[ignore = "requires LF_T0_MANIFEST"]
fn category_table_on_t0_default_trees() {
    let manifest = Manifest::load(input("LF_T0_MANIFEST")).unwrap();
    assert_eq!(manifest.tier, "T0");
    let mut counts = BTreeMap::new();
    let mut examples = BTreeMap::new();
    for repo in &manifest.repos {
        let git = GitRepo::open(&repo.mirror_path).unwrap();
        let default = repo
            .refs
            .iter()
            .find(|r| r.name == repo.default_branch)
            .unwrap();
        for entry in git.ls_tree(&default.root_tree).unwrap() {
            let Some(path) = entry.path_str() else {
                continue;
            };
            let expected = ref_category(path);
            assert_eq!(category(path).as_str(), expected, "{} {path}", repo.repo_id);
            *counts.entry(expected).or_insert(0usize) += 1;
            examples
                .entry(expected)
                .or_insert_with(|| format!("{} {path}", repo.repo_id));
        }
    }
    assert_eq!(counts.len(), 5);
    println!(
        "{} default trees: {counts:?}; examples: {examples:?}",
        manifest.repos.len()
    );
}

fn patterns() -> Vec<(String, bool, bool)> {
    let mut rng = ChaCha8Rng::seed_from_u64(0x7430_7231);
    let mut patterns = vec![
        ("CircuitBreaker".to_owned(), false, false),
        ("RegexBuilder".to_owned(), false, false),
        ("SQLite".to_owned(), false, true),
        ("git_config_bool".to_owned(), false, true),
        ("KeyDown".to_owned(), false, false),
        ("Regex(?:Set|Builder)".to_owned(), true, true),
        ("::new(".to_owned(), false, true),
    ];
    let dev = std::fs::read_to_string(input("LF_T0_DEV_C1")).unwrap();
    let rows: Vec<_> = dev
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect();
    for row in rows.chunks(10) {
        let q = &row[rng.random_range(0..row.len())];
        assert_eq!(q["class"], "C1");
        assert!(q["id"].as_str().unwrap().starts_with("C1-dev-"));
        assert_eq!(q["is_regex"], false);
        patterns.push((
            q["pattern"].as_str().unwrap().to_owned(),
            false,
            q["case_sensitive"].as_bool().unwrap(),
        ));
    }
    patterns
}

#[test]
#[ignore = "requires LF_T0_MANIFEST, LF_T0_INDEX and LF_T0_DEV_C1"]
fn r1_exactness_on_t0() {
    let manifest = Manifest::load(input("LF_T0_MANIFEST")).unwrap();
    assert_eq!(manifest.tier, "T0");
    let source = Arc::new(StaticSource::open(Some(&manifest), &input("LF_T0_INDEX")).unwrap());
    let snap = source.current();
    let repos: Vec<_> = manifest.repos.iter().map(|r| r.repo_id.as_str()).collect();
    let subset: Vec<_> = repos.iter().copied().step_by(2).collect();
    let clock = Arc::new(ManualClock::fixed());
    let vis = Arc::new(
        RefSetVisibility::from_rules(
            [("all", repos.as_slice()), ("subset", subset.as_slice())],
            clock.now(),
        )
        .unwrap(),
    );
    let core = |arm| {
        Core::with_config(
            source.clone(),
            vis.clone(),
            clock.clone(),
            CoreConfig {
                budgets: Budgets {
                    response_bytes: usize::MAX / 2,
                    line_bytes: usize::MAX / 2,
                    ..Budgets::parity()
                }
                .without_wall_time(),
                toolset: Toolset::new(arm, None).unwrap(),
                ..Default::default()
            },
        )
    };
    let canonical = core(Arm::Default);
    let frozen = core(Arm::SearchRanked1);
    let mut readers: HashMap<u32, BlobReader> = HashMap::new();
    let mut totals = [0; 4];
    let mut groups = 0;
    let mut cases = 0;
    let mut nonempty = 0;
    let mut cap_cuts = 0;
    let mut k_cuts = 0;
    for (i, (pattern, regex, cs)) in patterns().into_iter().enumerate() {
        let mut args = json!({"query":pattern, "regex":regex, "case_sensitive":cs, "k":null,
            "mode":"files","response_format":"detailed"});
        if i % 3 == 0 {
            args["refs"] = json!(["refs/**"]);
        }
        if pattern == "::new(" {
            args["scope"] = json!({"repos":["github.com/BurntSushi/ripgrep"]});
        }
        let atoms = ref_atoms_of(&[(pattern.clone(), regex, cs)]);
        // Cache the per-blob inputs for this query; the score also depends on
        // the group's path and default-ref status, so score each group separately.
        let mut bytes = HashMap::new();
        for who in ["all", "subset"] {
            // The reference needs the full structured match set. The agent
            // transport also paginates to fit its independent 48 KiB text cap.
            let all = call(&canonical, who, &args);
            assert_eq!(
                all["complete"], true,
                "{who} {pattern} {:?}",
                all["truncation_reason"]
            );
            let mut scored = Vec::new();
            for k in keys(&all) {
                let repo = snap.repo_by_id(&k.0).unwrap();
                let rf = snap.ref_by_name(repo, &k.1).unwrap();
                let doc = snap.lookup(rf, &k.2).unwrap().unwrap();
                let content = bytes.entry(doc).or_insert_with(|| {
                    let key = snap.blob_key(doc).unwrap();
                    let reader = readers.entry(repo).or_insert_with(|| {
                        GitRepo::open(&snap.repos()[repo as usize].mirror)
                            .unwrap()
                            .blob_reader()
                            .unwrap()
                    });
                    let data = reader.read_key(&key).unwrap().unwrap();
                    for (total, count) in totals.iter_mut().zip(word_counts(&data, &atoms[0].re)) {
                        *total += count;
                    }
                    data
                });
                let (score, lines) = ref_score(
                    &R1,
                    &atoms,
                    &*content,
                    &k.2,
                    Some(rf) == snap.repos()[repo as usize].default_ref,
                    &Extra::default(),
                );
                assert!(lines > 0, "canonical group has no matching line: {k:?}");
                scored.push((Reverse(score), k, lines));
            }
            scored.sort();
            groups += scored.len();
            nonempty += usize::from(!scored.is_empty());
            for (k, cap) in [(3, None), (6, None), (12, Some(1 + i % 3))] {
                let mut q = args.clone();
                q["k"] = json!(k);
                // Keep the exhaustive canonical response compact. The frozen
                // arm must produce the same group order in either output mode.
                if i % 2 == 0 {
                    q["mode"] = json!("matches");
                }
                if let Some(n) = cap {
                    q["per_repo_limit"] = json!(n);
                }
                let ranked = agent(&frozen, who, &q);
                let (capped, more) = check_ranked(&ranked, &scored, k, cap, who, &pattern);
                cases += 1;
                cap_cuts += usize::from(capped);
                k_cuts += usize::from(more);
            }
        }
    }
    println!(
        "{cases} ranked answers; {nonempty} nonempty searches; {groups} canonical groups; {k_cuts} k cuts; {cap_cuts} repo cuts; word spans [neither, Zoekt only, R1 only, both]: {totals:?}"
    );
    assert!(nonempty > 0 && k_cuts > 0 && cap_cuts > 0);
    assert!(totals[1] + totals[2] > 0 && totals[3] > 0);
}

/// Apply per-repo limits to the reference ordering before taking the first k.
fn check_ranked(
    ranked: &Value,
    scored: &[(Reverse<u64>, GKey, u64)],
    k: usize,
    cap: Option<usize>,
    who: &str,
    pattern: &str,
) -> (bool, bool) {
    let mut per = BTreeMap::new();
    let survivors: Vec<_> = scored
        .iter()
        .filter(|(_, id, _)| {
            let seen = per.entry(&id.0).or_insert(0usize);
            *seen += 1;
            cap.is_none_or(|limit| *seen <= limit)
        })
        .collect();
    let want: Vec<GKey> = survivors
        .iter()
        .take(k)
        .map(|(_, id, _)| id.clone())
        .collect();
    assert_eq!(keys(ranked), want, "{who} {pattern} k={k} cap={cap:?}");
    let capped = survivors.len() < scored.len();
    let more = survivors.len() > k;
    assert_eq!(
        ranked["rank"],
        json!({"version":"r1", "profile": if who == "all" { "open" } else { "strict" }})
    );
    assert_eq!(
        ranked["truncation_reason"]["kind"],
        if more {
            json!("k_limit")
        } else if capped {
            json!("repo_cap")
        } else {
            Value::Null
        }
    );
    assert_eq!(ranked["complete"], !more && !capped);
    assert_eq!(ranked["exact_topk"], !capped);
    for (actual, (_, _, lines)) in ranked["results"].as_array().unwrap().iter().zip(survivors) {
        assert_eq!(actual["match_count"].as_u64(), Some(*lines));
    }
    (capped, more)
}
