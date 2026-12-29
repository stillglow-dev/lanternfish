//! Ranked order, phase R1: the profile resolution and the request surface
//! (docs/design/ranking.md §4.5 to §4.7, §5.1, §5.3, §7.3 "profile
//! resolution", §8.6).
//!
//! - **Profile resolution**, with the profile not forced, per `Visibility`
//!   implementation: `auto` gives `open` exactly when the view is every
//!   live ref and has no shortfall; each shortfall kind of §5.3 gives
//!   `strict`; a policy-dropped ref, `repo_unavailable` and lag alone do
//!   not; a ref missing from the view (a suspended grant, an unavailable
//!   repo whose refs are live) gives `strict` through the length compare;
//!   the request's scope never changes the result; an implementation that
//!   answers "unknown" gives `strict`; `profile = "strict"` never gives
//!   `open`, and `profile = "open"` always does.
//! - **The surface**: `order` with `repo_counts` is `invalid_query`; ranked
//!   order disabled is `invalid_argument`, and so is `order` on an
//!   evaluation arm from an agent transport; a canonical answer is byte
//!   identical with `order` absent or `"canonical"` and never carries
//!   `rank`; `default_order = "rank"` applies to the default arm only;
//!   `search_ranked1` ranks without `category` and refuses to start with
//!   ranking disabled; the budget hint; `explain_query`'s `rank`.

#[path = "support/cached.rs"]
mod cached;

#[path = "support/corpus.rs"]
mod corpus;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::SystemTime;

use corpus::{build_graph, make_corpus};
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::ManualClock;
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::rank::{Order, ProfileSetting, RankConfig};
use lanternfish_server::snapshot::{IndexSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{ARMS, Arm, Toolset};
use lanternfish_server::visibility::{
    AllVisible, HeldWhy, NotIndexed, PendingRef, PendingView, PermSource, PermStale,
    RefSetVisibility, RepoHeld, RepoStale, StaleWhy, Unavailable, Visibility, VisibleView,
    sees_every_live_ref,
};
use roaring::RoaringBitmap;
use serde_json::{Value, json};

struct Fx {
    snap: Arc<dyn IndexSnapshot>,
    /// A dependency graph for the deps arms.
    graph: std::path::PathBuf,
}

fn fx() -> &'static Fx {
    static FX: std::sync::OnceLock<Fx> = std::sync::OnceLock::new();
    FX.get_or_init(|| {
        let f = |p: &'static str, c: &str| (p, c.to_string());
        let m = cached::manifest("mirrors", |d| {
            make_corpus(
                d,
                "rank",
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
        let graph = cached::graph(&m, |p| {
            build_graph(&m, p);
        });
        Fx { snap, graph }
    })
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

fn call(core: &Core, who: &str, tool: &str, args: &Value) -> Value {
    match tools::call(core, &Principal::user(who), tool, args, CancelToken::new()) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json()}),
    }
}

fn ranked(core: &Core, who: &str) -> Value {
    call(
        core,
        who,
        "search_code",
        &json!({"query": "handler", "order": "rank", "refs": ["refs/**"]}),
    )
}

fn profile_of(v: &Value) -> &str {
    v["ok"]["rank"]["profile"].as_str().unwrap_or("none")
}

// ------------------------------------------------------- the shortfalls

/// A view with one shortfall (or non-shortfall) shape, judged by the
/// server's predicate (`delegate`) or by the trait default (unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Clean,
    PermStale,
    SyncError,
    IndexStale,
    RefIndexing,
    UnindexedRepo,
    HeldRepo,
    RefStale,
    // Not shortfalls.
    PolicyDropped,
    RepoUnavailable,
    Lag,
    StaleRefs,
    DefaultMoved,
    // A live ref missing from the view (a suspended grant, or a repo its
    // host made unavailable while its refs are still live).
    MissingRef,
}

#[derive(Debug)]
struct Shaped {
    shape: Shape,
    delegate: bool,
}

