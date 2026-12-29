//! Ranked order's evaluation variants (docs/design/ranking.md §7.8):
//! `search_code`'s `rank_eval` argument, served only with `[serve.rank]
//! eval_variants = true`, on the default arm, to agent transports.
//!
//! - **Off, or anywhere else, it is an unknown argument:** the refusal is
//!   byte for byte the one any other unknown argument gets (its name
//!   aside), and its "expected one of" list never names it; with the key
//!   on, every evaluation arm, the web UI's transport and `explain_query`
//!   still refuse it that way. It is in no `tools/list` and no
//!   instructions text, on any arm, with the key on or off.
//! - **Each variant against hand-computed scores** on a small fixture: the
//!   internal integer score of every group (worked out in the comments
//!   below from design §3.2), and the order and `rank` block of the
//!   answer.
//! - **Forced profiles:** `strict` always; `open` only under `profile =
//!   "auto"` to a caller whose view is every live ref with no shortfall;
//!   refused for a restricted caller (identically whatever is hidden), for
//!   an unknown view, and for every caller under `profile = "strict"` or
//!   the `open` opt-in.
//! - **Defaults unchanged:** with the key on, a request without
//!   `rank_eval` answers byte for byte as with the key off; the cursor of
//!   a variant answer resumes only that variant.
//! - **The whole `r1` table** (`rank_eval.weights`, R36): `search_ranked1`'s
//!   table, alone or under every score variant, scores as computed by hand
//!   and identically in both profiles; the rank block names `r1`; its
//!   cursor resumes `r1` (and that variant) only. Its equality with the
//!   frozen arm itself is in `rank_exact.rs`.
//! - **The pinned current table** (`rank_eval.weights: "r2"`, R38): the
//!   current table named; the server must be able to name every table it
//!   has, the current one included; the answer is the unpinned one but for
//!   `rank.eval`, for both profiles and every forced profile and score
//!   variant; a pinned cursor and an unpinned one are not interchangeable.
//!   The differential on random worlds is in `rank_exact.rs`.
//!
//! The leak differential of every variant under forced `strict` is in
//! `rank_leak.rs`; the exactness of every variant against the reference
//! ranker is in `rank_exact.rs`.

#[path = "support/cached.rs"]
mod cached;

#[path = "support/corpus.rs"]
mod corpus;

use std::sync::Arc;
use std::time::SystemTime;

use corpus::make_corpus;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig, RunOpts};
use lanternfish_server::principal::Principal;
use lanternfish_server::rank::{
    EvalVariant, Profile, ProfileSetting, RankConfig, RankOpts, ScoreVariant, Weights,
};
use lanternfish_server::search_code::{SearchCodeArgs, compile};
use lanternfish_server::snapshot::{IndexSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{ARMS, Arm, Toolset};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility, VisibleView};
use serde_json::{Value, json};

struct Fx {
    snap: Arc<dyn IndexSnapshot>,
}

/// The fixture of `rank_surface.rs`: two repos, `main` the default branch
/// of both, `r/a` with a `dev` branch.
fn fx() -> &'static Fx {
    static FX: std::sync::OnceLock<Fx> = std::sync::OnceLock::new();
    FX.get_or_init(|| {
        let f = |p: &'static str, c: &str| (p, c.to_string());
        let m = cached::manifest("mirrors", |d| {
            make_corpus(
                d,
                "rankeval",
                vec![
                    (
                        "r/a",
                        "main",
                        vec![
                            ("dev", vec![f("src/handler.go", "func handler() {}\n")]),
                            (
                                "main",
                                vec![
                                    f("src/handler.go", "func handler() {}\nhandler()\n"),
                                    f("vendor/v/handler.go", "func handler() {}\n"),
                                    f("tests/handler_test.go", "handler()\n"),
                                    f("README.md", "the handler\n"),
                                ],
                            ),
                        ],
                    ),
                    (
                        "r/b",
                        "main",
                        vec![(
                            "main",
                            vec![
                                f("b.go", "handler := 1\n"),
                                f("docs/handler.md", "handler\n"),
                            ],
                        )],
                    ),
                ],
            )
        });
        let snap = cached::open(&m);
        Fx { snap }
    })
}

/// Every ref visible, but the implementation never says whether a view
/// is full: unknown, which fails closed (§5.3).
#[derive(Debug)]
struct Unknown(AllVisible);

impl Visibility for Unknown {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        self.0.view(p, snap)
    }
}

fn core_with(vis: Arc<dyn Visibility>, toolset: Toolset, rank: RankConfig) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        vis,
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            budgets: Budgets::default().without_wall_time(),
            toolset,
            rank,
            ..Default::default()
        },
    )
}

fn all() -> Arc<dyn Visibility> {
    Arc::new(AllVisible::new(SystemTime::UNIX_EPOCH))
}

/// `all` sees everything; `nodev` everything but `r/a`'s `dev`; `onlyb`
/// only `r/b` (two different hidden sets).
fn restricted() -> Arc<dyn Visibility> {
    let clock = ManualClock::fixed();
    Arc::new(
        RefSetVisibility::from_rules(
            [
                ("all", &["*/*"][..]),
                ("nodev", &["r/a@refs/heads/main", "r/b"][..]),
                ("onlyb", &["r/b"][..]),
            ],
            clock.now(),
        )
        .unwrap(),
    )
}

fn on() -> RankConfig {
    RankConfig {
        eval_variants: true,
        ..RankConfig::default()
    }
}

fn call_on(core: &Core, who: &str, tool: &str, args: &Value, ui: bool) -> Value {
    match tools::call_as(
        core,
        &Principal::user(who),
        tool,
        args,
        CancelToken::new(),
        ui,
    ) {
        Ok(o) => {
            let mut s = o.structured;
            // Snapshot tokens and cursors are random per lease.
            if let Some(m) = s.as_object_mut() {
                m.remove("snapshot");
                m.remove("cursor");
            }
            json!({"ok": s})
        }
        Err(e) => json!({"err": e.to_json()}),
    }
}

fn call(core: &Core, who: &str, args: &Value) -> Value {
    call_on(core, who, "search_code", args, false)
}

fn ranked(eval: Value) -> Value {
    json!({"query": "handler", "order": "rank", "refs": ["refs/**"], "rank_eval": eval})
}

