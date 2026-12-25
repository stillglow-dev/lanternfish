//! Ranked order, phases R1 and R2: A ± one private occurrence (ranking
//! design §7.3, §7.4), with the profile forced to `strict`, and the
//! order-insensitive form with it forced to `open`.
//!
//! Two indexes differ only in content the target cannot see: in **A+**
//! a hidden branch of a visible repo and a hidden repo hold many strong
//! matches (filename hits, whole-word, case-exact, source paths, a
//! vendored copy, a default branch), and a hidden repo sorts first so
//! every id is renumbered; in **A−** the hidden refs hold nothing that
//! matches. In A+ the hidden refs also hold **hidden occurrences of
//! visible blobs** (§7.3): byte-identical copies of the target's own
//! files at better paths (a source path on the hidden branch, the default
//! branch of a hidden repo, a shallow path) and at a vendored path, so a
//! per-document or per-occurrence signal read outside the caller's refs
//! would change the target's scores; the test checks through the trace
//! hook that such a shared document is really verified. For every request of a battery, under several budgets, the
//! target's ranked answer must be byte identical on both (snapshot tokens
//! aside): rows, order, `category`, caps, `complete`, `exact_topk`, the
//! budget stop and its `skipped[]`. Then the **order-insensitive form**:
//! the multiset of documents the engine verifies (the `trace` hook) is
//! the same on both, and its **budgeted form**: under a budget that stops
//! the run, the verified prefix is identical too. The battery also
//! follows each answer's `cursor` (lane `search-cursor`) for up to three
//! next pages on both sides, which must be identical as well.
//!
//! Every side is built with nav, so R2's definition term (both profiles)
//! is live: A+ holds the target's definition-bearing blobs on hidden refs
//! too. The strict differentials run on two pairs: both sides built in one
//! pass, and an A+ built first from its hidden repos alone and then updated
//! to every ref (so those blobs' documents and nav records come from the
//! build that saw only hidden refs) against the one-pass A−. A positive
//! control checks that the term really adds `w_def` to a visible group.

#[path = "support/corpus.rs"]
mod corpus;

use std::collections::BTreeMap;
use std::sync::Arc;

use corpus::{RepoSpec, make_corpus, restrict};
use lanternfish_core::Engine;
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig, RunOpts, SearchOutcome};
use lanternfish_server::principal::Principal;
use lanternfish_server::rank::{Profile, ProfileSetting, RankConfig, RankOpts};
use lanternfish_server::search_code::{SearchCodeArgs, compile};
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::visibility::RefSetVisibility;
use serde_json::{Value, json};

const TARGET: &[&str] = &["v/app@refs/heads/main", "v/lib"];

// The target's own blobs that A+ also holds on hidden refs.
const SRC_CLIENT: &str = "func NewClient() {}\nclient := NewClient()\n";
const VENDORED_CLIENT: &str = "func NewClient() {}\n";
const TEST_CLIENT: &str = "TestClient(client)\n";
const DOC_CLIENT: &str = "The client.\n";
/// On a visible non-default branch; A+ also holds it on a hidden default
/// branch.
const DEV_CLIENT: &str = "client.Dial()\n";

fn visible_specs() -> Vec<RepoSpec> {
    let f = |p: &'static str, c: &str| (p, c.to_string());
    vec![
        (
            "v/app",
            "main",
            vec![
                (
                    "main",
                    vec![
                        f("src/client.go", SRC_CLIENT),
                        f("vendor/x/client.go", VENDORED_CLIENT),
                        f("client_test.go", TEST_CLIENT),
                        f("docs/client.md", DOC_CLIENT),
                        f("build/gen.go", "// Code generated. DO NOT EDIT.\nclient\n"),
                    ],
                ),
                // The hidden branch: replaced per variant below.
                ("secret", vec![]),
            ],
        ),
        (
            "v/lib",
            "main",
            vec![
                (
                    "main",
                    vec![
                        f(
                            "lib/client/pool.rs",
                            "pub struct Client;\nlet clients = 2;\n",
                        ),
                        f("README.md", "client library\n"),
                    ],
                ),
                ("dev", vec![f("lib/dial.rs", DEV_CLIENT)]),
            ],
        ),
    ]
}