impl Visibility for Shaped {
    fn view(&self, _p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        let mut refs = RoaringBitmap::new();
        refs.insert_range(0..snap.refs().len() as u32);
        if self.shape == Shape::MissingRef {
            refs.remove(0);
        }
        let mut v = VisibleView::new(refs, SystemTime::UNIX_EPOCH, PermSource::Synced);
        let a = snap.repo_by_id("r/a").unwrap();
        let mut p = PendingView::default();
        match self.shape {
            Shape::PermStale => {
                v = v.with_freshness(
                    10,
                    Some(PermStale {
                        hosts: 1,
                        hint: "host h: not synced".into(),
                        wait_only: false,
                    }),
                );
            }
            Shape::SyncError => v = v.with_sync_errors(snap, vec![(a, SystemTime::UNIX_EPOCH)]),
            Shape::IndexStale => {
                v = v.with_stale_repos(
                    snap,
                    vec![(
                        a,
                        RepoStale {
                            repo: String::new(),
                            why: StaleWhy::Overdue,
                            checked_at: None,
                        },
                    )],
                );
            }
            Shape::RefIndexing | Shape::PolicyDropped => {
                let why = if self.shape == Shape::RefIndexing {
                    NotIndexed::Indexing
                } else {
                    NotIndexed::Dropped("ref_cap")
                };
                p.refs.insert(
                    "r/a".into(),
                    BTreeMap::from([(
                        "refs/heads/new".into(),
                        PendingRef {
                            why,
                            default: false,
                        },
                    )]),
                );
            }
            Shape::UnindexedRepo => {
                p.unindexed_repos.insert("r/new".into());
            }
            Shape::HeldRepo => {
                p.held_repos.insert(
                    "r/a".into(),
                    RepoHeld {
                        why: HeldWhy::Cap,
                        served: true,
                        checked_at: None,
                    },
                );
            }
            Shape::RefStale => {
                p.ref_stale.insert(
                    "r/a".into(),
                    BTreeMap::from([("refs/heads/main".into(), 100)]),
                );
            }
            Shape::RepoUnavailable => {
                p.unavailable_repos
                    .insert("r/gone".into(), Unavailable::Disabled);
            }
            Shape::Lag => {
                p.lag_s.insert("r/a".into(), 5);
            }
            Shape::StaleRefs => {
                p.stale_refs.insert(
                    "r/a".into(),
                    BTreeSet::from(["refs/heads/main".to_string()]),
                );
            }
            Shape::DefaultMoved => {
                p.default_moved
                    .insert("r/a".into(), "refs/heads/dev".into());
            }
            Shape::Clean | Shape::MissingRef => {}
        }
        Ok(v.with_pending(snap, p))
    }

    fn full_view(&self, view: &VisibleView, snap: &dyn IndexSnapshot) -> Option<bool> {
        self.delegate.then(|| sees_every_live_ref(view, snap))
    }
}

