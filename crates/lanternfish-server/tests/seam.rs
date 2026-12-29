//! The index seam and the request core over the real spike index built from
//! the synthetic git fixtures:
//!
//! - **Golden parity** under `AllVisible`: every golden query's exhaustive
//!   answer through the core equals the golden truth and `Index::search`;
//!   top-k answers are sound, with `k_limit` exactly when more matched.
//! - **Restricted-corpus oracle** (design §10.2 item 1, first cut): a
//!   restricted principal's answers on the full index A are identical to
//!   the answers on an index R built from only their visible refs, under
//!   `AllVisible`: hits in order with text, `complete`, truncation,
//!   skips, errors and the view generation.
//! - Visibility edge cases (invisible default branch, shadowed short names).
//! - Leases over a swappable source: a private-only publish leaves bob's
//!   token unchanged and moves his pin; a revocation applies inside a lease.

#[path = "support/cached.rs"]
mod cached;
#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use lanternfish_core::fixtures;
use lanternfish_core::{Engine, HitSet, Manifest, Query, QueryClass, SearchOpts};
use lanternfish_index::SpikeEngine;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, Ctx, SearchOutcome};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{
    IndexSnapshot, SnapshotSource, SpikeSnapshot, StaticSource, SwappableSource,
};
use lanternfish_server::visibility::{
    AllVisible, PermSource, RefSetVisibility, Visibility, VisibleView,
};

struct Built {
    manifest: Manifest,
    snap: Arc<dyn IndexSnapshot>,
    engine: SpikeEngine,
}

struct Fixture {
    _dir: tempfile::TempDir,
    full: Built,
    /// Bob's visible refs only.
    bob: Built,
    /// Carol's visible refs only.
    carol: Built,
}

const BOB: &[&str] = &[
    "fixtures/*",
    "!fixtures/alpha-fork",
    "!fixtures/alpha@refs/heads/feature-x",
];
const CAROL: &[&str] = &["fixtures/alpha@refs/heads/main"];
/// Sees a non-default branch only (design §3.3 "invisible default").
const DAVE: &[&str] = &["fixtures/alpha@refs/heads/release-1.0"];

fn bob_sees(repo: &str, rf: &str) -> bool {
    repo.starts_with("fixtures/")
        && repo != "fixtures/alpha-fork"
        && !(repo == "fixtures/alpha" && rf == "refs/heads/feature-x")
}

fn carol_sees(repo: &str, rf: &str) -> bool {
    repo == "fixtures/alpha" && rf == "refs/heads/main"
}

fn restrict(m: &Manifest, keep: fn(&str, &str) -> bool) -> Manifest {
    let mut r = m.clone();
    for repo in &mut r.repos {
        let id = repo.repo_id.clone();
        repo.refs.retain(|rf| keep(&id, &rf.name));
    }
    r.repos.retain(|repo| !repo.refs.is_empty());
    for repo in &r.repos {
        assert!(
            repo.refs.iter().any(|rf| rf.name == repo.default_branch),
            "{}: restriction must keep the default branch",
            repo.repo_id
        );
    }
    r.validate().unwrap();
    r
}

fn build(m: &Manifest, dir: &Path, generation: u64) -> Built {
    std::fs::create_dir_all(dir).unwrap();
    let mut engine = SpikeEngine::legacy_d2();
    engine.index(m, dir).unwrap();
    let snap = SpikeSnapshot::open(m, dir, generation).unwrap();
    Built {
        manifest: m.clone(),
        snap: Arc::new(snap),
        engine,
    }
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = cached::fixtures();
        assert!(m.repo("fixtures/alpha-fork").is_some());
        assert!(
            m.repo("fixtures/alpha")
                .unwrap()
                .refs
                .iter()
                .any(|r| r.name == "refs/heads/feature-x")
        );
        let full = build(&m, &dir.path().join("idx-full"), 1);
        let bob = build(&restrict(&m, bob_sees), &dir.path().join("idx-bob"), 2);
        let carol = build(&restrict(&m, carol_sees), &dir.path().join("idx-carol"), 3);
        Fixture {
            _dir: dir,
            full,
            bob,
            carol,
        }
    })
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::fixed())
}