fn variant(strong: bool) -> Vec<RepoSpec> {
    let f = |p: &'static str, c: &str| (p, c.to_string());
    let body = |s: &str| {
        if strong {
            s.to_string()
        } else {
            "nothing to see\n".to_string()
        }
    };
    let mut specs = visible_specs();
    // Hidden occurrences of visible blobs: the vendored blob at a source
    // path, the source blob at a vendored path (on a non-default branch).
    specs[0].2[1].1 = vec![
        f("client.go", &body("client client Client\nclient\n")),
        f("src/client.go", &body(VENDORED_CLIENT)),
        f("lib/client.go", &body("client\n")),
        f("vendor/client/client.go", &body("client\n")),
        f("vendor/x/client.go", &body(SRC_CLIENT)),
    ];
    // A hidden repo that sorts first (renumbers every id) and one last;
    // both hold copies of visible blobs on their default branch.
    specs.insert(
        0,
        (
            "a/hidden",
            "main",
            vec![(
                "main",
                vec![
                    f("client.go", &body("client\nclient\n")),
                    f("lib.go", &body(SRC_CLIENT)),
                    f("client.md", &body(DOC_CLIENT)),
                    f("dial.rs", &body(DEV_CLIENT)),
                ],
            )],
        ),
    );
    specs.push((
        "z/hidden",
        "main",
        vec![(
            "main",
            (0..20)
                .map(|i| {
                    (
                        ["c1.go", "c2.go", "c3.go", "c4.go", "c5.go"][i % 5],
                        body(&"client ".repeat(i + 1)),
                    )
                })
                .chain([("t.go", body(TEST_CLIENT))])
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        )],
    ));
    specs
}

struct Side {
    _dir: tempfile::TempDir,
    snap: Arc<dyn IndexSnapshot>,
}

/// A side built with nav (R2's definition term reads the nav records of
/// the visible document; ranking design §3.2), in one pass.
fn side(strong: bool) -> Side {
    build_side(strong, false)
}

/// The hidden repos' refs (a manifest keeps a repo's default branch, so
/// `v/app`'s hidden branch comes with the update).
fn hidden_only(repo: &str, _: &str) -> bool {
    repo.ends_with("/hidden")
}

/// A side built with nav; with `staged`, first from the hidden repos alone
/// and then updated to every ref, so each visible blob A+ also holds in a
/// hidden repo (`SRC_CLIENT`, `DEV_CLIENT`, ...) was first seen there: its
/// document and nav record sit in the segment the hidden ref brought, not
/// in the one the target's refs added.
fn build_side(strong: bool, staged: bool) -> Side {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = make_corpus(dir.path(), "rankleak", variant(strong));
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    let nb = NavBuild::in_process();
    let scheme = nb.scheme();
    let mut e = SpikeEngine::legacy_d2().with_nav(nb);
    let generation = if staged {
        e.index(&restrict(&m, hidden_only), &idx).unwrap();
        let stats = e.update(&m, &idx).unwrap();
        // An overlay on the hidden repos' base, not a rebuild.
        assert_ne!(
            stats.extra.get("incremental"),
            Some(&serde_json::json!(false))
        );
        2
    } else {
        e.index(&m, &idx).unwrap();
        1
    };
    let snap = SpikeSnapshot::open(&m, &idx, generation)
        .unwrap()
        .with_nav(scheme)
        .unwrap();
    assert!(snap.nav_available());
    Side {
        _dir: dir,
        snap: Arc::new(snap),
    }
}

/// The A+/A− pairs the strict differentials run on: both built in one
/// pass, and A+ built in two (hidden refs first) against A− in one.
fn pairs() -> Vec<(&'static str, Side, Side)> {
    vec![
        ("one pass", side(true), side(false)),
        ("hidden first", build_side(true, true), side(false)),
    ]
}

fn core(s: &Side, budgets: Budgets) -> Core {
    core_as(s, budgets, ProfileSetting::Strict)
}

fn core_as(s: &Side, budgets: Budgets, profile: ProfileSetting) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    let vis =
        RefSetVisibility::from_rules([("target", TARGET), ("alice", &["*/*"][..])], clock.now())
            .unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(s.snap.clone())),
        Arc::new(vis),
        clock,
        CoreConfig {
            budgets: budgets.without_wall_time(),
            rank: RankConfig {
                profile,
                open_note: (profile == ProfileSetting::Open).then(|| "test".to_string()),
                ..RankConfig::default()
            },
            ..Default::default()
        },
    )
}