#[test]
fn auto_is_open_exactly_for_a_full_view_without_shortfall() {
    use Shape::*;
    let cases = [
        (Clean, "open"),
        (PermStale, "strict"),
        (SyncError, "strict"),
        (IndexStale, "strict"),
        (RefIndexing, "strict"),
        (UnindexedRepo, "strict"),
        (HeldRepo, "strict"),
        (RefStale, "strict"),
        (PolicyDropped, "open"),
        (RepoUnavailable, "open"),
        (Lag, "open"),
        (StaleRefs, "open"),
        (DefaultMoved, "open"),
        (MissingRef, "strict"),
    ];
    for (shape, want) in cases {
        let core = core_with(
            Arc::new(Shaped {
                shape,
                delegate: true,
            }),
            Toolset::default(),
            RankConfig::default(),
        );
        let v = ranked(&core, "p");
        assert_eq!(profile_of(&v), want, "{shape:?}: {v}");
        // The request's scope never changes the profile: a scope of one
        // repo, or of refs the caller sees.
        let scoped = call(
            &core,
            "p",
            "search_code",
            &json!({"query": "handler", "order": "rank", "scope": {"repos": ["r/b"]}}),
        );
        assert_eq!(profile_of(&scoped), want, "{shape:?} scoped: {scoped}");
        // `explain_query` names the same profile.
        let ex = call(
            &core,
            "p",
            "explain_query",
            &json!({"query": "handler", "order": "rank"}),
        );
        assert_eq!(
            ex["ok"]["results"]["rank"]["profile"].as_str(),
            Some(want),
            "{shape:?}: {ex}"
        );
        // An implementation that does not judge its views is unknown:
        // strict, whatever the view.
        let unknown = core_with(
            Arc::new(Shaped {
                shape,
                delegate: false,
            }),
            Toolset::default(),
            RankConfig::default(),
        );
        assert_eq!(profile_of(&ranked(&unknown, "p")), "strict", "{shape:?}");
        // `strict` never serves `open`; the opt-in always does.
        for (setting, want) in [
            (ProfileSetting::Strict, "strict"),
            (ProfileSetting::Open, "open"),
        ] {
            let c = core_with(
                Arc::new(Shaped {
                    shape,
                    delegate: true,
                }),
                Toolset::default(),
                RankConfig {
                    profile: setting,
                    open_note: (setting == ProfileSetting::Open).then(|| "test".to_string()),
                    ..RankConfig::default()
                },
            );
            assert_eq!(profile_of(&ranked(&c, "p")), want, "{shape:?} {setting:?}");
        }
    }
}

#[test]
fn shipped_implementations_resolve_by_the_view() {
    let snap = fx().snap.clone();
    let t0 = SystemTime::UNIX_EPOCH;
    let all = AllVisible::new(t0);
    let v = all.view(&Principal::user("x"), snap.as_ref()).unwrap();
    assert_eq!(all.full_view(&v, snap.as_ref()), Some(true));
    let rs = RefSetVisibility::from_rules(
        [
            ("every", &["r/*"][..]),
            ("some", &["r/*", "!r/a@refs/heads/dev"][..]),
            ("one", &["r/b"][..]),
        ],
        t0,
    )
    .unwrap();
    for (who, want) in [
        ("every", Some(true)),
        ("some", Some(false)),
        ("one", Some(false)),
        ("nobody", Some(false)),
    ] {
        let v = rs.view(&Principal::user(who), snap.as_ref()).unwrap();
        assert_eq!(rs.full_view(&v, snap.as_ref()), want, "{who}");
    }
    // Through a core: the same principals.
    let core = core_with(Arc::new(rs), Toolset::default(), RankConfig::default());
    assert_eq!(profile_of(&ranked(&core, "every")), "open");
    assert_eq!(profile_of(&ranked(&core, "some")), "strict");
    // A scope that holds only what "some" can see still resolves over the
    // whole view.
    let v = call(
        &core,
        "some",
        "search_code",
        &json!({"query": "handler", "order": "rank", "scope": {"repos": ["r/b"]}}),
    );
    assert_eq!(profile_of(&v), "strict", "{v}");
}

// ------------------------------------------------------------- the surface

fn all_core(toolset: Toolset, rank: RankConfig) -> Core {
    core_with(
        Arc::new(AllVisible::new(SystemTime::UNIX_EPOCH)),
        toolset,
        rank,
    )
}

#[test]
fn canonical_answers_are_unchanged_and_carry_no_rank() {
    let core = all_core(Toolset::default(), RankConfig::default());
    for mode in ["matches", "files"] {
        let base = json!({"query": "handler", "refs": ["refs/**"], "mode": mode});
        let mut explicit = base.clone();
        explicit["order"] = json!("canonical");
        let a = call(&core, "x", "search_code", &base);
        let b = call(&core, "x", "search_code", &explicit);
        assert_eq!(a, b, "{mode}");
        assert_eq!(a["ok"]["order"], json!("canonical"));
        assert!(a["ok"].get("rank").is_none(), "{a}");
        for row in a["ok"]["results"].as_array().unwrap() {
            assert!(row.get("category").is_none(), "{row}");
        }
    }
}

