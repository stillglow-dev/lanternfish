//! Incremental updates equal a from-scratch rebuild (P2.6-lite property
//! test, seeded; a stand-in for `proptest`).
//!
//! A replay of pushes over synthetic histories (two repos with identical
//! history, so blobs are shared across repos) and the fixture repos: refs
//! advance along history, rewind (force pushes), branches and tags appear,
//! move and disappear, whole repos leave and return, and the manifest
//! sometimes returns to the base's. After every step the incrementally
//! updated index (sometimes reopened from disk, sometimes compacted) must
//! equal a fresh build of the same manifest:
//! - structurally: every (repo, ref, path, blob) occurrence equals the
//!   manifest walk's indexed occurrences, as a multiset;
//! - for every query of the sample (the golden queries, synthetic token and
//!   regex queries, repo filters, and literals cut from the overlay's and
//!   the base's blobs): the exhaustive answer with line text, the streamed
//!   answer, and top-k soundness and completeness at several k.
//!
//! `LANTERNFISH_INCREMENTAL_STEPS` sets the number of steps (default 24).

mod common;

use std::collections::BTreeMap;

use common::{
    SynthRepo, exhaustive, query, ref_at, repo_entry, streamed, synth_repo, tree_commit,
    walk_occurrences,
};
use lanternfish_core::{Engine, HitSet, Manifest, Query, SearchOpts, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_index::generation::{Generation, SegmentCache};
use lanternfish_index::snapshot::{DocRef, RefSource};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use roaring::RoaringBitmap;

struct World {
    synth: SynthRepo,
    fixtures: Manifest,
    /// Distinct (commit, tree) per fixture repo.
    fixture_commits: BTreeMap<String, Vec<(String, String)>>,
}

const SYNTH: [&str; 2] = ["synth/one", "synth/two"];

fn mutate(w: &World, rng: &mut ChaCha8Rng, m: &Manifest, base: &Manifest, n: &mut u32) -> Manifest {
    let mut m = m.clone();
    let commits = |repo: &str| -> Vec<(String, String)> {
        if SYNTH.contains(&repo) {
            w.synth.commits.clone()
        } else {
            w.fixture_commits[repo].clone()
        }
    };
    for _ in 0..rng.random_range(1..=3) {
        match rng.random_range(0..20) {
            // Back to exactly the base's manifest.
            0 => return base.clone(),
            // No change at all.
            1 => {}
            // A whole repo leaves, or returns.
            2 => {
                if m.repos.len() > 1 && rng.random_bool(0.5) {
                    let i = rng.random_range(1..m.repos.len());
                    m.repos.remove(i);
                } else {
                    let all: Vec<&str> = SYNTH
                        .iter()
                        .copied()
                        .chain(w.fixtures.repos.iter().map(|r| r.repo_id.as_str()))
                        .collect();
                    let id = all[rng.random_range(0..all.len())];
                    if m.repo(id).is_none() {
                        let r = if SYNTH.contains(&id) {
                            let c = &w.synth.commits
                                [w.synth.main[rng.random_range(0..w.synth.main.len())]];
                            repo_entry(id, &w.synth.dir, vec![ref_at("refs/heads/main", c)])
                        } else {
                            w.fixtures.repo(id).unwrap().clone()
                        };
                        m.repos.push(r);
                    }
                }
            }
            op => {
                let i = rng.random_range(0..m.repos.len());
                let repo = &mut m.repos[i];
                let cs = commits(&repo.repo_id);
                let default = repo.default_branch.clone();
                match op {
                    // Advance or rewind the default branch along main.
                    3..=8 if SYNTH.contains(&repo.repo_id.as_str()) => {
                        let r = repo.refs.iter_mut().find(|r| r.name == default).unwrap();
                        let at = w
                            .synth
                            .main
                            .iter()
                            .position(|&c| w.synth.commits[c].0 == r.commit)
                            .unwrap_or(0) as i64;
                        let step = if op <= 6 {
                            rng.random_range(1..=3)
                        } else {
                            -rng.random_range(1..=5)
                        };
                        let to = (at + step).clamp(0, w.synth.main.len() as i64 - 1) as usize;
                        *r = ref_at(&default, &w.synth.commits[w.synth.main[to]]);
                    }
                    // A new branch or tag.
                    3..=12 => {
                        *n += 1;
                        let name = if rng.random_bool(0.7) {
                            format!("refs/heads/b{n}")
                        } else {
                            format!("refs/tags/t{n}")
                        };
                        let c = &cs[rng.random_range(0..cs.len())];
                        repo.refs.push(ref_at(&name, c));
                    }
                    // Move a ref anywhere.
                    13..=15 => {
                        let j = rng.random_range(0..repo.refs.len());
                        let name = repo.refs[j].name.clone();
                        repo.refs[j] = ref_at(&name, &cs[rng.random_range(0..cs.len())]);
                    }
                    // Delete a ref (never the default branch).
                    _ => {
                        let others: Vec<usize> = (0..repo.refs.len())
                            .filter(|&j| repo.refs[j].name != default)
                            .collect();
                        if !others.is_empty() {
                            repo.refs.remove(others[rng.random_range(0..others.len())]);
                        }
                    }
                }
            }
        }
    }
    m.sort();
    m.validate().unwrap();
    m
}

/// Literal queries cut from lines of `content`.
fn cut_literals(rng: &mut ChaCha8Rng, content: &[u8], id: &str, out: &mut Vec<Query>) {
    let lines: Vec<&[u8]> = lanternfish_core::split_lines(content)
        .map(|(_, l)| l)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return;
    }
    let l = lines[rng.random_range(0..lines.len())];
    let a = rng.random_range(0..l.len());
    let b = (a + rng.random_range(1..=30)).min(l.len());
    let Ok(s) = std::str::from_utf8(&l[a..b]) else {
        return;
    };
    for (j, cs) in [true, false].into_iter().enumerate() {
        let q = Query {
            id: format!("{id}-{j}"),
            class: lanternfish_core::QueryClass::C1,
            pattern: s.to_owned(),
            is_regex: false,
            case_sensitive: cs,
            filters: Default::default(),
            k: None,
        };
        if q.validate().is_ok() {
            out.push(q);
        }
    }
}