fn rows(v: &Value) -> Vec<String> {
    v["ok"]["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| {
            format!(
                "{}@{}:{}",
                r["repo"].as_str().unwrap(),
                r["ref"].as_str().unwrap().trim_start_matches("refs/heads/"),
                r["path"].as_str().unwrap()
            )
        })
        .collect()
}

fn err_code(v: &Value) -> &str {
    v["err"]["error"]["code"].as_str().unwrap_or("none")
}

fn err_detail(v: &Value) -> String {
    v["err"]["error"]["detail"]
        .as_str()
        .unwrap_or_else(|| panic!("{v}"))
        .to_string()
}

// ------------------------------------------------- an unknown argument

/// The refusal of `rank_eval` equals the refusal of another unknown
/// argument with its name swapped, and does not list `rank_eval`.
fn assert_unknown(core: &Core, tool: &str, ui: bool, tag: &str) {
    // The value never matters: the whole `r1` table (R36) and the pinned
    // current table (R38) are refused the same way.
    for v in [
        json!({"score": "bm25"}),
        json!({"weights": "r1"}),
        json!({"weights": "r2"}),
    ] {
        assert_unknown_with(core, tool, ui, tag, v);
    }
}

fn assert_unknown_with(core: &Core, tool: &str, ui: bool, tag: &str, eval: Value) {
    let mut a = ranked(eval);
    let got = call_on(core, "all", tool, &a, ui);
    let v = a.as_object_mut().unwrap().remove("rank_eval").unwrap();
    a["zz_unknown"] = v;
    let other = call_on(core, "all", tool, &a, ui);
    assert_eq!(err_code(&got), "invalid_argument", "{tag}: {got}");
    let d = err_detail(&got);
    assert!(d.contains("unknown field `rank_eval`"), "{tag}: {d}");
    assert_eq!(
        d.replace("rank_eval", "zz_unknown"),
        err_detail(&other),
        "{tag}"
    );
    assert_eq!(
        got["err"]["error"]["hint"], other["err"]["error"]["hint"],
        "{tag}"
    );
    assert_eq!(
        d.matches("rank_eval").count(),
        1,
        "{tag}: the expected-field list names rank_eval: {d}"
    );
}

#[test]
fn rank_eval_is_an_unknown_argument_wherever_it_is_not_served() {
    // The key off (the default).
    let off = core_with(all(), Toolset::default(), RankConfig::default());
    assert_unknown(&off, "search_code", false, "off");
    // The key on: the web UI's transport and explain_query.
    let core = core_with(all(), Toolset::default(), on());
    assert_unknown(&core, "search_code", true, "ui");
    assert_unknown(&core, "explain_query", false, "explain_query");
    // The key on, every evaluation arm (`check_rank` refuses to start
    // them so; the dispatcher refuses the argument anyway). `lean` is not
    // one: it takes what the default arm takes.
    for arm in ARMS.iter().copied().filter(|a| !a.answers_as_default()) {
        let Ok(t) = Toolset::new(arm, None) else {
            continue;
        };
        assert!(t.check_rank(&on()).is_err(), "{arm}");
        let c = core_with(all(), t, on());
        // The `r1` table (R36) and the pinned `r2` (R38) are no more
        // served there than a score.
        for v in [
            json!({"score": "bm25"}),
            json!({"weights": "r1"}),
            json!({"weights": "r2"}),
        ] {
            let mut a = ranked(v.clone());
            // Frozen arms refuse `order` from an agent before parsing: ask
            // without it there (search_ranked1 ranks anyway).
            a.as_object_mut().unwrap().remove("order");
            let got = call(&c, "all", &a);
            assert_eq!(err_code(&got), "invalid_argument", "{arm} {v}: {got}");
            assert!(
                err_detail(&got).contains("unknown field `rank_eval`"),
                "{arm} {v}: {got}"
            );
        }
    }
}

#[test]
fn rank_eval_is_in_no_schema_and_no_instructions() {
    for arm in ARMS {
        let Ok(t) = Toolset::new(arm, None) else {
            continue;
        };
        let defs = serde_json::to_string(&t.definitions()).unwrap();
        assert!(!defs.contains("rank_eval"), "{arm}");
        assert!(!t.instructions().contains("rank_eval"), "{arm}");
    }
    let goldens = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden");
    for e in std::fs::read_dir(goldens).unwrap() {
        let p = e.unwrap().path();
        let s = std::fs::read_to_string(&p).unwrap_or_default();
        assert!(!s.contains("rank_eval"), "{}", p.display());
    }
}

// ------------------------------------------------- hand-computed scores

/// The internal scores of one ranked run, by row, for `who`.
fn scored(core: &Core, who: &str, args: &Value, rank: RankOpts) -> Vec<(String, u64)> {
    let a: SearchCodeArgs = serde_json::from_value(args.clone()).unwrap();
    let c = compile(&a).unwrap();
    let ctx = core.begin(&Principal::user(who), None).unwrap();
    let scope = ctx
        .scope_where(None, a.refs.as_deref(), &|r| c.program.repo_may_pass(r))
        .unwrap();
    let o = ctx
        .run(
            &c.program,
            &scope,
            &RunOpts {
                k: c.k,
                class: c.class,
                line_text: false,
                shown: None,
                cancel: CancelToken::new(),
                per_repo_limit: None,
                post: None,
                rank: Some(rank),
            },
        )
        .unwrap();
    o.groups
        .iter()
        .map(|g| {
            let (repo, rf) = ctx.ref_name(&g.rf);
            (
                format!("{repo}@{}:{}", rf.trim_start_matches("refs/heads/"), g.path),
                g.score,
            )
        })
        .collect()
}