#[test]
fn ranked_answers_name_order_profile_and_category() {
    let core = all_core(Toolset::default(), RankConfig::default());
    for mode in ["matches", "files"] {
        let v = call(
            &core,
            "x",
            "search_code",
            &json!({"query": "handler", "refs": ["refs/**"], "mode": mode, "order": "rank"}),
        );
        let ok = &v["ok"];
        assert_eq!(ok["order"], json!("rank"), "{v}");
        assert_eq!(ok["rank"], json!({"profile": "open", "version": "r2"}));
        let rows = ok["results"].as_array().unwrap();
        assert_eq!(rows.len(), 7);
        // Source on the default branch first; the vendored copy and the
        // non-default branch below it.
        assert_eq!(rows[0]["path"], json!("src/handler.go"));
        assert_eq!(rows[0]["ref"], json!("refs/heads/main"));
        let cats: BTreeSet<&str> = rows
            .iter()
            .map(|r| r["category"].as_str().unwrap())
            .collect();
        assert_eq!(
            cats,
            BTreeSet::from(["docs", "source", "test", "vendored"]),
            "{v}"
        );
        assert!(rows.iter().all(|r| r.get("score").is_none()));
    }
}

#[test]
fn order_refusals() {
    let core = all_core(Toolset::default(), RankConfig::default());
    for order in ["rank", "canonical"] {
        let v = call(
            &core,
            "x",
            "search_code",
            &json!({"query": "handler", "mode": "repo_counts", "order": order}),
        );
        assert_eq!(v["err"]["error"]["code"], json!("invalid_query"), "{v}");
        assert_eq!(v["err"]["error"]["hint"], json!("drop order"), "{v}");
    }
    let v = call(
        &core,
        "x",
        "search_code",
        &json!({"query": "handler", "order": "best"}),
    );
    assert_eq!(v["err"]["error"]["code"], json!("invalid_argument"), "{v}");
    // Ranking disabled: ranked requests are refused, canonical ones never.
    let off = all_core(
        Toolset::default(),
        RankConfig {
            enabled: false,
            ..RankConfig::default()
        },
    );
    for tool in ["search_code", "explain_query"] {
        let v = call(
            &off,
            "x",
            tool,
            &json!({"query": "handler", "order": "rank"}),
        );
        assert_eq!(v["err"]["error"]["code"], json!("invalid_argument"), "{v}");
        assert!(
            v["err"]["error"]["detail"]
                .as_str()
                .unwrap()
                .contains("not enabled"),
            "{v}"
        );
        let v = call(
            &off,
            "x",
            tool,
            &json!({"query": "handler", "order": "canonical"}),
        );
        assert!(v.get("ok").is_some(), "{v}");
    }
    // The ranked arm refuses to start with ranking disabled.
    let t = Toolset::new(Arm::SearchRanked1, None).unwrap();
    assert!(
        t.check_rank(&RankConfig {
            enabled: false,
            ..RankConfig::default()
        })
        .is_err()
    );
    assert!(t.check_rank(&RankConfig::default()).is_ok());
    assert!(
        Toolset::default()
            .check_rank(&RankConfig {
                enabled: false,
                ..RankConfig::default()
            })
            .is_ok()
    );
}

