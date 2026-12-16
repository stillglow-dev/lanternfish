//! End-to-end generation on the fixture corpus.

use std::collections::{BTreeMap, HashSet};

use lanternfish_core::query::read_queries_jsonl;
use lanternfish_core::{
    DataLayout, Manifest, Query, QueryClass, fixtures, split_lines, walk_manifest,
};
use lanternfish_queries::dialect::{self, Severity};
use lanternfish_queries::{Bands, DfRange, GenConfig, Generated, generate, write_outputs};

/// Bands scaled down to the 22-blob fixture corpus.
fn fixture_config(seed: u64) -> GenConfig {
    let mut cfg = GenConfig::new("fixtures");
    cfg.seed = seed;
    cfg.dev = 3;
    cfg.heldout = 3;
    cfg.bands = Bands {
        c1: DfRange::new(1, 2),
        c1_min_len: 8,
        c2: DfRange::new(3, 8),
        c3_min_df: 8,
        c3_short_max_len: 3,
        c3_short_min_df: 3,
        c3_max_df: None,
        c7_max_df: None,
        c10: DfRange::new(2, 22),
    };
    cfg
}

/// Brute force, independent of `corpus::measure`: (df over unique Index
/// blobs passing the filter, matching groups passing the filter), straight
/// from `walk_manifest` and `regex::bytes` line by line.
fn brute(manifest: &Manifest, q: &Query) -> (u64, u64) {
    let re = regex::bytes::Regex::new(&q.effective_regex()).unwrap();
    let mut matching = HashSet::new();
    let mut blobs = HashSet::new();
    let mut groups = 0u64;
    walk_manifest(manifest, &lanternfish_core::SkipRules::LEGACY_D2, |item| {
        if !item.verdict.is_indexed() {
            return Ok(());
        }
        if let Some(c) = item.content
            && split_lines(c).any(|(_, l)| re.is_match(l))
        {
            matching.insert(item.occ.blob.clone());
        }
        if matching.contains(&item.occ.blob) && q.filters.matches_repo(&item.occ.repo_id) {
            groups += 1;
            blobs.insert(item.occ.blob.clone());
        }
        Ok(())
    })
    .unwrap();
    (blobs.len() as u64, groups)
}

fn all(g: &Generated) -> Vec<&Query> {
    g.dev.values().chain(g.heldout.values()).flatten().collect()
}

#[test]
fn generates_every_class_correctly_on_fixtures() {
    let tmp = tempfile::tempdir().unwrap();
    let manifest = fixtures::build(&tmp.path().join("fx")).unwrap();
    let cfg = fixture_config(42);
    let g = generate(&manifest, &cfg).unwrap();

    let mut per_class: BTreeMap<QueryClass, usize> = BTreeMap::new();
    let mut ids = HashSet::new();
    for q in all(&g) {
        *per_class.entry(q.class).or_default() += 1;
        assert!(
            dialect::validate(q, Severity::Semantic).is_ok(),
            "{q:?}: {:?}",
            dialect::check(q)
        );
        assert!(ids.insert(q.id.clone()), "duplicate id {}", q.id);
        let m = &g.report.queries[&q.id];
        let (df, groups) = brute(&manifest, q);
        assert_eq!(m.occurrences, groups, "{q:?}");
        if m.blobs_exact {
            assert_eq!(m.blobs, df, "{q:?}");
        } else {
            assert!(m.blobs >= df, "{q:?}");
        }
        match q.class {
            QueryClass::C1 => assert!(cfg.bands.c1.contains(df), "{q:?} df {df}"),
            QueryClass::C2 => assert!(cfg.bands.c2.contains(df), "{q:?} df {df}"),
            QueryClass::C8 => assert_eq!(groups, 0, "zero-hit query hits: {q:?}"),
            QueryClass::C10 => {
                let repos = q.filters.repo.as_ref().expect("C10 has a repo filter");
                assert!(!repos.is_empty());
            }
            QueryClass::C5 => assert!(!q.case_sensitive),
            QueryClass::C6 => assert!(q.is_regex && q.pattern.starts_with('^')),
            QueryClass::C7 => assert!(q.is_regex),
            QueryClass::C9 => assert!(q.is_regex && q.pattern.contains('|')),
            _ => {}
        }
        if q.class != QueryClass::C8 {
            assert!(groups > 0, "{q:?} has no hits");
        }
    }
    for class in QueryClass::ACTIVE {
        assert!(
            per_class.get(&class).copied().unwrap_or(0) > 0,
            "class {class} produced nothing: {:?}",
            g.report.classes
        );
    }

    // Dev and held-out are disjoint by pattern (case-folded for nocase).
    for class in QueryClass::ACTIVE {
        let key = |q: &Query| {
            let p = if q.class == QueryClass::C9 {
                let mut alts: Vec<&str> = q.pattern.split('|').collect();
                alts.sort_unstable();
                alts.join("|")
            } else if q.case_sensitive {
                q.pattern.clone()
            } else {
                q.pattern.to_ascii_lowercase()
            };
            (q.is_regex, q.case_sensitive, p)
        };
        let dev: HashSet<_> = g.dev[&class].iter().map(key).collect();
        for q in &g.heldout[&class] {
            assert!(!dev.contains(&key(q)), "{q:?} in both splits");
        }
    }

    // Top-k and exhaustive are both present.
    let qs = all(&g);
    assert!(qs.iter().any(|q| q.k == Some(20)));
    assert!(qs.iter().any(|q| q.k.is_none()));
}