fn fixed_queries() -> Vec<Query> {
    let mut qs: Vec<Query> = fixtures::golden()
        .unwrap()
        .into_iter()
        .map(|g| g.query)
        .collect();
    let two = || Some(vec!["synth/two".to_owned()]);
    let one = || Some(vec!["synth/one".to_owned()]);
    for (i, (p, re, cs, f)) in [
        ("TOKEN_7", false, true, None),
        ("TOKEN_42", false, true, None),
        ("TOKEN_1[0-9]\\b", true, true, None),
        ("^line (alpha|beta) ", true, true, None),
        ("gamma$", true, true, None),
        ("kelvin", false, false, None),
        ("foo_bar Err", false, true, None),
        ("alpha", false, true, two()),
        ("TOKEN_3", false, true, one()),
        ("nil\r", false, true, None),
        ("LARGE_FILE_MARKER", false, true, None),
        ("NOT_THERE_ANYWHERE", false, true, None),
    ]
    .into_iter()
    .enumerate()
    {
        qs.push(query(&format!("S{i:02}"), p, re, cs, f));
    }
    qs
}

fn compare(step: usize, inc: &SpikeEngine, fresh: &SpikeEngine, m: &Manifest, qs: &[Query]) {
    let occ = inc.snapshot().unwrap().occurrences().unwrap();
    assert_eq!(
        occ,
        fresh.snapshot().unwrap().occurrences().unwrap(),
        "step {step}: occurrences differ from a rebuild"
    );
    assert_eq!(
        occ,
        walk_occurrences(m),
        "step {step}: occurrences differ from the walk"
    );
    // I1: a blob lives in exactly one segment.
    let snap = inc.snapshot().unwrap();
    if let Some(ov) = snap.overlay_index() {
        let base: std::collections::HashSet<&String> = snap.base().meta().blobs.iter().collect();
        for b in &ov.meta().blobs {
            assert!(!base.contains(b), "step {step}: {b} is in both segments");
        }
    }
    for q in qs {
        let want = exhaustive(fresh, q);
        assert_eq!(exhaustive(inc, q), want, "step {step}: {} exhaustive", q.id);
        assert_eq!(
            streamed(inc, q),
            streamed(fresh, q),
            "step {step}: {} streamed",
            q.id
        );
        let truth: HitSet = want.iter().map(|(k, _)| k.clone().into()).collect();
        let groups = truth.groups().len();
        for k in [1usize, 3, 7] {
            let opts = SearchOpts {
                k: Some(k),
                ..Default::default()
            };
            for e in [inc, fresh] {
                let r = e.search(q, &opts).unwrap();
                let got: HitSet = r.hits.iter().cloned().collect();
                let chk = HitSet::check_topk(&truth, &got, k);
                assert!(
                    chk.is_sound(),
                    "step {step}: {} top-{k} unsound: {chk:?}",
                    q.id
                );
                assert_eq!(
                    chk.groups_returned,
                    k.min(groups),
                    "step {step}: {} top-{k}",
                    q.id
                );
                assert_eq!(
                    r.complete,
                    groups <= k,
                    "step {step}: {} top-{k} complete",
                    q.id
                );
            }
        }
    }
}