fn ref_sets(c: &dyn Clock) -> Arc<dyn Visibility> {
    Arc::new(
        RefSetVisibility::from_rules([("bob", BOB), ("carol", CAROL), ("dave", DAVE)], c.now())
            .unwrap(),
    )
}

fn core_over(snap: &Arc<dyn IndexSnapshot>, vis: Arc<dyn Visibility>, c: Arc<ManualClock>) -> Core {
    Core::new(Arc::new(StaticSource::new(snap.clone())), vis, c)
}

fn all_visible(snap: &Arc<dyn IndexSnapshot>) -> Core {
    let c = clock();
    let v = Arc::new(AllVisible::new(c.now()));
    core_over(snap, v, c)
}

fn q(pattern: &str, regex: bool, cs: bool) -> Query {
    Query {
        id: "t".into(),
        class: QueryClass::C1,
        pattern: pattern.into(),
        is_regex: regex,
        case_sensitive: cs,
        filters: Default::default(),
        k: None,
    }
}

/// The battery: every golden query, plus tokens chosen for the restricted
/// cases (fork-only and feature-only content, shared blobs, broad terms).
fn battery() -> Vec<Query> {
    let mut v: Vec<Query> = fixtures::golden()
        .unwrap()
        .into_iter()
        .map(|c| c.query)
        .collect();
    for (p, re, cs) in [
        ("retries", false, false),
        ("feature", false, false),
        ("release", false, false),
        ("func", false, true),
        ("e", false, false),
        ("[a-z]+", true, false),
        ("package", false, true),
        ("Handler", false, true),
        ("main", false, false),
    ] {
        v.push(q(p, re, cs));
    }
    v
}

/// A comparable rendering of a search answer: every field, names only.
fn render(ctx: &Ctx, o: &SearchOutcome) -> String {
    let hits: Vec<String> = o
        .groups
        .iter()
        .map(|g| {
            let (repo, rf) = ctx.ref_name(&g.rf);
            format!(
                "{repo}@{rf}:{} [{}] {:?}",
                g.path,
                ctx.indexed_commit(&g.rf),
                g.lines
            )
        })
        .collect();
    format!(
        "complete={} trunc={:?} skipped={} hits={hits:#?}",
        o.complete,
        o.truncation,
        serde_json::to_string(&o.skipped).unwrap()
    )
}

fn err_json(e: lanternfish_server::error::ToolError) -> String {
    serde_json::to_string(&e.to_json()).unwrap()
}

// ------------------------------------------------------------------ golden

#[test]
fn golden_parity_all_visible() {
    let f = fixture();
    let core = all_visible(&f.full.snap);
    let p = Principal::user("alice");
    for case in fixtures::golden().unwrap() {
        let query = &case.query;
        let truth = case.expected_set();
        let ctx = core.begin(&p, None).unwrap();
        let scope = ctx.all_refs_scope(query.filters.repo.as_deref());
        let got = ctx.search(query, &scope, None).unwrap();
        assert!(got.complete, "{}", query.id);
        let got_set: HitSet = ctx.hits(&got).into_iter().collect();
        let diff = HitSet::diff(&truth, &got_set);
        assert!(diff.is_exact(), "{}: {diff:?}", query.id);
        // And the index's own exhaustive answer.
        let r = f
            .full
            .engine
            .search(query, &SearchOpts::exhaustive())
            .unwrap();
        let idx: HitSet = r.hits.into_iter().collect();
        assert!(HitSet::diff(&idx, &got_set).is_exact(), "{}", query.id);
        // Canonical order.
        let keys: Vec<_> = got
            .groups
            .iter()
            .map(|g| {
                let (repo, rf) = ctx.ref_name(&g.rf);
                (repo.to_string(), rf.to_string(), g.path.clone())
            })
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted, "{}: not in canonical order", query.id);

        let n_groups = truth.groups().len();
        let mut ks: BTreeSet<usize> = [1, 2, 3].into_iter().collect();
        if let Some(k) = query.k {
            ks.insert(k);
        }
        for k in ks {
            let top = ctx.search(query, &scope, Some(k)).unwrap();
            let set: HitSet = ctx.hits(&top).into_iter().collect();
            let check = HitSet::check_topk(&truth, &set, k);
            assert!(check.is_sound(), "{} k={k}: {check:?}", query.id);
            assert_eq!(top.complete, n_groups <= k, "{} k={k}", query.id);
            // Exactly the first k groups in canonical order.
            assert_eq!(
                top.groups[..],
                got.groups[..k.min(n_groups)],
                "{} k={k}",
                query.id
            );
        }
    }
}