// The groups of `handler` (case-sensitive literal) over every ref, and
// the terms of `r2` (design §3.2) under `strict`, each computed by hand.
// The fixture is built without nav, so the definition term is 0, and
// `r2` under `strict` is `r1` here:
//
// S(d): no doc is noise, 200 each.
// BM25 (idf 1, avgdl 200, K1 1228/1024, B 768/1024, integer steps):
//   dl 1, tf 1: ratio 1024/200 = 5; norm 256 + 768*5/1024 = 259;
//     den 1024 + 1228*259/1024 = 1334; tfn 1024*2252/1334 = 1728;
//     M 400*1728/2252 = 306.
//   dl 2, tf 2 (a@main:src/handler.go): ratio 10; norm 256 + 7 = 263;
//     den 2048 + 315 = 2363; tfn 2048*2252/2363 = 1951;
//     M 400*1951/2252 = 346.
// Whole word: every group (300). Case-exact: none (a case-sensitive
// pattern is no case-insensitive literal).
// Filename: `handler` in the basename: 250, except README.md and b.go (0;
//   no match elsewhere in the path).
// Category: source 300 (src/handler.go, b.go), test 150, docs 150
//   (README.md, docs/handler.md), vendored 0.
// Default branch: 100 on main, 0 on a@dev.
// Depth (50*(16-segs)/16): 1 segment 46, 2 segments 43, 3 segments 40.
//
//                              S   bm25 word file cat def depth  full
// a@main:src/handler.go       200  346  300  250 300 100  43   1539
// a@dev:src/handler.go        200  306  300  250 300   0  43   1399
// a@main:tests/handler_test.go 200 306  300  250 150 100  43   1349
// b@main:docs/handler.md      200  306  300  250 150 100  43   1349
// b@main:b.go                 200  306  300    0 300 100  46   1252
// a@main:vendor/v/handler.go  200  306  300  250   0 100  40   1196
// a@main:README.md            200  306  300    0 150 100  46   1102
//
// Each variant subtracts its term's column; BM25 alone keeps only the
// bm25 column. Ties fall to the canonical key (§3.4): repo, then ref,
// then path, bytewise (`README.md` < `src/` < `tests/` < `vendor/`).
// `no_duplicates` and `no_corpus_stats` read `open` inputs only: under
// `strict` they are the full table.
//
// Under `open` (R2), two inputs change ([`OPEN`] below):
// - corpus statistics: the live docs are the 6 distinct blobs (a@dev's
//   src/handler.go and a@main's vendor/v/handler.go are one blob), with
//   7 lines in all, so avgdl = 7/6 = 1 (rounded down). `handler` is in
//   all 6 (df = N), so idf is the floor ONE; one atom, so it cancels.
//   BM25 with avgdl 1:
//     dl 1, tf 1: ratio 1024; norm 256 + 768 = 1024; den 1024 + 1228 =
//       2252; tfn 1024*2252/2252 = 1024; M 400*1024/2252 = 181.
//     dl 2, tf 2: ratio 2048; norm 256 + 1536 = 1792;
//       den 2048 + 1228*1792/1024 = 2048 + 2149 = 4197;
//       tfn 2048*2252/4197 = 1098; M 400*1098/2252 = 195.
// - duplicates: every blob is in one repo (the shared blob sits twice in
//   r/a), so each group gets W_DUP/(1 + log2 1) = 100.
const A_SRC: &str = "r/a@main:src/handler.go";
const A_DEV: &str = "r/a@dev:src/handler.go";
const A_TEST: &str = "r/a@main:tests/handler_test.go";
const B_DOCS: &str = "r/b@main:docs/handler.md";
const B_GO: &str = "r/b@main:b.go";
const A_VEND: &str = "r/a@main:vendor/v/handler.go";
const A_README: &str = "r/a@main:README.md";

/// The hand-computed rows and scores of each variant, in rank order.
fn expected(v: ScoreVariant) -> Vec<(&'static str, u64)> {
    use ScoreVariant::*;
    match v {
        Full | NoDefinition | NoRecency | NoCase | NoDuplicates | NoCorpusStats => vec![
            (A_SRC, 1539),
            (A_DEV, 1399),
            (A_TEST, 1349),
            (B_DOCS, 1349),
            (B_GO, 1252),
            (A_VEND, 1196),
            (A_README, 1102),
        ],
        Bm25 => vec![
            (A_SRC, 346),
            (A_DEV, 306),
            (A_README, 306),
            (A_TEST, 306),
            (A_VEND, 306),
            (B_GO, 306),
            (B_DOCS, 306),
        ],
        NoIntrinsic => vec![
            (A_SRC, 1339),
            (A_DEV, 1199),
            (A_TEST, 1149),
            (B_DOCS, 1149),
            (B_GO, 1052),
            (A_VEND, 996),
            (A_README, 902),
        ],
        NoBm25 => vec![
            (A_SRC, 1193),
            (A_DEV, 1093),
            (A_TEST, 1043),
            (B_DOCS, 1043),
            (B_GO, 946),
            (A_VEND, 890),
            (A_README, 796),
        ],
        NoWord => vec![
            (A_SRC, 1239),
            (A_DEV, 1099),
            (A_TEST, 1049),
            (B_DOCS, 1049),
            (B_GO, 952),
            (A_VEND, 896),
            (A_README, 802),
        ],
        NoFilename => vec![
            (A_SRC, 1289),
            (B_GO, 1252),
            (A_DEV, 1149),
            (A_README, 1102),
            (A_TEST, 1099),
            (B_DOCS, 1099),
            (A_VEND, 946),
        ],
        NoCategory => vec![
            (A_SRC, 1239),
            (A_TEST, 1199),
            (B_DOCS, 1199),
            (A_VEND, 1196),
            (A_DEV, 1099),
            (A_README, 952),
            (B_GO, 952),
        ],
        NoDefaultBranch => vec![
            (A_SRC, 1439),
            (A_DEV, 1399),
            (A_TEST, 1249),
            (B_DOCS, 1249),
            (B_GO, 1152),
            (A_VEND, 1096),
            (A_README, 1002),
        ],
        NoDepth => vec![
            (A_SRC, 1496),
            (A_DEV, 1356),
            (A_TEST, 1306),
            (B_DOCS, 1306),
            (B_GO, 1206),
            (A_VEND, 1156),
            (A_README, 1056),
        ],
    }
}