#[test]
fn evaluation_arms_refuse_order_and_keep_canonical() {
    let rank_default = RankConfig {
        default_order: Order::Rank,
        ..RankConfig::default()
    };
    // Every evaluation arm (the deps arms with a graph). `lean` is not
    // one: it takes `order` and the default order as the default arm does.
    for arm in ARMS.into_iter().filter(|a| !a.answers_as_default()) {
        let deps = arm
            .has_deps()
            .then(|| lanternfish_server::deps::DepsDb::open(&fx().graph).unwrap());
        let core = all_core(Toolset::new(arm, deps).unwrap(), rank_default.clone());
        let names = core.toolset().names();
        assert!(names.contains(&"search_code"), "{arm}");
        for order in ["rank", "canonical"] {
            for tool in ["search_code", "explain_query"] {
                if !names.contains(&tool) {
                    continue;
                }
                let v = call(
                    &core,
                    "x",
                    tool,
                    &json!({"query": "handler", "order": order}),
                );
                assert_eq!(
                    v["err"]["error"]["code"],
                    json!("invalid_argument"),
                    "{arm} {tool}: {v}"
                );
            }
        }
        let v = call(&core, "x", "search_code", &json!({"query": "handler"}));
        match arm {
            // `default_order` applies to the default arm only.
            _ if !arm.is_ranked() => {
                assert_eq!(v["ok"]["order"], json!("canonical"), "{v}");
                assert!(v["ok"].get("rank").is_none());
            }
            // Ranked, and never labelled (a frozen surface).
            _ => {
                assert_eq!(v["ok"]["order"], json!("rank"), "{v}");
                assert_eq!(v["ok"]["rank"]["version"], json!("r1"));
                for row in v["ok"]["results"].as_array().unwrap() {
                    assert!(row.get("category").is_none(), "{row}");
                }
                // repo_counts stays order-free.
                let c = call(
                    &core,
                    "x",
                    "search_code",
                    &json!({"query": "handler", "mode": "repo_counts"}),
                );
                assert_eq!(c["ok"]["order"], json!("canonical"), "{c}");
            }
        }
        // The UI's own calls may pass order on any arm.
        let ui = tools::call_as(
            &core,
            &Principal::user("x"),
            "search_code",
            &json!({"query": "handler", "order": "rank"}),
            CancelToken::new(),
            true,
        )
        .unwrap();
        assert_eq!(ui.structured["order"], json!("rank"));
    }
    // On the default arm `default_order = "rank"` ranks a request without
    // `order`, and `order: "canonical"` still gets canonical order.
    let core = all_core(Toolset::default(), rank_default);
    let v = call(&core, "x", "search_code", &json!({"query": "handler"}));
    assert_eq!(v["ok"]["order"], json!("rank"));
    let v = call(
        &core,
        "x",
        "search_code",
        &json!({"query": "handler", "order": "canonical"}),
    );
    assert_eq!(v["ok"]["order"], json!("canonical"));
}

#[test]
fn ranked_budget_stop_names_the_ranked_remedy() {
    let core = core_with(
        Arc::new(AllVisible::new(SystemTime::UNIX_EPOCH)),
        Toolset::default(),
        RankConfig::default(),
    );
    let tight = Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        Arc::new(AllVisible::new(SystemTime::UNIX_EPOCH)),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            budgets: Budgets {
                verify_bytes_interactive: 40,
                ..Budgets::default()
            }
            .without_wall_time(),
            ..Default::default()
        },
    );
    let _ = core;
    let v = call(
        &tight,
        "x",
        "search_code",
        &json!({"query": "handler", "order": "rank", "refs": ["refs/**"], "k": 1}),
    );
    let ok = &v["ok"];
    assert_eq!(ok["complete"], json!(false), "{v}");
    assert_eq!(ok["exact_topk"], json!(false), "{v}");
    assert_eq!(ok["truncation_reason"]["kind"], json!("budget"), "{v}");
    assert!(
        ok["truncation_reason"]["hint"]
            .as_str()
            .unwrap()
            .contains("order: \"canonical\""),
        "{v}"
    );
    let budget: Vec<&Value> = ok["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["reason"] == "budget")
        .collect();
    assert!(!budget.is_empty(), "{v}");
    for e in budget {
        assert_eq!(
            e["suggested"]["hint"],
            json!(lanternfish_server::search_code::RANK_BUDGET_HINT)
        );
    }
}