fn battery() -> Vec<Value> {
    let mut out = Vec::new();
    for q in [
        json!({"query": "client"}),
        json!({"query": "Client", "case_sensitive": true}),
        json!({"query": "client", "refs": ["refs/**"]}),
        json!({"query": "client", "refs": ["refs/**"], "k": 1}),
        json!({"query": "client", "refs": ["refs/**"], "k": 2, "per_repo_limit": 1}),
        json!({"query": "client", "refs": ["refs/**"], "k": null}),
        json!({"query": "client", "refs": ["refs/**"], "mode": "files", "k": 3}),
        json!({"query": "cl.ent", "regex": true, "refs": ["refs/**"], "k": 2}),
        json!({"query": "client or pool", "syntax": "zoekt", "refs": ["refs/**"]}),
        json!({"query": "client", "scope": {"repos": ["v/app"]}, "refs": ["refs/**"]}),
        json!({"query": "client", "scope": {"path": "**/*.go"}, "refs": ["refs/**"], "k": 1}),
        json!({"query": "e", "refs": ["refs/**"], "k": 2}),
    ] {
        let mut q = q;
        q["order"] = json!("rank");
        out.push(q);
    }
    out
}

fn budgets() -> [Budgets; 3] {
    [
        Budgets::default(),
        Budgets {
            verify_bytes_interactive: 60,
            verify_bytes_batch: 90,
            ..Budgets::default()
        },
        Budgets {
            verify_bytes_interactive: 150,
            verify_bytes_batch: 150,
            response_bytes: 700,
            ..Budgets::default()
        },
    ]
}

fn answer(core: &Core, who: &str, args: &Value) -> Value {
    paged_answer(core, who, args).0
}