type Occ4 = (String, String, String, String);

/// Every occurrence of `g` through its expander, as (repo, ref, path,
/// blob), sorted.
fn gen_occurrences(g: &Generation) -> Vec<Occ4> {
    let mut ex = g.expander().unwrap();
    let mut buf = Vec::new();
    let mut out = Vec::new();
    for d in 0..g.n_docs() {
        buf.clear();
        ex.occurrences(d, &mut buf).unwrap();
        for &(s, p) in &buf {
            let lr = &g.live_refs()[s as usize];
            out.push((
                lr.repo.clone(),
                lr.name.clone(),
                g.path(p).unwrap().to_owned(),
                g.blob_key(d).unwrap().to_owned(),
            ));
        }
    }
    out.sort();
    out
}

fn live_index(g: &Generation) -> BTreeMap<(String, String), u32> {
    g.live_refs()
        .iter()
        .enumerate()
        .map(|(i, r)| ((r.repo.clone(), r.name.clone()), i as u32))
        .collect()
}

/// The stream of places against the expander, for random docs and refs:
/// the same places in canonical order, wherever a walk stops exactly the refs
/// that have more, and each doc's own places and refs.
fn check_places(step: usize, g: &Generation, rng: &mut ChaCha8Rng) {
    let mut ex = g.expander().unwrap();
    let mut of: Vec<Vec<(u32, u32)>> = Vec::new();
    for d in 0..g.n_docs() {
        let mut v = Vec::new();
        ex.occurrences(d, &mut v).unwrap();
        v.sort_unstable();
        of.push(v);
    }
    for d in 0..g.n_docs() {
        let want: RoaringBitmap = of[d as usize].iter().map(|&(s, _)| s).collect();
        assert_eq!(g.refs_of_doc(d).unwrap(), want, "step {step}: refs of {d}");
    }
    for (docs, refs) in [(1.0, 1.0), (1.0, 0.4), (0.3, 1.0), (0.1, 0.5), (0.02, 0.3)] {
        let docs: RoaringBitmap = (0..g.n_docs()).filter(|_| rng.random_bool(docs)).collect();
        let refs: RoaringBitmap = (0..g.live_refs().len() as u32)
            .filter(|_| rng.random_bool(refs))
            .collect();
        let mut want: Vec<(u32, u32, u32)> = docs
            .iter()
            .flat_map(|d| of[d as usize].iter().map(move |&(s, p)| (s, p, d)))
            .filter(|(s, _, _)| refs.contains(*s))
            .collect();
        want.sort_by_key(|&(s, p, _)| (g.ref_rank(s), g.path_rank(p).unwrap()));

        let mut places = g.places(&docs, &refs).unwrap();
        let stop = rng.random_range(0..=want.len());
        for (i, w) in want.iter().enumerate() {
            if i == stop {
                let rest = places.rest().unwrap();
                let mut later: Vec<u32> = want[i..].iter().map(|w| w.0).collect();
                later.dedup();
                assert_eq!(rest, later, "step {step}");
            }
            assert_eq!(places.next().unwrap().as_ref(), Some(w), "step {step}: {i}");
            if rng.random_bool(0.05) {
                let d = docs.select(rng.random_range(0..docs.len() as u32)).unwrap();
                let mut got = Vec::new();
                let all = places
                    .of_doc(d, &mut |s, p| {
                        got.push((s, p));
                        Ok(true)
                    })
                    .unwrap();
                assert!(all);
                got.sort_unstable();
                let mut want = of[d as usize].clone();
                want.retain(|(s, _)| refs.contains(*s));
                assert_eq!(got, want, "step {step}: places of {d}");
                let mut n = 0;
                let all = places.of_doc(d, &mut |_, _| {
                    n += 1;
                    Ok(false)
                });
                assert_eq!((all.unwrap(), n), (want.is_empty(), want.len().min(1)));
            }
        }
        assert_eq!(places.next().unwrap(), None, "step {step}");
        assert!(places.rest().unwrap().is_empty(), "step {step}");
    }
}