#[test]
fn explain_reports_the_weight_table() {
    let core = all_core(Toolset::default(), RankConfig::default());
    let v = call(
        &core,
        "x",
        "explain_query",
        &json!({"query": "handler", "order": "rank"}),
    );
    let r = &v["ok"]["results"]["rank"];
    assert_eq!(r["profile"], json!("open"), "{v}");
    assert_eq!(r["version"], json!("r2"));
    // `open`: M_max 1450 + Pr_max 450 + O_max 100.
    assert_eq!(r["d_max"], json!(2000));
    assert_eq!(r["weights"]["w_bm25"], json!(400));
    assert_eq!(r["weights"]["w_def"], json!(400));
    assert_eq!(r["weights"]["w_dup"], json!(100));
    assert_eq!(r["weights"]["open_corpus"], json!(true));
    let v = call(&core, "x", "explain_query", &json!({"query": "handler"}));
    assert!(v["ok"]["results"].get("rank").is_none(), "{v}");
    // `search_ranked1` keeps `r1`'s table, serialized as it always was
    // (no R2 key), whatever the profile.
    let core = all_core(
        Toolset::new(Arm::SearchRanked1, None).unwrap(),
        RankConfig::default(),
    );
    let v = call(&core, "x", "explain_query", &json!({"query": "handler"}));
    let r = &v["ok"]["results"]["rank"];
    assert_eq!(r["profile"], json!("open"), "{v}");
    assert_eq!(r["version"], json!("r1"));
    assert_eq!(r["d_max"], json!(1500));
    assert_eq!(
        r["weights"],
        serde_json::to_value(lanternfish_server::rank::R1).unwrap()
    );
    let keys: Vec<&String> = r["weights"].as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 22, "{keys:?}");
    assert!(r["weights"].get("w_dup").is_none() && r["weights"].get("open_corpus").is_none());
}

/// The standalone server's `--rank-*` flags reach the same validation as
/// `[serve.rank]`, before anything is opened.
#[test]
fn standalone_rank_flags_are_validated_at_startup() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let cases: [(&[&str], &str); 10] = [
        // The evaluation variants (design §7.8) need ranked order and the
        // default arm.
        (
            &["--rank-eval-variants", "true", "--rank-enabled", "false"],
            "eval_variants = true needs rank enabled",
        ),
        (
            &["--arm", "search", "--rank-eval-variants", "true"],
            "is a non-default evaluation arm",
        ),
        (
            &["--arm", "search_ranked1", "--rank-enabled", "false"],
            "ranked order disabled",
        ),
        (&["--rank-profile", "open"], "needs open_note"),
        (
            &["--rank-profile", "strict", "--rank-open-note", "x"],
            "only read with profile",
        ),
        (
            &["--rank-default-order", "rank", "--rank-enabled", "false"],
            "needs rank enabled",
        ),
        (
            &["--arm", "search_ranked1", "--backend", "rg"],
            "needs --backend lanternfish",
        ),
        (
            &["--rank-default-order", "rank", "--backend", "zoekt"],
            "--rank-default-order rank needs --backend lanternfish",
        ),
        // A blank note without `open` is refused too (it would log the
        // opt-in as on).
        (
            &["--rank-profile", "strict", "--rank-open-note", " "],
            "only read with profile",
        ),
        (&["--rank-open-note", ""], "only read with profile"),
    ];
    for (args, want) in cases {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-server"))
            .args(["serve", "--listen", "127.0.0.1:0", "--index"])
            .arg(dir.path())
            .arg("--tokens")
            .arg(dir.path().join("tokens.json"))
            .args(args)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}: accepted");
        assert!(err.contains(want), "{args:?}: {err}");
    }
    for bad in [
        &["--rank-profile", "lenient"][..],
        &["--rank-default-order", "best"],
        &["--rank-enabled", "yes"],
        &["--rank-eval-variants", "yes"],
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-server"))
            .args(["serve", "--listen", "127.0.0.1:0", "--index"])
            .arg(dir.path())
            .arg("--tokens")
            .arg(dir.path().join("tokens.json"))
            .args(bad)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{bad:?}: accepted");
    }
}
