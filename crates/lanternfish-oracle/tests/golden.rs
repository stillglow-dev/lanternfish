//! Both oracles reproduce `fixtures/golden.json` exactly, through the
//! `Engine` interface, and the index can be reopened without rebuilding.

use lanternfish_core::fixtures;
use lanternfish_core::{Engine, HitSet, SearchOpts, TruncationReason};
use lanternfish_oracle::{GrepOracle, RgOracle};

fn check_engine(engine: &mut dyn Engine) {
    let data = tempfile::tempdir().unwrap();
    let m = fixtures::build(&data.path().join("fixtures")).unwrap();
    let index_dir = data.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let stats = engine.index(&m, &index_dir).unwrap();
    assert_eq!(stats.repos, 4);
    assert_eq!(stats.refs, 10);
    assert_eq!(stats.occurrences, 62);
    assert_eq!(stats.unique_blobs, 22);
    assert_eq!(stats.skipped.values().sum::<u64>(), 7);

    let mut failures = Vec::new();
    for case in fixtures::golden().unwrap() {
        let q = &case.query;
        let truth = case.expected_set();
        let res = engine.search(q, &SearchOpts::exhaustive()).unwrap();
        assert!(res.complete, "{}: exhaustive result incomplete", q.id);
        let got: HitSet = res.hits.iter().cloned().collect();
        assert_eq!(got.len(), res.hits.len(), "{}: duplicate hits", q.id);
        let diff = HitSet::diff(&truth, &got);
        if !diff.is_exact() {
            failures.push(format!("{} {:?}: {diff:?}", q.id, q.pattern));
        }
        assert!(res.hits.iter().all(|h| h.line_text.is_some()), "{}", q.id);

        if let Some(k) = q.k {
            let res = engine.search(q, &SearchOpts::default()).unwrap();
            let got: HitSet = res.hits.into_iter().collect();
            let check = HitSet::check_topk(&truth, &got, k);
            assert!(check.is_sound(), "{}: {check:?}", q.id);
            assert_eq!(res.truncation_reason, Some(TruncationReason::KLimit));
        }
    }
    assert!(
        failures.is_empty(),
        "{} golden mismatches:\n{}",
        engine.name(),
        failures.join("\n")
    );

    // Line text is exactly the line without its `\n` (the `\r` stays).
    let crlf = fixtures::golden()
        .unwrap()
        .into_iter()
        .find(|c| c.query.id == "G12")
        .unwrap();
    let res = engine
        .search(&crlf.query, &SearchOpts::exhaustive())
        .unwrap();
    assert_eq!(res.hits[0].line_text.as_deref(), Some("CRLF_MARKER end\r"));
}

#[test]
fn rg_reproduces_golden() {
    check_engine(&mut RgOracle::legacy_d2());
}

#[test]
fn grep_reproduces_golden() {
    check_engine(&mut GrepOracle::legacy_d2());
}

#[test]
fn open_reloads_without_rebuilding() {
    let data = tempfile::tempdir().unwrap();
    let m = fixtures::build(&data.path().join("fixtures")).unwrap();
    let index_dir = data.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    RgOracle::legacy_d2().index(&m, &index_dir).unwrap();

    let mut rg = RgOracle::legacy_d2();
    rg.open(&m, &index_dir).unwrap();
    let mut grep = GrepOracle::legacy_d2();
    grep.open(&m, &index_dir).unwrap();
    for case in fixtures::golden().unwrap() {
        for e in [&rg as &dyn Engine, &grep] {
            let got: HitSet = e
                .search(&case.query, &SearchOpts::exhaustive())
                .unwrap()
                .hits
                .into_iter()
                .collect();
            assert_eq!(got, case.expected_set(), "{} {}", e.name(), case.query.id);
        }
    }

    // A manifest with different refs is rejected as stale.
    let mut other = m.clone();
    other.repos.pop();
    assert!(RgOracle::legacy_d2().open(&other, &index_dir).is_err());
    // So is an index built under other skip rules or oracle code: its
    // header's provenance differs.
    let rev = index_dir.join(lanternfish_oracle::oracle::REVERSE_INDEX_FILE);
    let text = std::fs::read_to_string(&rev).unwrap();
    let (head, rest) = text.split_once('\n').unwrap();
    let mut header: serde_json::Value = serde_json::from_str(head).unwrap();
    assert_eq!(
        header["provenance"],
        lanternfish_oracle::materialize::build_provenance(&lanternfish_core::SkipRules::LEGACY_D2)
    );
    // A changed value, then a header from before the field existed.
    for stale in [Some("oracle-0|skip_rules=old"), None] {
        match stale {
            Some(v) => header["provenance"] = v.into(),
            None => {
                header.as_object_mut().unwrap().remove("provenance");
            }
        }
        std::fs::write(&rev, format!("{header}\n{rest}")).unwrap();
        let err = format!(
            "{:#}",
            RgOracle::legacy_d2().open(&m, &index_dir).unwrap_err()
        );
        assert!(err.contains("skip rules"), "{err}");
    }
    // Searching before index/open is an error, not an empty answer.
    let q = &fixtures::golden().unwrap()[0].query;
    assert!(
        RgOracle::legacy_d2()
            .search(q, &SearchOpts::exhaustive())
            .is_err()
    );
}