/// The occurrence-level API of the incrementally updated generation
/// (opened pinned, through `cache`) against the rebuild's and the manifest
/// walk, in string space (design `serving-incremental.md` §3): the
/// expander's occurrence multiset; `lookup` at every indexed path, every
/// tombstoned path and a missing path; exact visible docs for random ref
/// sets against a brute force; and the canonical order of
/// `(ref_rank, path_rank)`. Returns the generation and the number of docs
/// hidden by tombstones (`gone`), so the caller can check the exact-VB rule
/// was exercised.
fn check_generation(
    step: usize,
    inc_dir: &std::path::Path,
    fresh_dir: &std::path::Path,
    m: &Manifest,
    rng: &mut ChaCha8Rng,
    cache: &SegmentCache,
) -> (Generation, u64) {
    let g = Generation::open_current(inc_dir, cache).unwrap();
    assert!(g.base_segment().is_pinned(), "step {step}: base not pinned");
    let f = Generation::open(fresh_dir, None).unwrap();
    let walk = walk_occurrences(m);
    let occ = gen_occurrences(&g);
    assert_eq!(occ, walk, "step {step}: expander occurrences vs the walk");
    assert_eq!(occ, gen_occurrences(&f), "step {step}: expander vs rebuild");

    // lookup
    let (gi, fi) = (live_index(&g), live_index(&f));
    assert_eq!(
        gi.keys().collect::<Vec<_>>(),
        fi.keys().collect::<Vec<_>>(),
        "step {step}: live refs"
    );
    let blob = |g: &Generation, s: u32, p: &str| {
        g.lookup(s, p)
            .unwrap()
            .map(|d| g.blob_key(d).unwrap().to_owned())
    };
    for (repo, name, path, b) in &walk {
        let k = (repo.clone(), name.clone());
        assert_eq!(
            blob(&g, gi[&k], path).as_deref(),
            Some(b.as_str()),
            "step {step}: lookup {repo} {name} {path}"
        );
    }
    let mut probes: Vec<(u32, String)> = Vec::new();
    if let Some(data) = g.overlay_data() {
        let paths = &g.base_index().meta().paths;
        for (s, r) in data.refs.iter().enumerate() {
            if let RefSource::Derived { tombstones, .. } = &r.source {
                for &t in tombstones {
                    probes.push((s as u32, paths[t as usize].clone()));
                }
            }
        }
    }
    for s in 0..g.live_refs().len() as u32 {
        probes.push((s, "no/such/path.txt".into()));
        if g.n_paths() > 0 {
            let p = rng.random_range(0..g.n_paths());
            probes.push((s, g.path(p).unwrap().to_owned()));
        }
    }
    for (s, p) in &probes {
        let lr = &g.live_refs()[*s as usize];
        let fs = fi[&(lr.repo.clone(), lr.name.clone())];
        assert_eq!(
            blob(&g, *s, p),
            blob(&f, fs, p),
            "step {step}: lookup {} {} {p}",
            lr.repo,
            lr.name
        );
    }

    // Exact visible docs (VB) for random ref sets, against a brute force
    // over the walk.
    let names: Vec<&(String, String)> = gi.keys().collect();
    for round in 0..8 {
        let want_refs: Vec<&(String, String)> = if round == 0 {
            names.clone()
        } else {
            names
                .iter()
                .copied()
                .filter(|_| rng.random_bool(0.4))
                .collect()
        };
        let mut rg = RoaringBitmap::new();
        let mut rf = RoaringBitmap::new();
        for k in &want_refs {
            rg.insert(gi[*k]);
            rf.insert(fi[*k]);
        }
        let set: std::collections::BTreeSet<&(String, String)> =
            want_refs.iter().copied().collect();
        let truth: std::collections::BTreeSet<String> = walk
            .iter()
            .filter(|(r, n, _, _)| set.contains(&(r.clone(), n.clone())))
            .map(|o| o.3.clone())
            .collect();
        let blobs = |g: &Generation, r: &RoaringBitmap| -> std::collections::BTreeSet<String> {
            g.docs_of_refs(r)
                .unwrap()
                .iter()
                .map(|d| g.blob_key(d).unwrap().to_owned())
                .collect()
        };
        assert_eq!(blobs(&g, &rg), truth, "step {step}: VB of {set:?}");
        assert_eq!(blobs(&f, &rf), truth, "step {step}: rebuild VB of {set:?}");
    }

    check_places(step, &g, rng);

    // Canonical order: ranks sort exactly as the strings do.
    let mut by_rank: Vec<u32> = (0..g.live_refs().len() as u32).collect();
    by_rank.sort_by_key(|&s| g.ref_rank(s));
    let names_in_rank: Vec<(&str, &str)> = by_rank
        .iter()
        .map(|&s| {
            let r = &g.live_refs()[s as usize];
            (r.repo.as_str(), r.name.as_str())
        })
        .collect();
    assert!(
        names_in_rank.windows(2).all(|w| w[0] < w[1]),
        "step {step}: ref ranks out of string order"
    );
    let mut paths: Vec<u32> = (0..g.n_paths()).collect();
    paths.sort_by_key(|&p| g.path_rank(p).unwrap());
    assert!(
        paths
            .windows(2)
            .all(|w| g.path(w[0]).unwrap() < g.path(w[1]).unwrap()),
        "step {step}: path ranks out of string order"
    );

    let gone: u64 = (0..g.live_refs().len() as u32)
        .map(|s| g.gone(s).unwrap().len())
        .sum();
    (g, gone)
}