#[test]
fn output_is_deterministic_and_readable() {
    let tmp = tempfile::tempdir().unwrap();
    let manifest = fixtures::build(&tmp.path().join("fx")).unwrap();
    let a = DataLayout::new(tmp.path().join("a"));
    let b = DataLayout::new(tmp.path().join("b"));
    let wa = write_outputs(&a, &generate(&manifest, &fixture_config(7)).unwrap()).unwrap();
    let wb = write_outputs(&b, &generate(&manifest, &fixture_config(7)).unwrap()).unwrap();
    assert_eq!(wa.files.len(), wb.files.len());
    for (fa, fb) in wa.files.iter().zip(&wb.files) {
        assert_eq!(fa.file_name(), fb.file_name());
        let (x, y) = (std::fs::read(fa).unwrap(), std::fs::read(fb).unwrap());
        assert_eq!(x, y, "{} differs between runs", fa.display());
    }
    assert!(a.queries("fixtures", "C1.dev").exists());
    assert!(a.queries("fixtures", "C10.heldout").exists());
    let dev = read_queries_jsonl(a.queries("fixtures", "dev")).unwrap();
    let held = read_queries_jsonl(a.queries("fixtures", "heldout")).unwrap();
    assert!(!dev.is_empty() && !held.is_empty());
    assert!(dev.iter().all(|q| q.id.contains("-dev-")));

    // A different seed gives a different set.
    let c = DataLayout::new(tmp.path().join("c"));
    write_outputs(&c, &generate(&manifest, &fixture_config(8)).unwrap()).unwrap();
    let other = read_queries_jsonl(c.queries("fixtures", "dev")).unwrap();
    assert_ne!(dev, other);
}

#[test]
fn c8_zero_hit_is_confirmed_by_both_oracles() {
    use lanternfish_queries::verify::{verify_zero_hit, zero_hit_queries};
    let tmp = tempfile::tempdir().unwrap();
    let manifest = fixtures::build(&tmp.path().join("fx")).unwrap();
    let mut g = generate(&manifest, &fixture_config(42)).unwrap();
    let n = zero_hit_queries(&g).len();
    assert!(n > 0, "fixtures produced no C8 queries");
    let index_dir = tmp.path().join("rg-index");

    let first = verify_zero_hit(&manifest, &g, &index_dir).unwrap();
    assert_eq!(first.checked, n);
    assert!(first.indexed, "first check must build the rg index");
    let again = verify_zero_hit(&manifest, &g, &index_dir).unwrap();
    assert!(!again.indexed, "second check must reopen the rg index");
    assert_eq!(again.rebuilt_because, None);

    // A store blob corrupted in place (same size) is detected on reopen; the
    // index is cleared and rebuilt from git, never searched as truth.
    let store = index_dir.join(lanternfish_oracle::oracle::STORE_DIR);
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    let mut stack = vec![store];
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
    let mut bytes = std::fs::read(&files[0]).unwrap();
    bytes[0] ^= 0x01;
    std::fs::write(&files[0], &bytes).unwrap();
    let healed = verify_zero_hit(&manifest, &g, &index_dir).unwrap();
    assert!(healed.indexed, "a corrupted store must be rebuilt");
    let why = healed
        .rebuilt_because
        .expect("the rebuild reason is reported");
    assert!(why.contains("corrupt"), "{why}");
    assert_eq!(std::fs::read(&files[0]).unwrap()[0], bytes[0] ^ 0x01);

    // A C8 query that does hit (a golden literal with known hits) must fail
    // loudly, never be dropped.
    let mut hitting = fixtures::golden()
        .unwrap()
        .into_iter()
        .find(|c| {
            !c.query.is_regex && !c.expected_set().is_empty() && c.query.filters.repo.is_none()
        })
        .unwrap()
        .query;
    hitting.id = "C8-injected".into();
    hitting.class = QueryClass::C8;
    g.dev.entry(QueryClass::C8).or_default().push(hitting);
    let err = verify_zero_hit(&manifest, &g, &index_dir).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("C8-injected") && msg.contains("oracle rg"),
        "{msg}"
    );
    assert!(msg.contains("oracle grep"), "{msg}");
}

/// The optional C3/C7 max-df caps hold for every generated query, and the
/// caps really bind (some uncapped C7 query is above the C7 cap).
#[test]
fn max_df_caps_bound_c3_and_c7() {
    let tmp = tempfile::tempdir().unwrap();
    let manifest = fixtures::build(&tmp.path().join("fx")).unwrap();
    let mut cfg = fixture_config(42);
    cfg.classes = vec![QueryClass::C3, QueryClass::C7];
    let uncapped = generate(&manifest, &cfg).unwrap();
    let max_c7 = all(&uncapped)
        .iter()
        .filter(|q| q.class == QueryClass::C7)
        .map(|q| brute(&manifest, q).0)
        .max()
        .expect("uncapped C7 queries");
    let cap = (max_c7 - 1).max(1);
    cfg.bands.c7_max_df = Some(cap);
    cfg.bands.c3_max_df = Some(20);
    let g = generate(&manifest, &cfg).unwrap();
    let mut c7 = 0;
    for q in all(&g) {
        let (df, _) = brute(&manifest, q);
        match q.class {
            QueryClass::C7 => {
                c7 += 1;
                assert!(df <= cap, "{q:?} df {df} > cap {cap}");
            }
            QueryClass::C3 => assert!(df <= 20, "{q:?} df {df} > 20"),
            _ => {}
        }
    }
    assert!(c7 > 0 || max_c7 <= 1, "the cap removed every C7 query");
}