/// [`answer`], and the next page's cursor (lane `search-cursor`), which is
/// taken out of the answer: cursors are random tokens.
fn paged_answer(core: &Core, who: &str, args: &Value) -> (Value, Option<String>) {
    let mut v = match tools::call(
        core,
        &Principal::user(who),
        "search_code",
        args,
        CancelToken::new(),
    ) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json()}),
    };
    // The token names the generation; the two indexes differ in it.
    let mut cursor = None;
    if let Some(o) = v["ok"].as_object_mut() {
        o.remove("snapshot");
        cursor = o
            .remove("cursor")
            .and_then(|c| c.as_str().map(String::from));
    }
    if let Some(t) = v["text"].as_str() {
        v["text"] = json!(
            t.lines()
                .filter(|l| !l.contains("lfs1.") && !l.contains("lfc1."))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    (v, cursor)
}

#[test]
fn ranked_answers_ignore_a_private_occurrence() {
    for (world, plus, minus) in pairs() {
        ranked_answers_ignore_a_private_occurrence_on(world, &plus, &minus);
    }
}

fn ranked_answers_ignore_a_private_occurrence_on(world: &str, plus: &Side, minus: &Side) {
    let mut budget_stops = 0;
    let mut rows = 0;
    let mut next_pages = 0;
    // Budget-stopped answers the cap cut (P5§23.7): `also` and a cursor,
    // the same on both sides.
    let mut budget_caps = 0;
    // Forced `strict` (§7.3), and `auto` for this target, who has
    // something hidden on both sides and so resolves to `strict` on both.
    for (bi, (b, setting)) in budgets()
        .into_iter()
        .flat_map(|b| [(b, ProfileSetting::Strict), (b, ProfileSetting::Auto)])
        .enumerate()
    {
        let a = core_as(plus, b, setting);
        let r = core_as(minus, b, setting);
        for q in battery() {
            // Someone who sees everything asks first (shared caches).
            answer(&a, "alice", &q);
            let (va, mut ca) = paged_answer(&a, "target", &q);
            let (vr, mut cr) = paged_answer(&r, "target", &q);
            assert_eq!(va, vr, "{world} budgets#{bi} {q}");
            assert_eq!(ca.is_some(), cr.is_some(), "{world} budgets#{bi} {q}");
            let ca_was = ca.is_some();
            // The next pages (lane `search-cursor`): each the same on both
            // sides, up to three.
            for _ in 0..3 {
                let (Some(x), Some(y)) = (ca.take(), cr.take()) else {
                    break;
                };
                let (pa, na) = paged_answer(&a, "target", &with_cursor(&q, &x));
                let (pr, nr) = paged_answer(&r, "target", &with_cursor(&q, &y));
                assert_eq!(pa, pr, "budgets#{bi} next page of {q}");
                assert_eq!(na.is_some(), nr.is_some(), "budgets#{bi} {q}");
                for row in pa["ok"]["results"].as_array().into_iter().flatten() {
                    let repo = row["repo"].as_str().unwrap();
                    let rf = row["ref"].as_str().unwrap();
                    assert!(
                        repo == "v/lib" || (repo == "v/app" && rf == "refs/heads/main"),
                        "a hidden row on a next page: {row}"
                    );
                }
                next_pages += 1;
                (ca, cr) = (na, nr);
            }
            assert_eq!(va["ok"]["rank"]["profile"], json!("strict"), "{va}");
            budget_stops += usize::from(va["ok"]["truncation_reason"]["kind"] == "budget");
            budget_caps += usize::from(
                va["ok"]["truncation_reason"]["kind"] == "budget"
                    && va["ok"]["truncation_reason"]["also"] == json!(["cap"])
                    && ca_was,
            );
            rows += va["ok"]["results"].as_array().map_or(0, Vec::len);
            for row in va["ok"]["results"].as_array().into_iter().flatten() {
                let repo = row["repo"].as_str().unwrap();
                let rf = row["ref"].as_str().unwrap();
                assert!(
                    repo == "v/lib" || (repo == "v/app" && rf == "refs/heads/main"),
                    "a hidden row: {row}"
                );
            }
        }
        // The private content is really there for someone who can see it.
        let alice = answer(
            &a,
            "alice",
            &json!({"query": "client", "order": "rank",
            "refs": ["refs/**"], "k": 1}),
        );
        if bi < 2 {
            // Alice's best match is a hidden one: the strong private
            // content really is in A+ (so the equality above means
            // something).
            let top = &alice["ok"]["results"][0];
            assert!(
                top["repo"] != "v/lib"
                    && !(top["repo"] == "v/app" && top["ref"] == "refs/heads/main"),
                "{alice}"
            );
        }
    }
    assert!(budget_stops > 0, "{world}: no budget stop was exercised");
    assert!(rows > 20, "{world}: {rows}");
    assert!(next_pages > 10, "{world}: {next_pages}");
    assert!(budget_caps > 0, "{world}: no budget answer cut by the cap");
}

/// The evaluation variants (ranking design §7.8): every score variant,
/// with the profile forced to `strict` by the request, under `profile =
/// "auto"` (so the force is what makes it `strict`) and with the key on.
/// Byte identical on A+ and A− for the target, rows and order included,
/// first pages and next pages; the rank block names the variant. A forced
/// `open` is refused to the target identically on both sides, and served
/// to someone who sees everything.
#[test]
fn evaluation_variants_ignore_a_private_occurrence() {
    use lanternfish_server::rank::ScoreVariant;
    // Every score variant with `strict` forced, and its forced `open`.
    let evals: Vec<(Value, Value)> = ScoreVariant::ALL
        .into_iter()
        .map(|v| {
            let name = serde_json::to_value(v).unwrap();
            let eval = if v == ScoreVariant::Full {
                json!({"profile": "strict"})
            } else {
                json!({"score": name, "profile": "strict"})
            };
            (eval, json!({"score": name, "profile": "open"}))
        })
        .collect();
    for (world, plus, minus) in pairs() {
        evaluation_variants_ignore_a_private_occurrence_on(world, &plus, &minus, &evals);
    }
}

/// R36: the whole `r1` table (`rank_eval.weights`), alone and with BM25
/// alone over it, with `strict` forced and under `auto` (which gives the
/// target `strict`); A ± one private occurrence byte-identical, first and
/// next pages, under the three budgets, budget answers the cap cut
/// included; the forced `open` refused to the target identically.
#[test]
fn the_r1_variant_ignores_a_private_occurrence() {
    let mut evals = Vec::new();
    for sel in [
        json!({"weights": "r1"}),
        json!({"weights": "r1", "score": "bm25"}),
    ] {
        let mut strict = sel.clone();
        strict["profile"] = json!("strict");
        let mut open = sel.clone();
        open["profile"] = json!("open");
        evals.push((strict, open.clone()));
        evals.push((sel, open));
    }
    for (world, plus, minus) in pairs() {
        evaluation_variants_ignore_a_private_occurrence_on(world, &plus, &minus, &evals);
    }
}

/// R38: the pinned current table (`rank_eval: {"weights": "r2"}`), alone
/// and with BM25 alone over it, with `strict` forced and under `auto`
/// (which gives the target `strict`); A ± one private occurrence
/// byte-identical, first and next pages, under the three budgets, budget
/// answers the cap cut included; the forced `open` refused to the target
/// identically.
#[test]
fn the_pinned_r2_table_ignores_a_private_occurrence() {
    let mut evals = Vec::new();
    for sel in [
        json!({"weights": "r2"}),
        json!({"weights": "r2", "score": "bm25"}),
    ] {
        let mut strict = sel.clone();
        strict["profile"] = json!("strict");
        let mut open = sel.clone();
        open["profile"] = json!("open");
        evals.push((strict, open.clone()));
        evals.push((sel, open));
    }
    for (world, plus, minus) in pairs() {
        evaluation_variants_ignore_a_private_occurrence_on(world, &plus, &minus, &evals);
    }
}

/// A ± one private occurrence for each `(eval, forced open)` of `evals`:
/// `eval` (which must give the target `strict`) byte-identical on both
/// sides with its pages; the forced `open` refused to the target the same
/// on both sides and served to alice.
fn evaluation_variants_ignore_a_private_occurrence_on(
    world: &str,
    plus: &Side,
    minus: &Side,
    evals: &[(Value, Value)],
) {
    let eval_core = |s: &Side, b: Budgets| {
        let clock = Arc::new(ManualClock::fixed());
        let vis = RefSetVisibility::from_rules(
            [("target", TARGET), ("alice", &["*/*"][..])],
            clock.now(),
        )
        .unwrap();
        Core::with_config(
            Arc::new(StaticSource::new(s.snap.clone())),
            Arc::new(vis),
            clock,
            CoreConfig {
                budgets: b.without_wall_time(),
                rank: RankConfig {
                    eval_variants: true,
                    ..RankConfig::default()
                },
                ..Default::default()
            },
        )
    };
    let mut budget_stops = 0;
    let mut budget_caps = 0;
    let mut rows = 0;
    for (bi, b) in budgets().into_iter().enumerate() {
        let a = eval_core(plus, b);
        let r = eval_core(minus, b);
        for (eval, open) in evals {
            let version = eval.get("weights").and_then(Value::as_str).unwrap_or("r2");
            for q in battery() {
                let mut q = q;
                q["rank_eval"] = eval.clone();
                answer(&a, "alice", &q);
                let (va, mut ca) = paged_answer(&a, "target", &q);
                let (vr, mut cr) = paged_answer(&r, "target", &q);
                assert_eq!(va, vr, "{world} budgets#{bi} {q}");
                assert_eq!(va["ok"]["rank"]["profile"], json!("strict"), "{va}");
                assert_eq!(va["ok"]["rank"]["version"], json!(version), "{va}");
                assert_eq!(va["ok"]["rank"]["eval"], *eval, "{va}");
                assert_eq!(ca.is_some(), cr.is_some(), "{world} budgets#{bi} {q}");
                budget_caps += usize::from(
                    va["ok"]["truncation_reason"]["also"] == json!(["cap"]) && ca.is_some(),
                );
                for _ in 0..2 {
                    let (Some(x), Some(y)) = (ca.take(), cr.take()) else {
                        break;
                    };
                    let (pa, na) = paged_answer(&a, "target", &with_cursor(&q, &x));
                    let (pr, nr) = paged_answer(&r, "target", &with_cursor(&q, &y));
                    assert_eq!(pa, pr, "budgets#{bi} next page of {q}");
                    assert_eq!(na.is_some(), nr.is_some(), "budgets#{bi} {q}");
                    (ca, cr) = (na, nr);
                }
                budget_stops += usize::from(va["ok"]["truncation_reason"]["kind"] == "budget");
                for row in va["ok"]["results"].as_array().into_iter().flatten() {
                    rows += 1;
                    let repo = row["repo"].as_str().unwrap();
                    let rf = row["ref"].as_str().unwrap();
                    assert!(
                        repo == "v/lib" || (repo == "v/app" && rf == "refs/heads/main"),
                        "a hidden row: {row}"
                    );
                }
            }
            // A forced `open`: refused to the target, the same on both
            // sides; served to alice, who sees every live ref.
            let mut q = json!({"query": "client", "order": "rank", "refs": ["refs/**"]});
            q["rank_eval"] = open.clone();
            let (va, _) = paged_answer(&a, "target", &q);
            let (vr, _) = paged_answer(&r, "target", &q);
            assert_eq!(va, vr, "{q}");
            assert_eq!(
                va["err"]["error"]["code"],
                json!("invalid_argument"),
                "{va}"
            );
            let (al, _) = paged_answer(&a, "alice", &q);
            assert_eq!(al["ok"]["rank"]["profile"], json!("open"), "{al}");
        }
    }
    assert!(budget_stops > 0, "{world}: no budget stop was exercised");
    assert!(budget_caps > 0, "{world}: no budget answer cut by the cap");
    assert!(rows > 100, "{world}: {rows}");
}

fn with_cursor(q: &Value, cursor: &str) -> Value {
    let mut x = q.clone();
    x["cursor"] = json!(cursor);
    x
}

/// The ranked run `ctx.run` makes for `who`, with the trace hook on.
fn ranked_run(core: &Core, who: &str, args: &Value, profile: Profile) -> SearchOutcome {
    ranked_run_with(core, who, args, RankOpts::new(profile))
}

/// [`ranked_run`] with `rank`'s table and profile.
fn ranked_run_with(core: &Core, who: &str, args: &Value, rank: RankOpts) -> SearchOutcome {
    let args: SearchCodeArgs = serde_json::from_value(args.clone()).unwrap();
    let c = compile(&args).unwrap();
    let ctx = core.begin(&Principal::user(who), None).unwrap();
    let scope = ctx
        .scope_where(
            args.scope.as_ref().and_then(|s| s.repos.as_deref()),
            args.refs.as_deref(),
            &|r| c.program.repo_may_pass(r),
        )
        .unwrap();
    ctx.run(
        &c.program,
        &scope,
        &RunOpts {
            k: c.k,
            class: c.class,
            line_text: true,
            shown: None,
            cancel: CancelToken::new(),
            per_repo_limit: c.per_repo_limit,
            post: None,
            rank: Some(RankOpts {
                trace: true,
                ..rank
            }),
        },
    )
    .unwrap()
}

/// The documents `ctx.run` verifies for `who`, in order, with its
/// truncation.
fn verified(
    core: &Core,
    who: &str,
    args: &Value,
    profile: Profile,
) -> (Vec<String>, Option<String>) {
    let o = ranked_run(core, who, args, profile);
    (o.verified, o.truncation.map(|t| format!("{t:?}")))
}

/// Every group of the target's ranked answer with its internal score, by
/// name (ids differ between the sides).
fn scored(s: &Side, core: &Core, args: &Value, profile: Profile) -> Vec<(String, String, u64)> {
    scored_with(s, core, args, RankOpts::new(profile))
}

/// [`scored`] with `rank`'s table and profile.
fn scored_with(s: &Side, core: &Core, args: &Value, rank: RankOpts) -> Vec<(String, String, u64)> {
    let o = ranked_run_with(core, "target", args, rank);
    let mut out: Vec<_> = o
        .groups
        .iter()
        .map(|g| {
            let r = &s.snap.refs()[g.rf.id() as usize];
            let repo = &s.snap.repos()[r.repo as usize].id;
            (format!("{repo}@{}", r.name), g.path.clone(), g.score)
        })
        .collect();
    out.sort();
    out
}

/// Per group, not only per answer: every score the target's groups get
/// is the same on A+ and A−, so a hidden occurrence of a visible blob
/// (A+) moves no score even where it would not change the order.
///
/// The definition term (R2, both profiles) reads the nav record of the
/// visible document; A+ holds the target's definition-bearing blobs
/// (`SRC_CLIENT`, `pub struct Client`) on hidden refs too, and in the
/// "hidden first" world their documents and records come from the build
/// that saw only the hidden refs. Positive control: on both sides some
/// group's score includes `w_def` (the score with the full table minus
/// the score with `w_def` zeroed is `w_def`), among them the target's
/// `src/client.go` (`func NewClient`), so the equality covers the term.
#[test]
fn ranked_scores_ignore_hidden_occurrences() {
    let full = RankOpts::new(Profile::Strict);
    assert!(full.weights.w_def > 0);
    let no_def = RankOpts::with_weights(
        lanternfish_server::rank::Weights {
            w_def: 0,
            ..full.weights
        },
        Profile::Strict,
    );
    for (world, plus, minus) in pairs() {
        let (a, r) = (
            core(&plus, Budgets::default()),
            core(&minus, Budgets::default()),
        );
        let mut groups = 0;
        for mut q in battery() {
            q["k"] = Value::Null;
            q.as_object_mut().unwrap().remove("per_repo_limit");
            let sa = scored(&plus, &a, &q, Profile::Strict);
            assert_eq!(sa, scored(&minus, &r, &q, Profile::Strict), "{world} {q}");
            groups += sa.len();
        }
        assert!(groups > 20, "{world}: {groups}");
        let q = json!({"query": "Client", "case_sensitive": true, "order": "rank",
            "refs": ["refs/**"], "k": null});
        for (s, c) in [(&plus, &a), (&minus, &r)] {
            let with = scored_with(s, c, &q, full);
            let without = scored_with(s, c, &q, no_def);
            let defs: Vec<_> = with
                .iter()
                .zip(&without)
                .filter(|(x, y)| {
                    assert_eq!((&x.0, &x.1), (&y.0, &y.1));
                    x.2 - y.2 == full.weights.w_def
                })
                .map(|(x, _)| (x.0.clone(), x.1.clone()))
                .collect();
            assert!(
                defs.contains(&(
                    "v/app@refs/heads/main".to_string(),
                    "src/client.go".to_string()
                )),
                "{world}: {defs:?}"
            );
        }
    }
}

#[test]
fn ranked_verification_is_a_function_of_the_visible_view() {
    let plus = side(true);
    let minus = side(false);
    let mut stopped = 0;
    for b in budgets() {
        let a = core(&plus, b);
        let r = core(&minus, b);
        for q in battery() {
            let (mut va, ta) = verified(&a, "target", &q, Profile::Strict);
            let (mut vr, tr) = verified(&r, "target", &q, Profile::Strict);
            // §7.4 through R1 to R3: phase A verifies in canonical order in
            // both profiles, so an `open` run verifies exactly what a
            // `strict` run does, on A+ and on A−.
            for side in [&a, &r] {
                assert_eq!(
                    verified(side, "target", &q, Profile::Open),
                    verified(side, "target", &q, Profile::Strict),
                    "{q}"
                );
            }
            // Budgeted form: the same prefix in the same order, cut at
            // the same place.
            assert_eq!(va, vr, "{q}");
            assert_eq!(ta, tr, "{q}");
            stopped += usize::from(ta.as_deref().is_some_and(|t| t.contains("Budget")));
            // Order-insensitive form.
            va.sort();
            vr.sort();
            assert_eq!(va, vr, "{q}");
        }
    }
    assert!(stopped > 0, "no budgeted run");
}

/// The documents the target verifies that also have an occurrence on a
/// hidden ref (found through alice, who sees every ref).
fn shared_with_hidden(core: &Core) -> Vec<String> {
    let q = json!({"query": "client", "refs": ["refs/**"], "k": null, "order": "rank"});
    let (target, _) = verified(core, "target", &q, Profile::Strict);
    let mut hidden = Vec::new();
    for q in [
        json!({"query": "client", "scope": {"repos": ["a/hidden", "z/hidden"]},
            "k": null, "order": "rank"}),
        json!({"query": "client", "scope": {"repos": ["v/app"]},
            "refs": ["refs/heads/secret"], "k": null, "order": "rank"}),
    ] {
        hidden.extend(verified(core, "alice", &q, Profile::Strict).0);
    }
    let mut shared: Vec<String> = target.into_iter().filter(|d| hidden.contains(d)).collect();
    shared.sort();
    shared.dedup();
    shared
}

/// The A+ corpus really holds hidden occurrences of documents the target
/// verifies (§7.3's form), so the equalities above cover a signal that
/// would read an occurrence outside the caller's refs; A− holds none.
#[test]
fn a_plus_holds_hidden_occurrences_of_visible_blobs() {
    for (world, plus, minus) in pairs() {
        let shared = shared_with_hidden(&core(&plus, Budgets::default()));
        // The source, vendored, test, doc and dev-branch blobs of the target.
        assert!(shared.len() >= 5, "{world}: {shared:?}");
        assert_eq!(
            shared_with_hidden(&core(&minus, Budgets::default())),
            Vec::<String>::new(),
            "{world}"
        );
    }
}

/// §7.4's order-insensitive comparison with the profile forced to `open`
/// (the opt-in): A+ against A−, exhaustive and budgeted. Rows are sorted
/// canonically; order and `exact_topk` are not compared. Through R1 to R3
/// (phase A verifies in canonical order in both profiles, §4.2) the
/// budget entries of `skipped[]` and `complete` are compared too.
///
/// With `per_repo_limit`, which N groups of a repo survive is an order
/// question ("which visible results fill the top k or a page", D50 item
/// 2), so there the row set is not compared: everything else is (the
/// number of rows, `repo_cap` and `budget` entries, `complete`), and
/// every row must equal the same group of the uncapped answer.
///
/// R2's `open` terms read what A+ hides: hidden copies of the target's
/// blobs change their duplicate counts, and the hidden content changes N,
/// `avgdl` and each atom's `df`. So this is not vacuous: the target's
/// internal `open` scores must differ between A+ and A− for some query
/// (the positive control below), while the compared fields stay equal.
#[test]
fn opted_in_answers_are_order_insensitive_equal() {
    let plus = side(true);
    let minus = side(false);
    let strip = |mut v: Value| {
        if let Some(rows) = v["ok"]["results"].as_array_mut() {
            rows.sort_by_key(|r| {
                (
                    r["repo"].as_str().unwrap().to_string(),
                    r["ref"].as_str().unwrap().to_string(),
                    r["path"].as_str().unwrap().to_string(),
                )
            });
        }
        if let Some(o) = v["ok"].as_object_mut() {
            o.remove("exact_topk");
        }
        v.as_object_mut().unwrap().remove("text");
        v
    };
    let mut moved = 0;
    for b in budgets() {
        let a = core_as(&plus, b, ProfileSetting::Open);
        let r = core_as(&minus, b, ProfileSetting::Open);
        for mut q in battery() {
            q["k"] = Value::Null;
            let va = answer(&a, "target", &q);
            assert_eq!(va["ok"]["rank"]["profile"], json!("open"), "{va}");
            assert_eq!(va["ok"]["rank"]["version"], json!("r2"), "{va}");
            let vr = answer(&r, "target", &q);
            if q.get("per_repo_limit").is_none() {
                assert_eq!(strip(va), strip(vr), "{q}");
            } else {
                // Each row is the group of the uncapped, unbudgeted answer
                // (names, matched lines, `match_count`).
                let mut uncapped = q.clone();
                uncapped.as_object_mut().unwrap().remove("per_repo_limit");
                let id = |r: &Value| {
                    (
                        r["repo"].clone(),
                        r["ref"].clone(),
                        r["path"].clone(),
                        r["match_count"].clone(),
                        r["lines"].clone(),
                    )
                };
                for (v, s) in [(&va, &plus), (&vr, &minus)] {
                    let all = answer(
                        &core_as(s, Budgets::default(), ProfileSetting::Open),
                        "target",
                        &uncapped,
                    );
                    let rows: Vec<_> = all["ok"]["results"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(id)
                        .collect();
                    for row in v["ok"]["results"].as_array().unwrap() {
                        assert!(rows.contains(&id(row)), "{q}: {row} is not an uncapped row");
                    }
                }
                // Rows per repo: with `k: null` each repo keeps
                // min(N, its verified groups), and phase A verifies in
                // canonical order under both profiles, so the counts are
                // order-free; which N survive is not (D50).
                let count = |mut v: Value| {
                    let mut per_repo: BTreeMap<String, u64> = BTreeMap::new();
                    for r in v["ok"]["results"].as_array().into_iter().flatten() {
                        *per_repo
                            .entry(r["repo"].as_str().unwrap().to_string())
                            .or_default() += 1;
                    }
                    v["ok"]["results"] = json!(per_repo);
                    strip(v)
                };
                assert_eq!(count(va), count(vr), "{q}");
            }
            q.as_object_mut().unwrap().remove("per_repo_limit");
            moved += usize::from(
                scored(&plus, &a, &q, Profile::Open) != scored(&minus, &r, &q, Profile::Open),
            );
        }
    }
    assert!(moved > 0, "no open score moved with hidden content");
}

/// Under the opt-in, a budget-stopped answer the cap cuts (P5§23.7) pages
/// through the rows phase A found, and phase A verifies in canonical order
/// under both profiles: the rows of all its pages, as a set, and the
/// stop are the same on A+ and A− (which rows fill each page follows the
/// order, D50 item 2, D53 item 9).
#[test]
fn opted_in_budget_pages_cover_the_same_rows() {
    let plus = side(true);
    let minus = side(false);
    let b = budgets()[2];
    let all_pages = |c: &Core, q: &Value| {
        let (mut v, mut cur) = paged_answer(c, "target", q);
        let skipped = v["ok"]["skipped"].clone();
        let mut names = Vec::new();
        let mut paged = false;
        for _ in 0..50 {
            for r in v["ok"]["results"].as_array().into_iter().flatten() {
                names.push(format!("{} {} {}", r["repo"], r["ref"], r["path"]));
            }
            let Some(c2) = cur.take() else { break };
            paged = true;
            (v, cur) = paged_answer(c, "target", &with_cursor(q, &c2));
            assert_eq!(v["ok"]["skipped"], skipped, "{v}");
        }
        names.sort();
        (names, skipped, paged)
    };
    let mut paged = 0;
    let a = core_as(&plus, b, ProfileSetting::Open);
    let r = core_as(&minus, b, ProfileSetting::Open);
    for q in battery() {
        if q.get("per_repo_limit").is_some() {
            continue;
        }
        let (na, sa, pa) = all_pages(&a, &q);
        let (nr, sr, _) = all_pages(&r, &q);
        assert_eq!(na, nr, "{q}");
        assert_eq!(sa, sr, "{q}");
        paged += usize::from(pa);
    }
    assert!(paged > 0, "no answer paged");
}