#[test]
fn incremental_updates_equal_rebuilds() {
    let steps: usize = std::env::var("LANTERNFISH_INCREMENTAL_STEPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(24);
    let dir = tempfile::tempdir().unwrap();
    let fixtures_m = fixtures::build(&dir.path().join("fixtures")).unwrap();
    let synth = synth_repo(&dir.path().join("synth.git"), 7, 120, 14, 6, 6);
    let mut fixture_commits = BTreeMap::new();
    for r in &fixtures_m.repos {
        let mut v: Vec<(String, String)> = r
            .refs
            .iter()
            .map(|f| (f.commit.clone(), f.root_tree.clone()))
            .collect();
        v.sort();
        v.dedup();
        fixture_commits.insert(r.repo_id.clone(), v);
    }
    let w = World {
        synth,
        fixtures: fixtures_m,
        fixture_commits,
    };
    // Base: synth/one at main~6 with one side branch, synth/two at main~10,
    // and the fixtures.
    let main = |back: usize| &w.synth.commits[w.synth.main[w.synth.main.len() - 1 - back]];
    let mut base = w.fixtures.clone();
    base.repos.push(repo_entry(
        "synth/one",
        &w.synth.dir,
        vec![
            ref_at("refs/heads/main", main(6)),
            ref_at(
                "refs/heads/side",
                &w.synth.commits[*w.synth.main.last().unwrap() + 1],
            ),
        ],
    ));
    base.repos.push(repo_entry(
        "synth/two",
        &w.synth.dir,
        vec![ref_at("refs/heads/main", main(10))],
    ));
    base.sort();
    base.validate().unwrap();

    let inc_dir = dir.path().join("inc");
    let fresh_dir = dir.path().join("fresh");
    std::fs::create_dir_all(&inc_dir).unwrap();
    std::fs::create_dir_all(&fresh_dir).unwrap();
    let mut inc = SpikeEngine::legacy_d2();
    inc.index(&base, &inc_dir).unwrap();
    let fixed = fixed_queries();
    let mut rng = ChaCha8Rng::seed_from_u64(0x1AC2_E3E7);
    let mut m = base.clone();
    let mut n = 0u32;
    let (mut overlays, mut compactions, mut reopens, mut deleted) = (0, 0, 0, 0);
    let cache = SegmentCache::new();
    let mut prev: Option<Generation> = None;
    let (mut gone_total, mut base_reused) = (0u64, 0usize);
    for step in 1..=steps {
        m = mutate(&w, &mut rng, &m, &base, &mut n);
        let stats = inc.update(&m, &inc_dir).unwrap();
        assert_eq!(stats.extra["incremental"], true, "step {step}");
        if step == steps / 2 || rng.random_bool(0.1) {
            inc.compact(&m, &inc_dir).unwrap();
            compactions += 1;
        }
        if rng.random_bool(0.3) {
            inc = SpikeEngine::legacy_d2();
            inc.open(&m, &inc_dir).unwrap();
            reopens += 1;
        }
        let mut fresh = SpikeEngine::legacy_d2();
        fresh.index(&m, &fresh_dir).unwrap();

        // Change-biased literals: from overlay docs, the base docs adds
        // point at, and random base docs (tombstoned ones included).
        let snap = inc.snapshot().unwrap();
        let mut qs = fixed.clone();
        if let Some(data) = snap.overlay_data() {
            overlays += 1;
            deleted += snap.base().meta().refs.len()
                - data
                    .refs
                    .iter()
                    .filter(|r| matches!(r.source, RefSource::Base { .. }))
                    .count();
            let adds: Vec<DocRef> = data
                .refs
                .iter()
                .filter_map(|r| match &r.source {
                    RefSource::Derived { adds, .. } => Some(adds.iter().map(|a| a.doc)),
                    RefSource::Base { .. } => None,
                })
                .flatten()
                .collect();
            for j in 0..6.min(adds.len()) {
                let content = match adds[rng.random_range(0..adds.len())] {
                    DocRef::Base(d) => snap.base().content(d).unwrap(),
                    DocRef::Overlay(d) => snap.overlay_index().unwrap().content(d).unwrap(),
                };
                cut_literals(&mut rng, content, &format!("A{step}-{j}"), &mut qs);
            }
        }
        for j in 0..4 {
            let d = rng.random_range(0..snap.base().n_docs());
            cut_literals(
                &mut rng,
                snap.base().content(d).unwrap(),
                &format!("B{step}-{j}"),
                &mut qs,
            );
        }
        compare(step, &inc, &fresh, &m, &qs);
        let (g, gone) = check_generation(step, &inc_dir, &fresh_dir, &m, &mut rng, &cache);
        gone_total += gone;
        // A refresh over the same base reuses its open segment (and pin).
        if let Some(p) = &prev
            && p.record().unwrap().base == g.record().unwrap().base
        {
            assert!(
                std::sync::Arc::ptr_eq(p.base_segment(), g.base_segment()),
                "step {step}: base segment re-opened"
            );
            base_reused += 1;
        }
        prev = Some(g);
    }
    assert!(gone_total > 0, "no step hid a base doc behind tombstones");
    assert!(base_reused > 0, "no step reused the base segment");
    // The replay must have exercised overlays, deleted base refs,
    // compaction and reopening.
    assert!(overlays > steps / 2, "overlays {overlays}");
    assert!(
        deleted > 0 && reopens > 0 && compactions > 0,
        "deleted {deleted} reopens {reopens} compactions {compactions}"
    );
    eprintln!(
        "{steps} steps: {overlays} with an overlay, {compactions} compactions, {reopens} reopens"
    );
}

/// Refs that move again while the previous overlay already holds a derived
/// entry for them (no compaction between) must be re-derived, not reused:
/// the reuse path keys on the ref name, so only its root-tree check stops
/// it from serving the old tree. The seeded replay above reaches this case
/// only on some seeds; these steps reach it on every run, alongside refs
/// that did not move (which must be reused) and a move back to an earlier
/// tree.
#[test]
fn derived_refs_moved_twice_without_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let fixtures_m = fixtures::build(&dir.path().join("fixtures")).unwrap();
    let synth = synth_repo(&dir.path().join("synth.git"), 7, 120, 14, 6, 6);
    let main = |back: usize| &synth.commits[synth.main[synth.main.len() - 1 - back]];
    let side = &synth.commits[*synth.main.last().unwrap() + 1];
    // (synth/one main, synth/one side, synth/one b1, synth/two main);
    // `None` leaves the ref out.
    let manifest =
        |one: usize, side_at: Option<&(String, String)>, b1: Option<usize>, two: usize| {
            let mut refs = vec![ref_at("refs/heads/main", main(one))];
            if let Some(c) = side_at {
                refs.push(ref_at("refs/heads/side", c));
            }
            if let Some(b) = b1 {
                refs.push(ref_at("refs/heads/b1", main(b)));
            }
            let mut m = fixtures_m.clone();
            m.repos.push(repo_entry("synth/one", &synth.dir, refs));
            m.repos.push(repo_entry(
                "synth/two",
                &synth.dir,
                vec![ref_at("refs/heads/main", main(two))],
            ));
            m.sort();
            m.validate().unwrap();
            m
        };
    let base = manifest(10, Some(side), None, 10);
    // Each step: the manifest, whether to reopen from disk first, and the
    // minimum number of reused refs the update must report.
    let steps = [
        // main, side and synth/two move; a new branch.
        (manifest(6, Some(main(4)), Some(3), 8), false, 0),
        // main, side and b1 move again; synth/two is reused.
        (manifest(2, Some(main(1)), Some(9), 8), false, 1),
        // From disk: main and b1 move back to their step-1 trees.
        (manifest(6, Some(main(1)), Some(3), 8), true, 2),
        // One more move of main only; everything else is reused.
        (manifest(0, Some(main(1)), Some(3), 8), false, 3),
        // main returns to the base tree, b1 is deleted, synth/two moves.
        (manifest(10, Some(main(1)), None, 0), true, 1),
    ];

    let inc_dir = dir.path().join("inc");
    let fresh_dir = dir.path().join("fresh");
    std::fs::create_dir_all(&inc_dir).unwrap();
    std::fs::create_dir_all(&fresh_dir).unwrap();
    let mut inc = SpikeEngine::legacy_d2();
    inc.index(&base, &inc_dir).unwrap();
    let fixed = fixed_queries();
    let mut rng = ChaCha8Rng::seed_from_u64(0x2E_D0B1);
    let cache = SegmentCache::new();
    let mut gone_total = 0;
    for (i, (m, reopen, min_reused)) in steps.iter().enumerate() {
        let step = i + 1;
        if *reopen {
            let prev = if i == 0 { &base } else { &steps[i - 1].0 };
            inc = SpikeEngine::legacy_d2();
            inc.open(prev, &inc_dir).unwrap();
        }
        let stats = inc.update(m, &inc_dir).unwrap();
        assert_eq!(stats.extra["incremental"], true, "step {step}");
        let reused = stats.extra["refs_reused"].as_u64().unwrap();
        assert!(reused >= *min_reused, "step {step}: {reused} refs reused");
        let mut fresh = SpikeEngine::legacy_d2();
        fresh.index(m, &fresh_dir).unwrap();

        let snap = inc.snapshot().unwrap();
        let data = snap.overlay_data().expect("an overlay");
        let mut qs = fixed.clone();
        let adds: Vec<DocRef> = data
            .refs
            .iter()
            .filter_map(|r| match &r.source {
                RefSource::Derived { adds, .. } => Some(adds.iter().map(|a| a.doc)),
                RefSource::Base { .. } => None,
            })
            .flatten()
            .collect();
        for j in 0..12.min(adds.len()) {
            let content = match adds[rng.random_range(0..adds.len())] {
                DocRef::Base(d) => snap.base().content(d).unwrap(),
                DocRef::Overlay(d) => snap.overlay_index().unwrap().content(d).unwrap(),
            };
            cut_literals(&mut rng, content, &format!("A{step}-{j}"), &mut qs);
        }
        compare(step, &inc, &fresh, m, &qs);
        gone_total += check_generation(step, &inc_dir, &fresh_dir, m, &mut rng, &cache).1;
    }
    assert!(gone_total > 0, "no step hid a base doc behind tombstones");
}