/// The `open` columns of each row: (strict bm25, open bm25, the rest of
/// the full strict score per term: S, word, file, category, default
/// branch, depth), from the table above.
const OPEN: [(&str, u64, u64, [u64; 6]); 7] = [
    (A_SRC, 346, 195, [200, 300, 250, 300, 100, 43]),
    (A_DEV, 306, 181, [200, 300, 250, 300, 0, 43]),
    (A_TEST, 306, 181, [200, 300, 250, 150, 100, 43]),
    (B_DOCS, 306, 181, [200, 300, 250, 150, 100, 43]),
    (B_GO, 306, 181, [200, 300, 0, 300, 100, 46]),
    (A_VEND, 306, 181, [200, 300, 250, 0, 100, 40]),
    (A_README, 306, 181, [200, 300, 0, 150, 100, 46]),
];

/// The hand-computed rows and scores of each variant under `open`, in
/// rank order: each row's columns with the variant's term zeroed, summed,
/// then sorted by (score desc, name asc), which is the canonical key here.
fn expected_open(v: ScoreVariant) -> Vec<(&'static str, u64)> {
    use ScoreVariant::*;
    let mut rows: Vec<(&'static str, u64)> = OPEN
        .iter()
        .map(
            |&(k, bm_strict, bm_open, [s, word, file, cat, defref, depth])| {
                let bm = if v == NoCorpusStats {
                    bm_strict
                } else {
                    bm_open
                };
                let dup = 100;
                let score = match v {
                    Bm25 => bm,
                    NoIntrinsic => bm + word + file + cat + defref + depth + dup,
                    NoBm25 => s + word + file + cat + defref + depth + dup,
                    NoWord => s + bm + file + cat + defref + depth + dup,
                    NoFilename => s + bm + word + cat + defref + depth + dup,
                    NoCategory => s + bm + word + file + defref + depth + dup,
                    NoDefaultBranch => s + bm + word + file + cat + depth + dup,
                    NoDepth => s + bm + word + file + cat + defref + dup,
                    NoDuplicates => s + bm + word + file + cat + defref + depth,
                    Full | NoDefinition | NoRecency | NoCase | NoCorpusStats => {
                        s + bm + word + file + cat + defref + depth + dup
                    }
                };
                (k, score)
            },
        )
        .collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    rows
}

fn wire(v: ScoreVariant) -> String {
    serde_json::to_value(v)
        .unwrap()
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn every_variant_scores_as_computed_by_hand() {
    let core = core_with(all(), Toolset::default(), on());
    let q = json!({"query": "handler", "refs": ["refs/**"], "k": null});
    // The full table's open column, worked out by hand.
    assert_eq!(
        expected_open(ScoreVariant::Full),
        vec![
            (A_SRC, 1488),
            (A_DEV, 1374),
            (A_TEST, 1324),
            (B_DOCS, 1324),
            (B_GO, 1227),
            (A_VEND, 1171),
            (A_README, 1077),
        ]
    );
    for v in ScoreVariant::ALL {
        let want = expected(v);
        for profile in [Profile::Strict, Profile::Open] {
            let e = EvalVariant {
                score: v,
                profile: Some(profile),
                ..EvalVariant::default()
            };
            let got = scored(&core, "all", &q, RankOpts::with_eval(profile, e));
            let got: Vec<(&str, u64)> = got.iter().map(|(k, s)| (k.as_str(), *s)).collect();
            let want = match profile {
                Profile::Strict => want.clone(),
                Profile::Open => expected_open(v),
            };
            assert_eq!(got, want, "{v:?} under {profile:?}");
        }
        // Through the tool: the order, the rank block naming the variant,
        // an exact answer (phase A scores every match, §4.2).
        let (eval, block) = if v == ScoreVariant::Full {
            (json!({"profile": "strict"}), json!({"profile": "strict"}))
        } else {
            (
                json!({"score": wire(v), "profile": "strict"}),
                json!({"score": wire(v), "profile": "strict"}),
            )
        };
        let a = call(&core, "all", &ranked(eval));
        let names: Vec<String> = want.iter().map(|(k, _)| k.to_string()).collect();
        assert_eq!(rows(&a), names, "{v:?}");
        assert_eq!(
            a["ok"]["rank"],
            json!({"profile": "strict", "version": "r2", "eval": block}),
            "{v:?}"
        );
        assert_eq!(a["ok"]["exact_topk"], json!(true), "{v:?}");
        assert_eq!(a["ok"]["complete"], json!(true), "{v:?}");
        // The variant without a forced profile: `auto` resolves `open`
        // for a caller who sees everything.
        if v != ScoreVariant::Full {
            let a = call(&core, "all", &ranked(json!({"score": wire(v)})));
            let open: Vec<String> = expected_open(v)
                .iter()
                .map(|(k, _)| k.to_string())
                .collect();
            assert_eq!(rows(&a), open, "{v:?}");
            assert_eq!(
                a["ok"]["rank"],
                json!({"profile": "open", "version": "r2", "eval": {"score": wire(v)}}),
                "{v:?}"
            );
        }
    }
    // The full variant's table is r2's; recency (R3) is already 0, so its
    // ablation is r2 itself, and so is no_case on a case-sensitive query.
    let r2 = Weights::current();
    assert_eq!(r2.version, "r2");
    assert_eq!(ScoreVariant::Full.weights(r2), r2);
    assert_eq!(ScoreVariant::NoRecency.weights(r2), r2);
    assert_eq!(ScoreVariant::NoDefinition.weights(r2).w_def, 0);
    assert_eq!(ScoreVariant::NoDuplicates.weights(r2).w_dup, 0);
    assert!(!ScoreVariant::NoCorpusStats.weights(r2).open_corpus);
    assert!(ScoreVariant::Bm25.weights(r2).open_corpus);
    // Every ablation zeroes its term and nothing else.
    for v in ScoreVariant::ALL {
        let w = v.weights(r2);
        assert_eq!(w.version, "r2");
        assert_eq!(
            (w.k1, w.b, w.avgdl, w.dl_cap, w.depth_cap),
            (r2.k1, r2.b, r2.avgdl, r2.dl_cap, r2.depth_cap),
            "{v:?}"
        );
    }
}

#[test]
fn no_case_scores_as_computed_by_hand_on_a_case_insensitive_query() {
    // Case-insensitive `handler`: every span equals the pattern byte for
    // byte, so every group gets W_CASE = 100 more than the table above,
    // and no_case gives that table back exactly.
    let core = core_with(all(), Toolset::default(), on());
    let q = json!({"query": "handler", "case_sensitive": false, "refs": ["refs/**"], "k": null});
    let full = scored(&core, "all", &q, RankOpts::new(Profile::Strict));
    let want: Vec<(String, u64)> = expected(ScoreVariant::Full)
        .into_iter()
        .map(|(k, s)| (k.to_string(), s + 100))
        .collect();
    assert_eq!(full, want);
    let e = EvalVariant {
        score: ScoreVariant::NoCase,
        ..EvalVariant::default()
    };
    let no_case = scored(&core, "all", &q, RankOpts::with_eval(Profile::Strict, e));
    let want: Vec<(String, u64)> = expected(ScoreVariant::Full)
        .into_iter()
        .map(|(k, s)| (k.to_string(), s))
        .collect();
    assert_eq!(no_case, want);
}

// ------------------------------------------------------- forced profiles

#[test]
fn forced_profiles() {
    // `auto`, everything visible: forced open and forced strict served.
    let core = core_with(all(), Toolset::default(), on());
    for p in ["open", "strict"] {
        let a = call(&core, "all", &ranked(json!({"profile": p})));
        assert_eq!(a["ok"]["rank"]["profile"], json!(p), "{a}");
        assert_eq!(a["ok"]["rank"]["eval"], json!({"profile": p}), "{a}");
    }
    // `auto`, restricted callers: strict served; open refused, with the
    // same bytes whatever is hidden.
    let core = core_with(restricted(), Toolset::default(), on());
    let full = call(&core, "all", &ranked(json!({"profile": "open"})));
    assert_eq!(full["ok"]["rank"]["profile"], json!("open"), "{full}");
    let refusals: Vec<Value> = ["nodev", "onlyb"]
        .iter()
        .map(|who| {
            let s = call(&core, who, &ranked(json!({"profile": "strict"})));
            assert_eq!(s["ok"]["rank"]["profile"], json!("strict"), "{s}");
            call(
                &core,
                who,
                &ranked(json!({"profile": "open", "score": "bm25"})),
            )
        })
        .collect();
    assert_eq!(
        err_code(&refusals[0]),
        "invalid_argument",
        "{}",
        refusals[0]
    );
    assert!(err_detail(&refusals[0]).contains("nothing indexed is hidden"));
    assert_eq!(refusals[0], refusals[1]);
    // The bit is the one `rank.profile` already tells them under `auto`.
    for who in ["nodev", "onlyb"] {
        let a = call(&core, who, &ranked(json!({"score": "bm25"})));
        assert_eq!(a["ok"]["rank"]["profile"], json!("strict"), "{a}");
    }
    // An implementation that cannot judge the view: refused.
    let core = core_with(
        Arc::new(Unknown(AllVisible::new(SystemTime::UNIX_EPOCH))),
        Toolset::default(),
        on(),
    );
    let unknown = call(
        &core,
        "all",
        &ranked(json!({"profile": "open", "score": "bm25"})),
    );
    assert_eq!(refusals[0], unknown);
    // `profile = "strict"` and the `open` opt-in: forced open refused for
    // every caller, the full view included, with one text; forced strict
    // served.
    for setting in [ProfileSetting::Strict, ProfileSetting::Open] {
        let cfg = RankConfig {
            profile: setting,
            open_note: (setting == ProfileSetting::Open).then(|| "test".to_string()),
            ..on()
        };
        let core = core_with(restricted(), Toolset::default(), cfg);
        let mut seen = Vec::new();
        for who in ["all", "nodev", "onlyb"] {
            let v = call(&core, who, &ranked(json!({"profile": "open"})));
            assert_eq!(err_code(&v), "invalid_argument", "{setting:?} {who}: {v}");
            assert!(
                err_detail(&v).contains("profile = \"auto\""),
                "{setting:?} {who}: {v}"
            );
            seen.push(v);
            let s = call(&core, who, &ranked(json!({"profile": "strict"})));
            assert_eq!(s["ok"]["rank"]["profile"], json!("strict"), "{s}");
        }
        assert!(seen.windows(2).all(|w| w[0] == w[1]), "{setting:?}");
    }
}

// ----------------------------------------------------------- refusals

#[test]
fn rank_eval_refusals() {
    let core = core_with(all(), Toolset::default(), on());
    for (args, want) in [
        // Canonical order, explicit or by default.
        (
            json!({"query": "handler", "order": "canonical", "rank_eval": {"score": "bm25"}}),
            "ranked order only",
        ),
        (
            json!({"query": "handler", "rank_eval": {"score": "bm25"}}),
            "ranked order only",
        ),
        (
            json!({"query": "handler", "mode": "repo_counts", "rank_eval": {"score": "bm25"}}),
            "ranked order only",
        ),
        // Nothing selected, an unknown variant, an unknown key.
        (ranked(json!({})), "selects no variant"),
        (ranked(json!({"score": "full"})), "selects no variant"),
        (
            ranked(json!({"score": "no_stars"})),
            "rank_eval: unknown variant",
        ),
        (ranked(json!({"weight": "r1"})), "rank_eval: unknown field"),
        // `weights` names a whole table the server has (`r1`, and `r2`,
        // the current one, since R38); anything else is unknown.
        (
            ranked(json!({"weights": "r3"})),
            "rank_eval: unknown variant",
        ),
        (ranked(json!({"weights": ""})), "rank_eval: unknown variant"),
        (
            ranked(json!({"weights": "R2"})),
            "rank_eval: unknown variant",
        ),
        (
            ranked(json!({"weights": "bm25"})),
            "rank_eval: unknown variant",
        ),
        (ranked(json!({"weights": 1})), "rank_eval: invalid type"),
        (
            json!({"query": "handler", "order": "canonical", "rank_eval": {"weights": "r1"}}),
            "ranked order only",
        ),
        (
            ranked(json!({"profile": "auto"})),
            "rank_eval: unknown variant",
        ),
        (ranked(json!("bm25")), "rank_eval: invalid type"),
    ] {
        let v = call(&core, "all", &args);
        assert_eq!(err_code(&v), "invalid_argument", "{args}: {v}");
        assert!(err_detail(&v).contains(want), "{args}: {v}");
    }
    // With `default_order = "rank"`, an order-less request is ranked and
    // takes `rank_eval`.
    let core = core_with(
        all(),
        Toolset::default(),
        RankConfig {
            default_order: lanternfish_server::rank::Order::Rank,
            ..on()
        },
    );
    let v = call(
        &core,
        "all",
        &json!({"query": "handler", "refs": ["refs/**"], "rank_eval": {"score": "bm25"}}),
    );
    assert_eq!(rows(&v)[0], A_SRC, "{v}");
    assert_eq!(v["ok"]["rank"]["eval"], json!({"score": "bm25"}));
    // `eval_variants` needs ranked order enabled.
    assert!(
        RankConfig {
            enabled: false,
            ..on()
        }
        .validate()
        .is_err()
    );
    assert!(on().validate().is_ok());
    assert!(Toolset::default().check_rank(&on()).is_ok());
}

// ---------------------------------------------------- defaults unchanged

#[test]
fn requests_without_rank_eval_are_unchanged_with_the_key_on() {
    let off = core_with(restricted(), Toolset::default(), RankConfig::default());
    let core = core_with(restricted(), Toolset::default(), on());
    for who in ["all", "nodev"] {
        for args in [
            json!({"query": "handler", "refs": ["refs/**"]}),
            json!({"query": "handler", "refs": ["refs/**"], "order": "rank"}),
            json!({"query": "handler", "refs": ["refs/**"], "order": "rank", "mode": "files"}),
            json!({"query": "handler", "order": "rank", "k": 2, "per_repo_limit": 1}),
            json!({"query": "handler", "mode": "repo_counts"}),
        ] {
            for tool in ["search_code", "explain_query"] {
                for ui in [false, true] {
                    assert_eq!(
                        call_on(&off, who, tool, &args, ui),
                        call_on(&core, who, tool, &args, ui),
                        "{who} {tool} ui={ui} {args}"
                    );
                }
            }
            let v = call(&core, who, &args);
            assert!(v["ok"]["rank"].get("eval").is_none(), "{v}");
        }
    }
}

#[test]
fn a_variant_cursor_resumes_that_variant_only() {
    let core = core_with(all(), Toolset::default(), on());
    let p = Principal::user("all");
    let page = |args: &Value| {
        tools::call(&core, &p, "search_code", args, CancelToken::new())
            .map(|o| o.structured)
            .map_err(|e| e.to_json())
    };
    let mut q = ranked(json!({"score": "no_filename"}));
    q["k"] = json!(2);
    let first = page(&q).unwrap();
    assert_eq!(first["rank"]["eval"], json!({"score": "no_filename"}));
    let cursor = first["cursor"].as_str().unwrap().to_string();
    // The same variant: the next two rows of the no_filename order.
    let mut next = q.clone();
    next["cursor"] = json!(cursor);
    let second = page(&next).unwrap();
    let names: Vec<String> = rows(&json!({"ok": second}));
    let want: Vec<String> = expected(ScoreVariant::NoFilename)[2..4]
        .iter()
        .map(|(k, _)| k.to_string())
        .collect();
    assert_eq!(names, want);
    // Without the variant, or with another: refused, never mixed.
    for eval in [None, Some(json!({"score": "bm25"}))] {
        let mut x = next.clone();
        match eval {
            None => {
                x.as_object_mut().unwrap().remove("rank_eval");
            }
            Some(e) => x["rank_eval"] = e,
        }
        let e = page(&x).unwrap_err();
        assert_eq!(e["error"]["code"], json!("invalid_argument"), "{e}");
    }
}

// ------------------------------------------- the whole r1 table (R36)

/// `rank_eval: {"weights": "r1"}` serves the table `search_ranked1`
/// serves (`R1`), on the default arm, alone or with a score or profile
/// variant taken over it. On this fixture (no nav) every `r2` term under
/// `strict` equals `r1`'s, so `expected(v)` is the hand-computed `r1`
/// table of every variant; under `r1` it holds in **both** profiles, since
/// `r1` reads no `open`-only input. In particular BM25 alone over `r1`
/// keeps the fixed `avgdl` (200) and idf 1 under `open`, where `r2`'s
/// BM25 alone takes the corpus statistics (`expected_open(Bm25)`, which
/// differs).
#[test]
fn the_r1_table_scores_as_computed_by_hand_in_both_profiles() {
    use lanternfish_server::rank::{R1, WeightVersion};
    let core = core_with(all(), Toolset::default(), on());
    let q = json!({"query": "handler", "refs": ["refs/**"], "k": null});
    // The table is `search_ranked1`'s, byte for byte.
    let base = EvalVariant {
        weights: Some(WeightVersion::R1),
        ..EvalVariant::default()
    };
    assert_eq!(base.base(), R1);
    assert_eq!(
        Weights::for_arm(Arm::SearchRanked1),
        RankOpts::with_eval(Profile::Open, base).weights
    );
    // The control: on this fixture `r2`'s BM25 alone differs between the
    // profiles, so equal profiles under `r1` are not vacuous.
    assert_ne!(
        expected_open(ScoreVariant::Bm25),
        expected(ScoreVariant::Bm25)
    );
    assert_ne!(
        expected_open(ScoreVariant::Full),
        expected(ScoreVariant::Full)
    );
    for v in ScoreVariant::ALL {
        let e = EvalVariant {
            weights: Some(WeightVersion::R1),
            score: v,
            profile: None,
        };
        assert_eq!(e.base(), R1);
        assert_eq!(RankOpts::with_eval(Profile::Open, e).weights.version, "r1");
        for profile in [Profile::Strict, Profile::Open] {
            let got = scored(&core, "all", &q, RankOpts::with_eval(profile, e));
            let got: Vec<(&str, u64)> = got.iter().map(|(k, s)| (k.as_str(), *s)).collect();
            assert_eq!(got, expected(v), "r1 {v:?} under {profile:?}");
        }
        // Through the tool: forced strict, forced open and `auto` (open
        // for this caller) give the same rows; the rank block names `r1`
        // and echoes the selection.
        let mut sel = json!({"weights": "r1"});
        if v != ScoreVariant::Full {
            sel["score"] = json!(wire(v));
        }
        let names: Vec<String> = expected(v).iter().map(|(k, _)| k.to_string()).collect();
        for forced in [None, Some("strict"), Some("open")] {
            let mut eval = sel.clone();
            if let Some(p) = forced {
                eval["profile"] = json!(p);
            }
            let a = call(&core, "all", &ranked(eval.clone()));
            assert_eq!(rows(&a), names, "r1 {v:?} {forced:?}");
            let profile = forced.unwrap_or("open");
            assert_eq!(
                a["ok"]["rank"],
                json!({"profile": profile, "version": "r1", "eval": eval}),
                "r1 {v:?} {forced:?}"
            );
            assert_eq!(a["ok"]["exact_topk"], json!(true), "{a}");
            assert_eq!(a["ok"]["complete"], json!(true), "{a}");
        }
    }
    // A restricted caller: `r1` under `auto` (strict for them) is served;
    // a forced `open` under `r1` is refused exactly as any forced `open`
    // (the rule does not depend on the table).
    let core = core_with(restricted(), Toolset::default(), on());
    let a = call(&core, "nodev", &ranked(json!({"weights": "r1"})));
    assert_eq!(
        a["ok"]["rank"],
        json!({"profile": "strict", "version": "r1", "eval": {"weights": "r1"}}),
        "{a}"
    );
    let r1_open = call(
        &core,
        "nodev",
        &ranked(json!({"weights": "r1", "profile": "open"})),
    );
    let r2_open = call(&core, "nodev", &ranked(json!({"profile": "open"})));
    assert_eq!(err_code(&r1_open), "invalid_argument", "{r1_open}");
    assert_eq!(r1_open, r2_open);
}

/// The cursor of an `r1` answer resumes `r1` only: never without the
/// variant (the default arm's `r2`), under an `r2` variant, or under
/// another `r1` variant; and with it, its pages are the next rows of the
/// `r1` order. Under `open` its `Resume` binds no generation (`r1` reads
/// no `open`-only input; the publish-forward case is in `rank_open.rs`).
#[test]
fn an_r1_cursor_resumes_r1_only() {
    let core = core_with(all(), Toolset::default(), on());
    let p = Principal::user("all");
    let page = |args: &Value| {
        tools::call(&core, &p, "search_code", args, CancelToken::new())
            .map(|o| o.structured)
            .map_err(|e| e.to_json())
    };
    for sel in [
        json!({"weights": "r1"}),
        json!({"weights": "r1", "score": "bm25"}),
    ] {
        let v: ScoreVariant =
            serde_json::from_value(sel.get("score").cloned().unwrap_or(json!("full"))).unwrap();
        let mut q = ranked(sel.clone());
        q["k"] = json!(2);
        let first = page(&q).unwrap();
        assert_eq!(first["rank"]["version"], json!("r1"), "{first}");
        assert_eq!(first["rank"]["eval"], sel);
        let cursor = first["cursor"].as_str().unwrap().to_string();
        let mut next = q.clone();
        next["cursor"] = json!(cursor);
        let second = page(&next).unwrap();
        let want: Vec<String> = expected(v)[2..4]
            .iter()
            .map(|(k, _)| k.to_string())
            .collect();
        assert_eq!(rows(&json!({"ok": second})), want, "{sel}");
        assert_eq!(second["rank"]["version"], json!("r1"));
        for other in [
            None,
            Some(json!({"score": "bm25"})),
            Some(json!({"profile": "open"})),
            Some(json!({"weights": "r1", "score": "no_filename"})),
            Some(json!({"weights": "r1", "profile": "open"})),
        ] {
            let mut x = next.clone();
            match other {
                None => {
                    x.as_object_mut().unwrap().remove("rank_eval");
                }
                Some(e) => x["rank_eval"] = e,
            }
            let e = page(&x).unwrap_err();
            assert_eq!(e["error"]["code"], json!("invalid_argument"), "{sel}: {e}");
        }
    }
}

// ------------------------------- the pinned current table (R38)

/// The ranked answer with `rank.eval` taken out: what a pinned request
/// must share with the unpinned one.
fn without_eval(v: &Value) -> Value {
    let mut v = v.clone();
    if let Some(r) = v["ok"]["rank"].as_object_mut() {
        r.remove("eval");
    }
    v
}

/// Every table the server has is named by its version, the current one
/// included, and each name gives its own constant: a newer table that
/// cannot be named fails here. Pinning the current table changes no
/// table, under any score variant and either profile.
#[test]
fn every_table_the_server_has_is_named() {
    use lanternfish_server::rank::{R1, R2, WeightVersion};
    let current: WeightVersion = serde_json::from_value(json!(Weights::current().version))
        .expect("the current table must be nameable in rank_eval.weights");
    assert_eq!(current.table(), Weights::current());
    assert_eq!(current, WeightVersion::R2);
    assert_eq!(WeightVersion::ALL.map(WeightVersion::table), [R1, R2]);
    for w in WeightVersion::ALL {
        let name = json!(w.table().version);
        assert_eq!(serde_json::to_value(w).unwrap(), name);
        assert_eq!(serde_json::from_value::<WeightVersion>(name).unwrap(), w);
    }
    assert_eq!(Weights::for_arm(Arm::Default), R2);
    for p in [Profile::Strict, Profile::Open] {
        let pinned = EvalVariant {
            weights: Some(WeightVersion::R2),
            ..EvalVariant::default()
        };
        assert!(!pinned.is_empty(), "a pin alone is a selection");
        assert_eq!(pinned.base(), R2);
        assert_eq!(
            RankOpts::with_eval(p, pinned).weights,
            RankOpts::new(p).weights
        );
        for v in ScoreVariant::ALL {
            let pinned = EvalVariant {
                weights: Some(WeightVersion::R2),
                score: v,
                profile: None,
            };
            let unpinned = EvalVariant {
                score: v,
                ..EvalVariant::default()
            };
            assert_eq!(
                RankOpts::with_eval(p, pinned).weights,
                RankOpts::with_eval(p, unpinned).weights,
                "{v:?} {p:?}"
            );
        }
    }
}

/// Through the tool, `{"weights": "r2"}` (alone, with a forced profile,
/// with a score variant) answers exactly as the same request without the
/// pin (or without `rank_eval` at all), but for `rank.eval`, which echoes
/// the selection; refusals (a forced `open` for a restricted caller or
/// under a non-`auto` setting) are byte-identical. Under the server's
/// three profile settings, for a caller who sees everything and two
/// restricted ones.
#[test]
fn the_pinned_current_table_answers_as_the_unpinned_one() {
    let queries = [
        json!({"query": "handler", "order": "rank", "refs": ["refs/**"], "k": null}),
        json!({"query": "handler", "order": "rank", "refs": ["refs/**"], "k": 2}),
        json!({"query": "handler", "order": "rank", "k": 3, "per_repo_limit": 1}),
        json!({"query": "handler", "order": "rank", "refs": ["refs/**"], "mode": "files"}),
        json!({"query": "handler -vendor", "order": "rank", "refs": ["refs/**"]}),
    ];
    let mut served = 0;
    let mut refused = 0;
    let mut profiles = std::collections::BTreeSet::new();
    for setting in [
        ProfileSetting::Auto,
        ProfileSetting::Strict,
        ProfileSetting::Open,
    ] {
        let rank = RankConfig {
            profile: setting,
            open_note: (setting == ProfileSetting::Open).then(|| "test".to_string()),
            ..on()
        };
        let core = core_with(restricted(), Toolset::default(), rank);
        for who in ["all", "nodev", "onlyb"] {
            for q in &queries {
                for score in [
                    None,
                    Some("bm25"),
                    Some("no_definition"),
                    Some("no_duplicates"),
                ] {
                    for forced in [None, Some("strict"), Some("open")] {
                        let mut unpinned = json!({});
                        if let Some(s) = score {
                            unpinned["score"] = json!(s);
                        }
                        if let Some(p) = forced {
                            unpinned["profile"] = json!(p);
                        }
                        let mut pinned = unpinned.clone();
                        pinned["weights"] = json!("r2");
                        let mut u = q.clone();
                        if unpinned != json!({}) {
                            u["rank_eval"] = unpinned.clone();
                        }
                        let mut p = q.clone();
                        p["rank_eval"] = pinned.clone();
                        let tag = format!("{setting:?} {who} {p}");
                        let got = call(&core, who, &p);
                        let want = call(&core, who, &u);
                        if want.get("err").is_some() {
                            // Only a forced `open` is ever refused here.
                            assert_eq!(forced, Some("open"), "{tag}: {want}");
                            assert_eq!(got, want, "{tag}");
                            refused += 1;
                            continue;
                        }
                        assert_eq!(got["ok"]["rank"]["eval"], pinned, "{tag}: {got}");
                        assert_eq!(got["ok"]["rank"]["version"], json!("r2"), "{tag}");
                        assert_eq!(without_eval(&got), without_eval(&want), "{tag}");
                        profiles.insert(got["ok"]["rank"]["profile"].to_string());
                        served += 1;
                    }
                }
            }
        }
    }
    assert!(served > 200 && refused > 20, "{served} {refused}");
    assert_eq!(profiles.len(), 2, "both profiles: {profiles:?}");
}

/// A pinned-`r2` cursor and an unpinned one are not interchangeable: the
/// cursor digest binds `rank_eval` as sent (search_code.rs), so each
/// resumes only the request that made it. Why: a cursor continues one
/// request, whose every page carries the same rank block (`rank.eval`
/// differs between the two); and once `r3` ships the two requests mean
/// different tables, so a rule that treated them as one today would
/// change meaning then. Each resumed as made gives the same next rows.
#[test]
fn a_pinned_cursor_and_an_unpinned_one_are_not_interchangeable() {
    let core = core_with(all(), Toolset::default(), on());
    let p = Principal::user("all");
    let page = |args: &Value| {
        tools::call(&core, &p, "search_code", args, CancelToken::new())
            .map(|o| o.structured)
            .map_err(|e| e.to_json())
    };
    let base = json!({"query": "handler", "order": "rank", "refs": ["refs/**"], "k": 2});
    let mut pinned = base.clone();
    pinned["rank_eval"] = json!({"weights": "r2"});
    let p1 = page(&pinned).unwrap();
    let u1 = page(&base).unwrap();
    assert_eq!(
        p1["rank"],
        json!({"profile": "open", "version": "r2", "eval": {"weights": "r2"}})
    );
    assert_eq!(u1["rank"], json!({"profile": "open", "version": "r2"}));
    assert_eq!(p1["results"], u1["results"]);
    let p_next = {
        let mut x = pinned.clone();
        x["cursor"] = p1["cursor"].clone();
        x
    };
    let u_next = {
        let mut x = base.clone();
        x["cursor"] = u1["cursor"].clone();
        x
    };
    let p2 = page(&p_next).unwrap();
    let u2 = page(&u_next).unwrap();
    assert_eq!(p2["results"], u2["results"]);
    assert_eq!(p2["rank"], p1["rank"]);
    let want: Vec<String> = expected_open(ScoreVariant::Full)[2..4]
        .iter()
        .map(|(k, _)| k.to_string())
        .collect();
    assert_eq!(rows(&json!({"ok": p2})), want);
    // The pinned cursor under anything else, and the unpinned cursor
    // pinned: refused, never mixed.
    let swap = |q: &Value, eval: Option<Value>| {
        let mut x = q.clone();
        match eval {
            None => {
                x.as_object_mut().unwrap().remove("rank_eval");
            }
            Some(e) => x["rank_eval"] = e,
        }
        x
    };
    for other in [
        None,
        Some(json!({"weights": "r1"})),
        Some(json!({"weights": "r2", "score": "bm25"})),
        Some(json!({"weights": "r2", "profile": "open"})),
        Some(json!({"profile": "open"})),
    ] {
        let e = page(&swap(&p_next, other.clone())).unwrap_err();
        assert_eq!(
            e["error"]["code"],
            json!("invalid_argument"),
            "{other:?}: {e}"
        );
    }
    for other in [
        json!({"weights": "r2"}),
        json!({"weights": "r2", "profile": "open"}),
    ] {
        let e = page(&swap(&u_next, Some(other.clone()))).unwrap_err();
        assert_eq!(
            e["error"]["code"],
            json!("invalid_argument"),
            "{other}: {e}"
        );
    }
}