// ------------------------------------------------------------------ oracle

fn oracle(name: &str, rules: &str, restricted: &Built) {
    let f = fixture();
    let ca = clock();
    let a = core_over(&f.full.snap, ref_sets(ca.as_ref()), ca.clone());
    let r = all_visible(&restricted.snap);
    let p = Principal::user(rules);
    let pa = &p;
    let pr = Principal::user("anyone");
    let ctx_a = a.begin(pa, None).unwrap();
    let ctx_r = r.begin(&pr, None).unwrap();
    assert_eq!(ctx_a.generation(), ctx_r.generation(), "{name}: generation");
    let names = |c: &Ctx| -> Vec<String> {
        c.visible_repos()
            .iter()
            .flat_map(|repo| {
                c.visible_refs(repo)
                    .into_iter()
                    .map(|h| {
                        let (r, n) = c.ref_name(&h);
                        format!("{r}@{n}={}", c.indexed_commit(&h))
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    assert_eq!(names(&ctx_a), names(&ctx_r), "{name}: visible refs");
    assert_eq!(
        restricted.manifest.ref_count(),
        names(&ctx_r).len(),
        "{name}: R is exactly the visible refs"
    );

    let repo_args: Vec<Option<Vec<String>>> = vec![
        None,
        Some(vec!["fixtures/alpha".into()]),
        Some(vec!["fixtures/alpha-fork".into()]),
        Some(vec!["fixtures/does-not-exist".into()]),
        Some(vec!["fixtures/alpha".into(), "fixtures/alpha-fork".into()]),
        Some(vec![]),
    ];
    for query in battery() {
        for repos in &repo_args {
            let repos = repos.as_deref();
            for (scope_a, scope_r, label) in [
                (
                    ctx_a.all_refs_scope(repos),
                    ctx_r.all_refs_scope(repos),
                    "all",
                ),
                (
                    ctx_a.default_scope(repos),
                    ctx_r.default_scope(repos),
                    "default",
                ),
            ] {
                for k in [None, Some(1), Some(2), Some(3), Some(7)] {
                    let oa = ctx_a.search(&query, &scope_a, k);
                    let or = ctx_r.search(&query, &scope_r, k);
                    let (ra, rr) = match (oa, or) {
                        (Ok(oa), Ok(or)) => (render(&ctx_a, &oa), render(&ctx_r, &or)),
                        (Err(ea), Err(er)) => (err_json(ea), err_json(er)),
                        (a, b) => panic!("{name} {}: {a:?} vs {b:?}", query.id),
                    };
                    assert_eq!(
                        ra, rr,
                        "{name}: query {} {:?} repos={repos:?} scope={label} k={k:?}",
                        query.id, query.pattern
                    );
                }
            }
        }
    }

    // Uniform resolution errors: invisible == nonexistent, on A and on R.
    for arg in [
        "fixtures/alpha-fork",
        "fixtures/nope",
        "alpha-fork",
        "fixtures/alpha",
        "fixtures/edge",
        "x/alpha",
    ] {
        let ea = ctx_a
            .resolve_repo(arg)
            .map(|r| ctx_a.repo_name(&r).to_string());
        let er = ctx_r
            .resolve_repo(arg)
            .map(|r| ctx_r.repo_name(&r).to_string());
        assert_eq!(
            ea.map_err(err_json),
            er.map_err(err_json),
            "{name}: resolve_repo {arg:?}"
        );
    }
    if let (Ok(ra), Ok(rr)) = (
        ctx_a.resolve_repo("fixtures/alpha"),
        ctx_r.resolve_repo("fixtures/alpha"),
    ) {
        for arg in [
            "HEAD",
            "main",
            "feature-x",
            "refs/heads/feature-x",
            "heads/feature-x",
            "release-1.0",
            "v1.0",
            "v0.9",
            "tags/v1.0",
            "no-such-branch",
            "refs/tags/no-such-tag",
        ] {
            let ea = ctx_a
                .resolve_ref(&ra, arg)
                .map(|h| ctx_a.ref_name(&h).1.to_string());
            let er = ctx_r
                .resolve_ref(&rr, arg)
                .map(|h| ctx_r.ref_name(&h).1.to_string());
            assert_eq!(
                ea.map_err(err_json),
                er.map_err(err_json),
                "{name}: resolve_ref {arg:?}"
            );
        }
    }
}

#[test]
fn restricted_oracle_bob() {
    oracle("bob", "bob", &fixture().bob);
}

#[test]
fn restricted_oracle_carol() {
    oracle("carol", "carol", &fixture().carol);
}

#[test]
fn invisible_and_nonexistent_refs_answer_alike() {
    let f = fixture();
    let c = clock();
    let a = core_over(&f.full.snap, ref_sets(c.as_ref()), c);
    let bob = a.begin(&Principal::user("bob"), None).unwrap();
    let alpha = bob.resolve_repo("fixtures/alpha").unwrap();
    // feature-x exists but is invisible to bob; zzz does not exist. The
    // errors differ only in the echoed argument.
    let e1 = err_json(bob.resolve_ref(&alpha, "feature-x").unwrap_err());
    let e2 = err_json(bob.resolve_ref(&alpha, "feature-y").unwrap_err());
    assert_eq!(
        e1.replace("feature-x", "ARG"),
        e2.replace("feature-y", "ARG")
    );
    assert!(!e1.contains("refs/heads/feature-x"), "{e1}");
    let e1 = err_json(bob.resolve_repo("fixtures/alpha-fork").unwrap_err());
    let e2 = err_json(bob.resolve_repo("fixtures/alpha-fosk").unwrap_err());
    assert_eq!(
        e1.replace("alpha-fork", "ARG"),
        e2.replace("alpha-fosk", "ARG")
    );
}

#[test]
fn invisible_default_branch_is_skipped_not_dropped() {
    let f = fixture();
    let c = clock();
    let a = core_over(&f.full.snap, ref_sets(c.as_ref()), c);
    let dave = a.begin(&Principal::user("dave"), None).unwrap();
    let alpha = dave.resolve_repo("fixtures/alpha").unwrap();
    assert!(dave.default_ref(&alpha).is_none());
    // HEAD and main resolve like a nonexistent ref.
    let head = err_json(dave.resolve_ref(&alpha, "HEAD").unwrap_err());
    let main = err_json(dave.resolve_ref(&alpha, "main").unwrap_err());
    let nope = err_json(dave.resolve_ref(&alpha, "nope").unwrap_err());
    assert_eq!(head.replace("HEAD", "ARG"), nope.replace("nope", "ARG"));
    assert_eq!(main.replace("main", "ARG"), nope.replace("nope", "ARG"));
    assert!(
        head.contains("refs/heads/release-1.0"),
        "hint lists visible refs: {head}"
    );
    let scope = dave.default_scope(None);
    assert!(scope.refs().is_empty());
    assert_eq!(
        serde_json::to_string(&scope.skipped).unwrap(),
        r#"[{"reason":"no_visible_default","scope":{"repo":"fixtures/alpha"},"suggested":{"param":"refs","hint":"pass refs: one of refs/heads/release-1.0"}}]"#
    );
    let o = dave
        .search(&q("healthHandler", false, true), &scope, None)
        .unwrap();
    assert!(o.groups.is_empty());
    assert_eq!(o.skipped, scope.skipped);
    // Searching the visible ref explicitly works.
    let all = dave.all_refs_scope(None);
    assert_eq!(all.refs().len(), 1);
}

#[test]
fn unknown_principal_sees_nothing() {
    let f = fixture();
    let c = clock();
    let a = core_over(&f.full.snap, ref_sets(c.as_ref()), c);
    let x = a.begin(&Principal::user("mallory"), None).unwrap();
    assert!(x.visible_repos().is_empty());
    let o = x
        .search(&q("e", false, false), &x.all_refs_scope(None), None)
        .unwrap();
    assert!(o.groups.is_empty() && o.complete);
}

#[test]
fn view_generation_ignores_invisible_state_but_tracks_the_default() {
    let f = fixture();
    let c = clock();
    let a = core_over(&f.full.snap, ref_sets(c.as_ref()), c.clone());
    let gen_of = |who: &str| {
        a.begin(&Principal::user(who), None)
            .unwrap()
            .generation()
            .to_string()
    };
    let (bob, carol, dave) = (gen_of("bob"), gen_of("carol"), gen_of("dave"));
    assert!(bob.starts_with("v1:") && bob.len() == 3 + 32);
    assert_ne!(bob, carol);
    assert_ne!(carol, dave);
    // Equal views, equal generations, across principals and indexes.
    let r = all_visible(&f.carol.snap);
    assert_eq!(
        carol,
        r.begin(&Principal::user("z"), None).unwrap().generation()
    );
    // The internal generation (1 vs 3) is not in it.
    assert_ne!(
        f.full.snap.internal_generation(),
        f.carol.snap.internal_generation()
    );
}

// ------------------------------------------------------------------ leases

#[test]
fn private_only_publish_keeps_bobs_token_and_moves_his_pin() {
    let f = fixture();
    let c = clock();
    let src = Arc::new(SwappableSource::new(f.full.snap.clone()));
    let core = Core::new(src.clone(), ref_sets(c.as_ref()), c.clone());
    let bob = Principal::user("bob");
    let carol = Principal::user("carol");
    let b1 = core.begin(&bob, None).unwrap();
    let c1 = core.begin(&carol, None).unwrap();
    // R_bob differs from the full index only in what bob cannot see.
    src.publish(f.bob.snap.clone());
    let b2 = core.begin(&bob, None).unwrap();
    assert_eq!(b1.snapshot_token(), b2.snapshot_token());
    assert_eq!(b1.generation(), b2.generation());
    // Carol's view is unchanged too (she sees only alpha@main).
    let c2 = core.begin(&carol, None).unwrap();
    assert_eq!(c1.snapshot_token(), c2.snapshot_token());
    // A principal who saw the removed refs gets a new view and token.
    let vis_all: Arc<dyn Visibility> =
        Arc::new(RefSetVisibility::from_rules([("alice", &["fixtures/*"][..])], c.now()).unwrap());
    let src2 = Arc::new(SwappableSource::new(f.full.snap.clone()));
    let core2 = Core::new(src2.clone(), vis_all, c.clone());
    let alice = Principal::user("alice");
    let a1 = core2.begin(&alice, None).unwrap();
    src2.publish(f.bob.snap.clone());
    let a2 = core2.begin(&alice, None).unwrap();
    assert_ne!(a1.generation(), a2.generation());
    assert_ne!(a1.snapshot_token(), a2.snapshot_token());
    // Alice's old token still pins the old snapshot.
    let pinned = core2.begin(&alice, Some(a1.snapshot_token())).unwrap();
    assert_eq!(pinned.generation(), a1.generation());
    let fork = pinned.resolve_repo("fixtures/alpha-fork");
    assert!(fork.is_ok(), "pinned reader still sees the old state");
    assert!(a2.resolve_repo("fixtures/alpha-fork").is_err());
}

#[test]
fn foreign_expired_and_garbage_tokens_answer_alike() {
    let f = fixture();
    let c = clock();
    let core = core_over(&f.full.snap, ref_sets(c.as_ref()), c.clone());
    let bob = Principal::user("bob");
    let carol = Principal::user("carol");
    let ct = core
        .begin(&carol, None)
        .unwrap()
        .snapshot_token()
        .to_string();
    let bt = core.begin(&bob, None).unwrap().snapshot_token().to_string();
    let want = err_json(core.begin(&bob, Some("garbage")).unwrap_err());
    assert_eq!(err_json(core.begin(&bob, Some(&ct)).unwrap_err()), want);
    assert_eq!(err_json(core.begin(&bob, Some("")).unwrap_err()), want);
    // Bob's own token works, then expires.
    assert!(core.begin(&bob, Some(&bt)).is_ok());
    c.advance(Duration::from_secs(31 * 60));
    assert_eq!(err_json(core.begin(&bob, Some(&bt)).unwrap_err()), want);
    assert!(want.contains("snapshot_expired"));
}

/// Visibility that can revoke one principal's access at runtime.
#[derive(Debug)]
struct Revocable {
    revoked: AtomicBool,
}

impl Visibility for Revocable {
    fn view(&self, _p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        let mut refs = roaring::RoaringBitmap::new();
        if !self.revoked.load(Ordering::SeqCst) {
            refs.insert_range(0..snap.refs().len() as u32);
        }
        Ok(VisibleView::new(
            refs,
            std::time::SystemTime::UNIX_EPOCH,
            PermSource::Static,
        ))
    }
}

#[test]
fn revocation_applies_inside_a_lease() {
    let f = fixture();
    let vis = Arc::new(Revocable {
        revoked: AtomicBool::new(false),
    });
    let core = Core::new(
        Arc::new(StaticSource::new(f.full.snap.clone())),
        vis.clone(),
        clock(),
    );
    let p = Principal::user("erin");
    let ctx = core.begin(&p, None).unwrap();
    let tok = ctx.snapshot_token().to_string();
    let query = q("healthHandler", false, true);
    assert!(
        !ctx.search(&query, &ctx.all_refs_scope(None), None)
            .unwrap()
            .groups
            .is_empty()
    );
    vis.revoked.store(true, Ordering::SeqCst);
    let pinned = core.begin(&p, Some(&tok)).unwrap();
    assert!(pinned.visible_repos().is_empty());
    let o = pinned
        .search(&query, &pinned.all_refs_scope(None), None)
        .unwrap();
    assert!(o.groups.is_empty());
}

#[test]
fn static_source_pins_its_generation_and_does_not_block_writers() {
    let f = fixture();
    let dir: PathBuf =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("server-lease-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let idx = dir.join("idx");
    let built = build(&f.carol.manifest, &idx, 1);
    drop(built);
    let src = StaticSource::open(Some(&f.carol.manifest), &idx).unwrap();
    let before = src.current();
    // The generation carries its manifest: no external one is needed.
    let again = StaticSource::open(None, &idx).unwrap();
    assert_eq!(again.current().refs(), before.refs());
    drop(again);
    // An update and a compaction run while it serves (no lifetime lease),
    // and GC leaves the pinned in-place base alone.
    let mut e = lanternfish_index::SpikeEngine::legacy_d2();
    lanternfish_core::Engine::update(&mut e, &f.full.manifest, &idx).unwrap();
    let s = e.compact(&f.full.manifest, &idx).unwrap();
    assert_eq!(s.extra["segments_pinned"], 1, "{:?}", s.extra);
    assert!(idx.join("lanternfish.idx").exists());
    assert!(!src.current().refs().is_empty());
    // A stale manifest is refused, never served.
    let e = StaticSource::open(Some(&f.carol.manifest), &idx).unwrap_err();
    assert!(format!("{e:#}").contains("not the one"), "{e:#}");
    drop(src);
    drop(before);
    // A legacy index (no CURRENT) is held under the directory's shared lease.
    let legacy = dir.join("legacy");
    drop(build(&f.carol.manifest, &legacy, 1));
    for f in ["CURRENT", "manifests"] {
        let p = legacy.join(f);
        if p.is_dir() {
            std::fs::remove_dir_all(&p).unwrap();
        } else {
            std::fs::remove_file(&p).unwrap();
        }
    }
    assert!(StaticSource::open(None, &legacy).is_err());
    let src = StaticSource::open(Some(&f.carol.manifest), &legacy).unwrap();
    assert!(lanternfish_core::Lease::exclusive(&legacy, "test-writer").is_err());
    drop(src);
    assert!(lanternfish_core::Lease::exclusive(&legacy, "test-writer").is_ok());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn query_errors_are_structured() {
    let f = fixture();
    let core = all_visible(&f.full.snap);
    let ctx = core.begin(&Principal::user("a"), None).unwrap();
    let scope = ctx.all_refs_scope(None);
    for (p, re) in [("", false), ("(?i)x", true), ("a*", true), ("a\nb", false)] {
        let e = ctx.search(&q(p, re, true), &scope, None).unwrap_err();
        assert_eq!(e.code.as_str(), "invalid_query", "{p:?}");
    }
    let e = ctx
        .search(&q("x", false, true), &scope, Some(0))
        .unwrap_err();
    assert_eq!(e.code.as_str(), "invalid_query");
}

// ------------------------------------------------- generation swaps (S11)

fn tool_call(core: &Core, who: &str, tool: &str, args: &serde_json::Value) -> String {
    use lanternfish_server::admission::CancelToken;
    use lanternfish_server::tools;
    match tools::call(core, &Principal::user(who), tool, args, CancelToken::new()) {
        Ok(o) => format!("{}\n{}", o.structured, o.text),
        Err(e) => format!("ERR {}", tools::error_text(&e)),
    }
}

fn swap_battery() -> Vec<(&'static str, serde_json::Value)> {
    use serde_json::json;
    let mut v = Vec::new();
    for q in ["healthHandler", "retries", "e", "FEATURE_X", "HttpClient"] {
        v.push((
            "search_code",
            json!({"query": q, "refs": ["refs/**"], "k": null}),
        ));
        v.push((
            "search_code",
            json!({"query": q, "mode": "repo_counts", "refs": ["refs/**"]}),
        ));
        v.push(("explain_query", json!({"query": q, "refs": ["refs/**"]})));
    }
    for repo in ["fixtures/alpha", "fixtures/alpha-fork", "fixtures/vendorer"] {
        v.push(("list_refs", json!({"repo": repo})));
        v.push(("list_tree", json!({"repo": repo, "depth": 3})));
        v.push((
            "read_file",
            json!({"repo": repo, "path": "src/http_client.go"}),
        ));
        v.push((
            "read_file",
            json!({"repo": repo, "ref": "feature-x", "path": "src/feature_x.go"}),
        ));
    }
    v.push(("glob", json!({"pattern": "**", "refs": ["refs/**"]})));
    v
}

fn with_snapshot(args: &serde_json::Value, tok: &str) -> serde_json::Value {
    let mut a = args.clone();
    a["snapshot"] = serde_json::json!(tok);
    a
}

/// A reader pinned to a generation answers byte for byte as before after
/// the source publishes another one, the source drops its `Arc`, and even
/// after the old index directory is deleted (every file is mapped at open,
/// §17.0). Both the in-flight `Ctx` and a later call with the token do.
#[test]
fn a_pinned_reader_survives_a_generation_swap() {
    let f = fixture();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let idx = dir.path().join("idx-swap");
    let old = build(&f.full.manifest, &idx, 7);
    let src = Arc::new(SwappableSource::new(old.snap.clone()));
    let c = clock();
    let alice_vis: Arc<dyn Visibility> =
        Arc::new(RefSetVisibility::from_rules([("alice", &["fixtures/*"][..])], c.now()).unwrap());
    let core = Core::new(src.clone(), alice_vis, c.clone());
    let alice = Principal::user("alice");
    let ctx = core.begin(&alice, None).unwrap();
    let tok = ctx.snapshot_token().to_string();
    let battery = swap_battery();
    let queries = battery_queries();
    let before: Vec<String> = battery
        .iter()
        .map(|(t, a)| tool_call(&core, "alice", t, &with_snapshot(a, &tok)))
        .collect();
    let ctx_before: Vec<String> = queries
        .iter()
        .map(|q| {
            render(
                &ctx,
                &ctx.search(q, &ctx.all_refs_scope(None), None).unwrap(),
            )
        })
        .collect();
    assert!(before.iter().any(|s| s.contains("alpha-fork")));

    // Publish a generation alice sees differently, drop every other
    // reference to the old one, and delete its files.
    src.publish(f.bob.snap.clone());
    let Built { snap, engine, .. } = old;
    drop((snap, engine));
    std::fs::remove_dir_all(&idx).unwrap();

    let now = core.begin(&alice, None).unwrap();
    assert_ne!(now.snapshot_token(), tok);
    assert_ne!(now.generation(), ctx.generation());
    let after: Vec<String> = battery
        .iter()
        .map(|(t, a)| tool_call(&core, "alice", t, &with_snapshot(a, &tok)))
        .collect();
    for ((b, a), (t, args)) in before.iter().zip(&after).zip(&battery) {
        assert_eq!(b, a, "{t} {args}: the pinned answer changed after the swap");
    }
    let ctx_after: Vec<String> = queries
        .iter()
        .map(|q| {
            render(
                &ctx,
                &ctx.search(q, &ctx.all_refs_scope(None), None).unwrap(),
            )
        })
        .collect();
    assert_eq!(ctx_before, ctx_after);
    // The unpinned answer did move: the fork is gone for everyone.
    let fresh = tool_call(
        &core,
        "alice",
        "list_refs",
        &serde_json::json!({"repo": "fixtures/alpha-fork"}),
    );
    assert!(fresh.contains("unknown_repo"), "{fresh}");
}

fn battery_queries() -> Vec<Query> {
    ["healthHandler", "retries", "e", "HttpClient"]
        .into_iter()
        .map(|p| q(p, false, false))
        .collect()
}

/// A cursor resolves to its lease's pinned generation across a publish,
/// re-derives the view (a revocation applies mid-pagination), and a
/// foreign principal's attempt answers like garbage.
#[test]
fn cursors_follow_their_lease_across_a_swap() {
    let f = fixture();
    let vis = Arc::new(Revocable {
        revoked: AtomicBool::new(false),
    });
    let src = Arc::new(SwappableSource::new(f.full.snap.clone()));
    let core = Core::new(src.clone(), vis.clone(), clock());
    let p = Principal::user("erin");
    let ctx = core.begin(&p, None).unwrap();
    let gen0 = ctx.generation().to_string();
    let digest = [7u8; 32];
    let cur = core
        .put_cursor(&p, &ctx, "compare_revisions", digest, "src/a.go".into())
        .unwrap();
    src.publish(f.carol.snap.clone());
    let (pinned, resume) = core
        .begin_cursor(&p, &cur, "compare_revisions", &digest, None)
        .unwrap();
    assert_eq!(resume, "src/a.go");
    assert_eq!(pinned.generation(), gen0);
    assert_eq!(pinned.snapshot_token(), ctx.snapshot_token());
    assert!(pinned.resolve_repo("fixtures/alpha-fork").is_ok());
    // With its own snapshot named: fine; with another: invalid_argument.
    assert!(
        core.begin_cursor(
            &p,
            &cur,
            "compare_revisions",
            &digest,
            Some(ctx.snapshot_token())
        )
        .is_ok()
    );
    let other = core.begin(&p, None).unwrap();
    assert_ne!(other.snapshot_token(), ctx.snapshot_token());
    let e = core
        .begin_cursor(
            &p,
            &cur,
            "compare_revisions",
            &digest,
            Some(other.snapshot_token()),
        )
        .unwrap_err();
    assert_eq!(e.code.as_str(), "invalid_argument");
    // Foreign and garbage cursors are the same error.
    let want = err_json(
        core.begin_cursor(&p, "garbage", "compare_revisions", &digest, None)
            .unwrap_err(),
    );
    assert!(want.contains("snapshot_expired"));
    let mallory = Principal::user("mallory");
    assert_eq!(
        err_json(
            core.begin_cursor(&mallory, &cur, "compare_revisions", &digest, None)
                .unwrap_err()
        ),
        want
    );
    // Revocation inside the lease applies to the cursor's next page.
    vis.revoked.store(true, Ordering::SeqCst);
    let (pinned, _) = core
        .begin_cursor(&p, &cur, "compare_revisions", &digest, None)
        .unwrap();
    assert!(pinned.visible_repos().is_empty());
    assert!(pinned.resolve_repo("fixtures/alpha").is_err());
}