/// A ref that loses hundreds of files: what no longer stands on it, and the
/// places that are left, are those of a rebuild.
#[test]
fn a_ref_that_loses_hundreds_of_files() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("r.git");
    // Contents repeat: some stand only at paths that go, some at others too.
    let files: Vec<(String, String)> = (0..900)
        .map(|i| {
            (
                // `d-x/` comes before `d/`, though `d` comes before `d-x`.
                format!("{}/e{}/f{i}", ["d", "d-x", "d.y"][i % 3], i % 7),
                format!("text {}\n", i % 450),
            )
        })
        .collect();
    let commit = |keep: &dyn Fn(usize) -> bool| {
        let v: Vec<(&str, &[u8])> = files
            .iter()
            .enumerate()
            .filter(|(i, _)| keep(*i))
            .map(|(_, (p, c))| (p.as_str(), c.as_bytes()))
            .collect();
        tree_commit(&repo, "refs/heads/x", &v)
    };
    let all = commit(&|_| true);
    let less = commit(&|i| i >= 400 && i % 5 != 0);
    let manifest = |main: &(String, String)| {
        let mut m = fixtures::build(&dir.path().join("fixtures")).unwrap();
        m.repos.push(repo_entry(
            "synth/one",
            &repo,
            vec![
                ref_at("refs/heads/main", main),
                ref_at("refs/heads/old", &all),
            ],
        ));
        m.sort();
        m
    };
    let (inc_dir, fresh_dir) = (dir.path().join("inc"), dir.path().join("fresh"));
    std::fs::create_dir_all(&inc_dir).unwrap();
    std::fs::create_dir_all(&fresh_dir).unwrap();
    let mut inc = SpikeEngine::legacy_d2();
    inc.index(&manifest(&all), &inc_dir).unwrap();
    let m = manifest(&less);
    let stats = inc.update(&m, &inc_dir).unwrap();
    assert_eq!(stats.extra["incremental"], true);
    let mut fresh = SpikeEngine::legacy_d2();
    fresh.index(&m, &fresh_dir).unwrap();
    let mut rng = ChaCha8Rng::seed_from_u64(5);
    let (_, gone) = check_generation(1, &inc_dir, &fresh_dir, &m, &mut rng, &SegmentCache::new());
    assert!(gone > 0);
}
