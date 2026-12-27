//! How many places a search holds. One file can have very many
//! places on every ref; an answer holds those it shows, whatever the
//! repository holds and whoever may see it.
//!
//! Counted with a global allocator (exact, unlike RSS), as places: heap
//! bytes over the smallest a held place can take. This binary holds only
//! this test.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::RefSetVisibility;
use serde_json::{Value, json};

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/raw_repo.rs"]
mod raw_repo;
use raw_repo::Repo;

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator; only counts bytes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Entries of each directory, and levels of them: a file has
/// `WIDE^DEEP` places on every ref.
const WIDE: usize = 32;
const DEEP: u32 = 3;
const REFS: usize = 8;
/// The least a held place takes: a ref and a path id.
const PLACE_BYTES: usize = 8;

fn manifest(g: &Repo) -> Manifest {
    let mut tree = g.file("f.txt", "needle in a file\n");
    for _ in 0..DEEP {
        let list: String = (0..WIDE)
            .map(|i| format!("040000 tree {tree}\td{i:02}\n"))
            .collect();
        tree = g.piped(&["mktree"], list.as_bytes());
    }
    let refs = (0..REFS)
        .map(|n| RefEntry {
            name: format!("refs/heads/b{n}"),
            commit: g.commit(&tree, &[], raw_repo::PLAIN, "c\n", n),
            root_tree: tree.clone(),
        })
        .collect();
    let m = Manifest {
        format_version: 1,
        tier: "t".into(),
        repos: vec![RepoEntry {
            repo_id: "h/r".into(),
            host: "h".into(),
            clone_url: "https://h.invalid/r.git".into(),
            mirror_path: g.git_dir.clone(),
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/b0".into(),
            refs,
        }],
    };
    m.validate().unwrap();
    m
}

#[test]
fn a_search_holds_the_places_it_shows() {
    let g = Repo::new();
    let m = manifest(&g);
    let dir = g.dir.path().join("idx");
    std::fs::create_dir_all(&dir).unwrap();
    SpikeEngine::legacy_d2().index(&m, &dir).unwrap();
    let snap = Arc::new(SpikeSnapshot::open(&m, &dir, 1).unwrap());
    let one: &[&str] = &["h/r@refs/heads/b0"];
    let rules = [("all", &["h/*"][..]), ("one", one)];
    let vis = Arc::new(RefSetVisibility::from_rules(rules, ManualClock::fixed().now()).unwrap());
    let graph = corpus::build_graph(&m, &g.dir.path().join("g.db"));
    let core = |arm: Arm| {
        let db = (arm == Arm::Full).then(|| DepsDb::open(&graph).unwrap());
        Core::with_config(
            Arc::new(StaticSource::new(snap.clone())),
            vis.clone(),
            Arc::new(ManualClock::fixed()),
            CoreConfig {
                budgets: Budgets {
                    // An exhaustive answer is held up to this.
                    held_bytes: 64 << 10,
                    ..Budgets::default().without_wall_time()
                },
                toolset: Toolset::new(arm, db).unwrap(),
                ..Default::default()
            },
        )
    };
    let (plain, sets) = (core(Arm::Default), core(Arm::Full));
    let places = WIDE.pow(DEEP);
    let held = |tool: &str, who: &str, args: &Value| {
        let core = if tool == "search_sets" { &sets } else { &plain };
        let before = CURRENT.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let out = tools::call(core, &Principal::user(who), tool, args, CancelToken::new())
            .unwrap_or_else(|e| panic!("{tool}: {}", e.to_json()));
        let bytes = PEAK.load(Ordering::Relaxed) - before;
        (bytes / PLACE_BYTES, out.structured)
    };

    let q = |more: Value| {
        let mut a = json!({"query": "needle", "refs": ["refs/**"]});
        a.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        a
    };
    let everywhere = json!({"terms": {"A": {"query": "needle"}}, "expr": "A", "refs": ["refs/**"]});
    let snippet = json!({"target": {"snippet": "needle"}, "k": 5});
    let calls = [
        ("search_code", q(json!({"k": 5}))),
        ("search_code", q(json!({"k": 5, "order": "rank"}))),
        ("search_code", q(json!({"k": 5, "per_repo_limit": 3}))),
        ("search_code", q(json!({"k": null, "mode": "files"}))),
        ("search_code", q(json!({"mode": "repo_counts"}))),
        ("search_sets", everywhere),
        ("where_else", snippet),
    ];
    // What is read once and kept (a mapped file's tables) is not counted.
    for (tool, a) in &calls {
        held(tool, "all", a);
    }
    for (tool, a) in &calls {
        let (all, _) = held(tool, "all", a);
        let (one, out) = held(tool, "one", a);
        eprintln!("{tool} {a}: {all} places held for {REFS} refs, {one} for one");
        let most = places * REFS / 2;
        assert!(all < most, "{tool} {a}: {all} of {}", places * REFS);
        // The other refs are there, hidden: they take nothing.
        assert!(one < places * 2, "{tool} {a}: {one} of {places}");
        assert!(!out.to_string().contains("refs/heads/b1"), "{out}");
    }

    // And the counts are of every place.
    let (_, out) = held("search_code", "all", &calls[4].1);
    let rows = out["results"].as_array().unwrap();
    assert_eq!(rows.len(), REFS, "{out}");
    assert!(
        rows.iter().all(|r| r["file_count"] == json!(places)),
        "{out}"
    );
    assert_eq!(out["complete"], json!(true), "{out}");
}