#[test]
fn budget_exhaustion_is_reported() {
    let data = tempfile::tempdir().unwrap();
    let m = fixtures::build(&data.path().join("fixtures")).unwrap();
    let index_dir = data.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let mut rg = RgOracle::legacy_d2();
    rg.index(&m, &index_dir).unwrap();
    let q = &fixtures::golden().unwrap()[0].query;
    let opts = SearchOpts {
        budget: Some(std::time::Duration::ZERO),
        ..SearchOpts::exhaustive()
    };
    let res = rg.search(q, &opts).unwrap();
    assert!(!res.complete);
    assert_eq!(res.truncation_reason, Some(TruncationReason::Budget));
}

/// `search_grouped` (what truth generation uses) yields exactly the golden
/// sets, in canonical order, with the same digest as the expected hits; and
/// a [`TruthCache`] stores it as lines or, over the budget, as group digests
/// with the same digest.
#[test]
fn grouped_answers_and_truth_cache_match_golden() {
    use lanternfish_oracle::truth::{self, Provenance};
    use lanternfish_oracle::{TruthCache, TruthKind};
    let data = tempfile::tempdir().unwrap();
    let m = fixtures::build(&data.path().join("fixtures")).unwrap();
    for (mut engine, tool) in [
        (
            Box::new(RgOracle::legacy_d2()) as Box<dyn Engine>,
            lanternfish_oracle::Tool::Rg,
        ),
        (
            Box::new(GrepOracle::legacy_d2()),
            lanternfish_oracle::Tool::Grep,
        ),
    ] {
        let index_dir = data.path().join(format!("index-{}", tool.name()));
        std::fs::create_dir_all(&index_dir).unwrap();
        engine.index(&m, &index_dir).unwrap();
        let mut oracle =
            lanternfish_oracle::ExternalOracle::new(tool, lanternfish_core::SkipRules::LEGACY_D2);
        oracle.open(&m, &index_dir).unwrap();
        let prov = Provenance::detect(
            tool.name(),
            truth::ORACLE_CODE_VERSION,
            &lanternfish_core::SkipRules::LEGACY_D2,
        );
        let (cache, _) = TruthCache::open(&data.path().join(tool.name()), &m, prov, 5).unwrap();
        for case in fixtures::golden().unwrap() {
            let q = &case.query;
            let g = oracle.search_grouped(q, None).unwrap();
            assert!(g.complete);
            let got: HitSet = g
                .groups()
                .flat_map(|(r, f, p, l)| {
                    l.iter().map(move |&n| lanternfish_core::Hit {
                        repo: r.into(),
                        ref_name: f.into(),
                        path: p.into(),
                        line_number: n,
                        line_text: None,
                    })
                })
                .collect();
            assert_eq!(got, case.expected_set(), "{}", q.id);
            assert_eq!(g.hits() as usize, case.expected.len(), "{}", q.id);
            let want = truth::digest_unsorted(
                case.expected_set()
                    .groups()
                    .iter()
                    .map(|(k, l)| (k, l.iter().copied().collect::<Vec<_>>()))
                    .collect::<Vec<_>>()
                    .iter()
                    .map(|(k, l)| (*k, l.as_slice())),
            )
            .unwrap();
            assert_eq!(g.summary().unwrap(), want, "{}", q.id);

            let key = cache
                .key(q, &truth::prepared_key(tool, q).unwrap())
                .unwrap();
            let meta = cache.store(&q.id, &key, g.hits(), g.groups()).unwrap();
            assert_eq!(meta.summary(), want, "{}", q.id);
            let kind = if g.hits() > 5 {
                TruthKind::GroupDigests
            } else {
                TruthKind::Lines
            };
            assert_eq!(meta.kind, kind, "{}", q.id);
            assert_eq!(cache.lookup(&q.id, &key).unwrap(), Some(meta));
        }
    }
}

/// Flip one byte of the first non-empty stored blob, keeping its size.
fn corrupt_one_blob(store: &std::path::Path) -> std::path::PathBuf {
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    let mut stack = vec![store.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if std::fs::metadata(&p).unwrap().len() > 0 {
                files.push(p);
            }
        }
    }
    files.sort();
    let victim = files.into_iter().next().expect("a non-empty blob");
    let mut bytes = std::fs::read(&victim).unwrap();
    bytes[0] ^= 0x01;
    std::fs::write(&victim, &bytes).unwrap();
    victim
}

#[test]
fn a_same_size_corrupted_store_blob_is_refused() {
    let data = tempfile::tempdir().unwrap();
    let m = fixtures::build(&data.path().join("fixtures")).unwrap();
    let index_dir = data.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    RgOracle::legacy_d2().index(&m, &index_dir).unwrap();
    let victim = corrupt_one_blob(&index_dir.join(lanternfish_oracle::oracle::STORE_DIR));
    let oid = victim.file_name().unwrap().to_str().unwrap().to_owned();

    // Reopening (--reuse-index, the C8 verifier) re-hashes the store.
    for e in [
        RgOracle::legacy_d2().open(&m, &index_dir),
        GrepOracle::legacy_d2().open(&m, &index_dir),
    ] {
        let err = format!("{:#}", e.expect_err("a corrupted store must not reopen"));
        assert!(err.contains(&oid), "{err}");
    }
    // Re-materializing into the same store compares the bytes, not the size.
    let err = format!(
        "{:#}",
        RgOracle::legacy_d2()
            .index(&m, &index_dir)
            .expect_err("a corrupted store must not be reused")
    );
    assert!(err.contains(&oid), "{err}");
}
