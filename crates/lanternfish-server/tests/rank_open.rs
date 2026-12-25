//! Ranked order, phase R2: what `open` reads, across generations
//! (docs/design/ranking.md §2.4, §5.4, §7.3).
//!
//! - **Live refs only** (§7.3, the R2 case): `open`'s duplicate counts,
//!   N, `df` and `avgdl` are functions of the generation's live refs. One
//!   index is built, then updated so that a ref is deleted (its docs stay
//!   in the base segment until the next merge, one of them a copy of a
//!   live blob of another repo) and a path of a live ref is tombstoned
//!   (its doc stays in the base, at that path only); the other is built
//!   from scratch with the same live refs. For a principal who sees every
//!   live ref (`auto` gives `open`), every ranked answer is byte
//!   identical on both (snapshot token and view generation aside), and so
//!   is every group's internal score. The dead docs are heavy in the
//!   query's terms, so counting them would move N, `df`, `avgdl` and a
//!   duplicate count.
//! - **A ranked cursor whose order read `open` inputs resumes only on the
//!   generation that ordered it** (§5.4, the `TODO(R2)` of lane
//!   `search-cursor`): on an opted-in deployment a private-only publish
//!   moves a restricted caller's lease forward, and the cursor is then
//!   refused with `snapshot_expired`; the same flow under `strict`, and a
//!   canonical cursor, carry on.

#[path = "support/corpus.rs"]
mod corpus;

use std::sync::Arc;

use corpus::{RepoSpec, make_corpus, restrict};
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig, RunOpts};
use lanternfish_server::principal::Principal;
use lanternfish_server::rank::{Profile, ProfileSetting, RankConfig, RankOpts};
use lanternfish_server::search_code::{SearchCodeArgs, compile};
use lanternfish_server::snapshot::{CurrentSource, IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use serde_json::{Value, json};

/// A live blob of `r/a`; `r/b`'s deleted ref holds a copy.
const SHARED: &str = "func NewClient() {}\nclient := NewClient()\n";
/// Only on `r/a@main` at a path the update removes.
const TOMBED: &str = "client client client\nclient\nclient handler\nclient\n";

fn specs() -> Vec<RepoSpec> {
    let f = |p: &'static str, c: &str| (p, c.to_string());
    let gone: Vec<(&'static str, String)> = (0..6)
        .map(|i| {
            let p: &'static str = Box::leak(format!("old/client{i}.go").into_boxed_str());
            (p, format!("client {i}\nclient client\nhandler\n"))
        })
        .chain([f("copy/client.go", SHARED)])
        .collect();
    vec![
        (
            "r/a",
            "main",
            vec![
                (
                    "main",
                    vec![
                        f("src/client.go", SHARED),
                        f("src/dead.go", TOMBED),
                        f("docs/client.md", "The client.\n"),
                        f("src/handler.go", "func handler() { client() }\n"),
                    ],
                ),
                // `main` after the update: `src/dead.go` removed.
                (
                    "next",
                    vec![
                        f("src/client.go", SHARED),
                        f("docs/client.md", "The client.\n"),
                        f("src/handler.go", "func handler() { client() }\n"),
                    ],
                ),
            ],
        ),
        (
            "r/b",
            "main",
            vec![
                (
                    "main",
                    vec![
                        f("lib/client.go", "package client\nvar c = client.New()\n"),
                        f("README.md", "client library\n"),
                    ],
                ),
                // Deleted by the update.
                ("gone", gone),
            ],
        ),
    ]
}

/// `m` with `r/a`'s `main` at `next`'s commit and `next` dropped.
fn main_at_next(m: &Manifest) -> Manifest {
    let mut m = m.clone();
    let a = m.repos.iter_mut().find(|r| r.repo_id == "r/a").unwrap();
    let next = a
        .refs
        .iter()
        .find(|r| r.name == "refs/heads/next")
        .unwrap()
        .clone();
    let main = a
        .refs
        .iter_mut()
        .find(|r| r.name == "refs/heads/main")
        .unwrap();
    main.commit = next.commit;
    main.root_tree = next.root_tree;
    restrict(&m, |_, rf| rf != "refs/heads/next")
}

fn no_next(_: &str, rf: &str) -> bool {
    rf != "refs/heads/next"
}

fn live_only(_: &str, rf: &str) -> bool {
    rf != "refs/heads/next" && rf != "refs/heads/gone"
}

struct Pair {
    _dir: tempfile::TempDir,
    /// Built from all refs, then updated: dead docs in the base.
    updated: Arc<SpikeSnapshot>,
    /// Built from the live refs alone.
    fresh: Arc<SpikeSnapshot>,
}

fn pair() -> Pair {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = make_corpus(&dir.path().join("mirrors"), "rankopen", specs());
    let before = restrict(&m, no_next);
    let after = restrict(&main_at_next(&m), live_only);
    let up = dir.path().join("updated");
    std::fs::create_dir_all(&up).unwrap();
    let mut e = SpikeEngine::legacy_d2();
    e.index(&before, &up).unwrap();
    e.update(&after, &up).unwrap();
    let fr = dir.path().join("fresh");
    std::fs::create_dir_all(&fr).unwrap();
    SpikeEngine::legacy_d2().index(&after, &fr).unwrap();
    let updated = Arc::new(SpikeSnapshot::open(&after, &up, 2).unwrap());
    let fresh = Arc::new(SpikeSnapshot::open(&after, &fr, 1).unwrap());
    Pair {
        _dir: dir,
        updated,
        fresh,
    }
}

fn core_on(snap: Arc<dyn IndexSnapshot>) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(snap)),
        Arc::new(AllVisible::new(ManualClock::fixed().now())),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            budgets: Budgets::default().without_wall_time(),
            ..Default::default()
        },
    )
}

fn call(core: &Core, who: &str, args: &Value) -> Value {
    match tools::call(
        core,
        &Principal::user(who),
        "search_code",
        args,
        CancelToken::new(),
    ) {
        Ok(o) => json!({"ok": o.structured}),
        Err(e) => json!({"err": e.to_json()}),
    }
}

/// The answer without what names the index rather than the data.
fn normalized(mut v: Value) -> Value {
    if let Some(o) = v["ok"].as_object_mut() {
        o.remove("snapshot");
        o.remove("generation");
        o.remove("cursor");
    }
    v.as_object_mut().unwrap().remove("text");
    v
}

/// Every group of `who`'s ranked run with its internal score, by name.
fn scored(core: &Core, who: &str, args: &Value, profile: Profile) -> Vec<(String, String, u64)> {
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
                k: None,
                class: c.class,
                line_text: false,
                shown: None,
                cancel: CancelToken::new(),
                per_repo_limit: None,
                post: None,
                rank: Some(RankOpts::new(profile)),
            },
        )
        .unwrap();
    o.groups
        .iter()
        .map(|g| {
            let (repo, rf) = ctx.ref_name(&g.rf);
            (format!("{repo}@{rf}"), g.path.clone(), g.score)
        })
        .collect()
}

fn battery() -> Vec<Value> {
    let mut out = Vec::new();
    for q in [
        json!({"query": "client", "refs": ["refs/**"], "k": null}),
        json!({"query": "client", "k": 2}),
        json!({"query": "client handler", "syntax": "zoekt", "refs": ["refs/**"], "k": null}),
        json!({"query": "client or handler", "syntax": "zoekt", "refs": ["refs/**"], "k": 3}),
        json!({"query": "Client", "case_sensitive": true, "refs": ["refs/**"], "k": null}),
        json!({"query": "e", "refs": ["refs/**"], "k": null}),
        json!({"query": "client", "refs": ["refs/**"], "mode": "files", "per_repo_limit": 1}),
    ] {
        let mut q = q;
        q["order"] = json!("rank");
        out.push(q);
    }
    out
}

#[test]
fn open_reads_live_refs_only() {
    let p = pair();
    // The updated index really keeps the dead docs: every doc of `gone`
    // but the shared copy, and the tombstoned one.
    let (nu, nf) = (
        p.updated.generation().n_docs(),
        p.fresh.generation().n_docs(),
    );
    assert_eq!(nu, nf + 7, "dead docs in the updated base: {nu} vs {nf}");
    // And the live statistics agree.
    let (su, sf) = (
        p.updated.live_stats().unwrap(),
        p.fresh.live_stats().unwrap(),
    );
    assert_eq!((su.n(), su.lines), (sf.n(), sf.lines));
    let (a, b) = (core_on(p.updated.clone()), core_on(p.fresh.clone()));
    let mut moved = 0;
    for q in battery() {
        let va = call(&a, "x", &q);
        assert_eq!(va["ok"]["rank"]["profile"], json!("open"), "{va}");
        assert_eq!(va["ok"]["rank"]["version"], json!("r2"), "{va}");
        assert!(
            !va["ok"]["results"].as_array().unwrap().is_empty(),
            "{q}: {va}"
        );
        assert_eq!(normalized(va), normalized(call(&b, "x", &q)), "{q}");
        let sa = scored(&a, "x", &q, Profile::Open);
        assert_eq!(sa, scored(&b, "x", &q, Profile::Open), "{q}");
        // The `open` scores differ from the `strict` ones (the terms are
        // really read).
        moved += usize::from(sa != scored(&a, "x", &q, Profile::Strict));
    }
    assert!(moved >= 5, "{moved}");
}

// ------------------------------------------------- cursor and generation

/// `bob` sees `r/a` only; `alice` sees everything.
fn vis() -> Arc<dyn Visibility> {
    let now = ManualClock::fixed().now();
    let all: &[&str] = &["*/*"];
    let a: &[&str] = &["r/a"];
    Arc::new(RefSetVisibility::from_rules([("alice", all), ("bob", a)], now).unwrap())
}

fn live_core(src: Arc<CurrentSource>, profile: ProfileSetting) -> Core {
    live_core_eval(src, profile, false)
}

/// [`live_core`], with `rank_eval` served when `eval`.
fn live_core_eval(src: Arc<CurrentSource>, profile: ProfileSetting, eval: bool) -> Core {
    Core::with_config(
        src,
        vis(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            budgets: Budgets::default().without_wall_time(),
            rank: RankConfig {
                profile,
                open_note: (profile == ProfileSetting::Open).then(|| "test".to_string()),
                eval_variants: eval,
                ..RankConfig::default()
            },
            ..Default::default()
        },
    )
}

fn ok(v: &Value) -> &Value {
    v.get("ok").unwrap_or_else(|| panic!("{v}"))
}

fn with_cursor(q: &Value, c: &Value) -> Value {
    let mut q = q.clone();
    q["cursor"] = c.clone();
    q
}

/// Page one for `bob`, a private-only publish (a hidden repo changes),
/// a call that moves bob's lease forward, then page two.
fn resume_after_private_publish(profile: ProfileSetting, order: &str) -> (Value, Value) {
    resume_after_private_publish_with(profile, order, None)
}

/// [`resume_after_private_publish`], with `rank_eval` (served) when
/// `eval` is given.
fn resume_after_private_publish_with(
    profile: ProfileSetting,
    order: &str,
    eval: Option<Value>,
) -> (Value, Value) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = make_corpus(&dir.path().join("mirrors"), "rankcur", specs());
    let first = restrict(&m, no_next);
    // Only r/b (hidden from bob) changes.
    let second = restrict(&m, |_, rf| {
        rf != "refs/heads/next" && rf != "refs/heads/gone"
    });
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    let mut e = SpikeEngine::legacy_d2();
    e.index(&first, &idx).unwrap();
    let src = Arc::new(CurrentSource::open(&idx, None).unwrap());
    let core = live_core_eval(src.clone(), profile, eval.is_some());
    let mut q = json!({"query": "client", "k": 1, "order": order});
    if let Some(e) = eval {
        q["rank_eval"] = e;
    }
    let p1 = call(&core, "bob", &q);
    let cur = ok(&p1)["cursor"].clone();
    assert!(cur.is_string(), "{p1}");
    let tok = ok(&p1)["snapshot"].clone();
    e.update(&second, &idx).unwrap();
    core.refresh(src.as_ref()).unwrap();
    // A call without a token reuses bob's lease (same view generation) and
    // moves its pin forward: the publish was private-only for bob.
    let again = call(&core, "bob", &json!({"query": "client", "k": 1}));
    assert_eq!(ok(&again)["snapshot"], tok, "the lease was not forwarded");
    let p2 = call(&core, "bob", &with_cursor(&q, &cur));
    (p1, p2)
}

#[test]
fn an_open_ranked_cursor_resumes_on_its_own_generation_only() {
    // The opt-in: bob is ranked `open`, and r2's order reads the whole
    // generation, so the forwarded pin cannot resume the order.
    let (p1, p2) = resume_after_private_publish(ProfileSetting::Open, "rank");
    assert_eq!(ok(&p1)["rank"]["profile"], json!("open"));
    assert_eq!(
        p2["err"]["error"]["code"],
        json!("snapshot_expired"),
        "{p2}"
    );
    assert_eq!(p2["err"]["error"]["hint"], json!("repeat without cursor"));
    assert!(
        p2["err"]["error"]["detail"]
            .as_str()
            .unwrap()
            .contains("ranked order"),
        "{p2}"
    );
    // `auto`: bob has something hidden, so `strict`, which reads nothing
    // a forward can change: the cursor carries on.
    let (p1, p2) = resume_after_private_publish(ProfileSetting::Auto, "rank");
    assert_eq!(ok(&p1)["rank"]["profile"], json!("strict"));
    assert_eq!(ok(&p2)["rank"]["profile"], json!("strict"), "{p2}");
    assert_eq!(ok(&p2)["before"], json!(1));
    // Canonical order carries on under the opt-in too.
    let (_, p2) = resume_after_private_publish(ProfileSetting::Open, "canonical");
    assert_eq!(ok(&p2)["before"], json!(1), "{p2}");
}

/// R36: the whole `r1` table (`rank_eval.weights`) reads no `open`-only
/// input, so its `open` cursor binds no generation: on the opt-in, where
/// the default table's `open` cursor is refused after the forward above,
/// `r1`'s carries on, alone and with BM25 alone over it; `r2`'s BM25
/// alone (corpus statistics) is refused as the default table is.
#[test]
fn an_open_r1_cursor_binds_no_generation() {
    for eval in [
        json!({"weights": "r1"}),
        json!({"weights": "r1", "score": "bm25"}),
    ] {
        let (p1, p2) =
            resume_after_private_publish_with(ProfileSetting::Open, "rank", Some(eval.clone()));
        assert_eq!(ok(&p1)["rank"]["profile"], json!("open"), "{p1}");
        assert_eq!(ok(&p1)["rank"]["version"], json!("r1"), "{p1}");
        assert_eq!(ok(&p2)["rank"]["eval"], eval, "{p2}");
        assert_eq!(ok(&p2)["before"], json!(1), "{p2}");
    }
    let (p1, p2) = resume_after_private_publish_with(
        ProfileSetting::Open,
        "rank",
        Some(json!({"score": "bm25"})),
    );
    assert_eq!(ok(&p1)["rank"]["version"], json!("r2"), "{p1}");
    assert_eq!(
        p2["err"]["error"]["code"],
        json!("snapshot_expired"),
        "{p2}"
    );
}

/// R38: the pinned current table (`rank_eval: {"weights": "r2"}`) reads
/// the `open`-only inputs as the unpinned table does, so its `open`
/// cursor binds the generation: on the opt-in, after the forward above,
/// it is refused byte for byte as the unpinned cursor is (alone and with
/// BM25 alone over it, which takes the corpus statistics). Under `auto`
/// bob is `strict` and the pinned cursor carries on as the unpinned one.
#[test]
fn an_open_pinned_r2_cursor_binds_the_generation() {
    let (_, unpinned) = resume_after_private_publish(ProfileSetting::Open, "rank");
    for eval in [
        json!({"weights": "r2"}),
        json!({"weights": "r2", "score": "bm25"}),
    ] {
        let (p1, p2) =
            resume_after_private_publish_with(ProfileSetting::Open, "rank", Some(eval.clone()));
        assert_eq!(
            ok(&p1)["rank"],
            json!({"profile": "open", "version": "r2", "eval": eval}),
            "{p1}"
        );
        assert_eq!(p2, unpinned, "{eval}");
        assert_eq!(
            p2["err"]["error"]["code"],
            json!("snapshot_expired"),
            "{p2}"
        );
    }
    let (u1, u2) = resume_after_private_publish(ProfileSetting::Auto, "rank");
    let (p1, p2) = resume_after_private_publish_with(
        ProfileSetting::Auto,
        "rank",
        Some(json!({"weights": "r2"})),
    );
    assert_eq!(ok(&p1)["rank"]["profile"], json!("strict"), "{p1}");
    assert_eq!(ok(&p2)["before"], json!(1), "{p2}");
    assert_eq!(ok(&p1)["results"], ok(&u1)["results"]);
    assert_eq!(ok(&p2)["results"], ok(&u2)["results"]);
}

#[test]
fn an_open_ranked_cursor_resumes_without_a_publish() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = make_corpus(&dir.path().join("mirrors"), "rankcur2", specs());
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2()
        .index(&restrict(&m, no_next), &idx)
        .unwrap();
    let src = Arc::new(CurrentSource::open(&idx, None).unwrap());
    let core = live_core(src, ProfileSetting::Auto);
    // alice sees everything: `open` under `auto`.
    let q = json!({"query": "client", "refs": ["refs/**"], "k": 2, "order": "rank"});
    let one = call(
        &core,
        "alice",
        &json!({"query": "client", "refs": ["refs/**"], "k": 4,
                                           "order": "rank"}),
    );
    let p1 = call(&core, "alice", &q);
    assert_eq!(ok(&p1)["rank"]["profile"], json!("open"));
    let p2 = call(&core, "alice", &with_cursor(&q, &ok(&p1)["cursor"]));
    let rows = |v: &Value| ok(v)["results"].as_array().unwrap().clone();
    let mut both = rows(&p1);
    both.extend(rows(&p2));
    assert_eq!(both, rows(&one));
}

// ------------------------------------------- the refusal's leak surface

/// What changes between page one and page two.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Publish {
    /// Nothing is published (the refresh still runs).
    Nothing,
    /// The publish deletes `r/b@gone` (hidden from bob).
    DropHidden,
    /// The publish adds `r/b@gone` (hidden from bob).
    AddHidden,
    /// The publish moves `r/a@main` (visible to bob).
    Visible,
}

/// The paged requests: both orders, with and without spans.
fn paged() -> Vec<Value> {
    let mut out = Vec::new();
    for order in ["rank", "canonical"] {
        for spans in [false, true] {
            let mut q = json!({"query": "client", "k": 1, "order": order});
            if spans {
                q["spans"] = json!(true);
            }
            out.push(q);
        }
    }
    out
}

/// Every snapshot and cursor token replaced by its index of first
/// appearance: the transcript keeps which tokens are equal, and nothing
/// random.
fn tokens_numbered(v: Value) -> String {
    let s = serde_json::to_string(&v).unwrap();
    let re = regex::Regex::new(r"lf[sc]1\.[A-Za-z0-9_-]{22}").unwrap();
    let mut seen: Vec<String> = Vec::new();
    re.replace_all(&s, |c: &regex::Captures<'_>| {
        let t = c[0].to_string();
        let i = seen.iter().position(|x| *x == t).unwrap_or_else(|| {
            seen.push(t.clone());
            seen.len() - 1
        });
        format!("{}#{i}", &t[..4])
    })
    .into_owned()
}

fn call_text(core: &Core, who: &str, args: &Value) -> Value {
    match tools::call(
        core,
        &Principal::user(who),
        "search_code",
        args,
        CancelToken::new(),
    ) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

/// Where a transcript starts: `r/b@gone` there (`DropHidden`, `Visible`)
/// or not (`AddHidden`). A publish is always compared with `Nothing` from
/// the same start.
fn start_of(publish: Publish) -> bool {
    publish == Publish::AddHidden
}

/// For `bob` (who sees `r/a` only) under `profile`, from the start
/// `from_live` (`r/b@gone` absent when true): page one of every
/// [`paged`] request, then `publish` and a refresh, then (with
/// `tokenless`) one call of bob's without a token (it reuses his lease
/// and moves its pin forward when his view generation is unchanged), then
/// the next page of each. The whole transcript, tokens numbered; the view
/// `generation` and every other field are kept.
fn transcript(
    profile: ProfileSetting,
    from_live: bool,
    publish: Publish,
    tokenless: bool,
) -> (String, Vec<Value>) {
    if publish != Publish::Nothing {
        assert_eq!(from_live, start_of(publish), "{publish:?}");
    }
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = make_corpus(&dir.path().join("mirrors"), "rankleaksurface", specs());
    let (first, second) = if from_live {
        (restrict(&m, live_only), restrict(&m, no_next))
    } else {
        (restrict(&m, no_next), restrict(&m, live_only))
    };
    let second = match publish {
        Publish::Visible => main_at_next(&m),
        _ => second,
    };
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    let mut e = SpikeEngine::legacy_d2();
    e.index(&first, &idx).unwrap();
    let src = Arc::new(CurrentSource::open(&idx, None).unwrap());
    let core = live_core(src.clone(), profile);
    let mut log = Vec::new();
    let mut firsts = Vec::new();
    for q in paged() {
        let v = call_text(&core, "bob", &q);
        assert!(ok(&v)["cursor"].is_string(), "{v}");
        firsts.push(v.clone());
        log.push(v);
    }
    if publish != Publish::Nothing {
        e.update(&second, &idx).unwrap();
    }
    core.refresh(src.as_ref()).unwrap();
    if tokenless {
        log.push(call_text(&core, "bob", &json!({"query": "client", "k": 1})));
    }
    let mut seconds = Vec::new();
    for (q, p1) in paged().iter().zip(&firsts) {
        let v = call_text(&core, "bob", &with_cursor(q, &ok(p1)["cursor"]));
        seconds.push(v.clone());
        log.push(v);
    }
    (tokens_numbered(Value::Array(log)), seconds)
}

/// Item (a) of the R2 review, pinned: under `auto` and under `strict` a
/// publish that touches only refs hidden from a caller never changes the
/// fate of their cursor. For bob (`r/b` hidden), ranked and canonical,
/// with and without spans, a hidden ref deleted or added between page one
/// and page two gives the byte-identical transcript (pages, the forwarding
/// call, the view generation, which tokens repeat) of the same calls with
/// nothing published. Under `auto` bob is `strict` (something is hidden
/// from him), whose order reads nothing a forward can change.
///
/// Positive control: on the `open` opt-in the same hidden publish refuses
/// exactly bob's ranked cursors (with and without spans), so the
/// comparison would see a refusal.
#[test]
fn a_hidden_only_publish_never_changes_a_cursors_fate_under_auto_or_strict() {
    for profile in [ProfileSetting::Auto, ProfileSetting::Strict] {
        for publish in [Publish::DropHidden, Publish::AddHidden] {
            let from = start_of(publish);
            let (base, pages) = transcript(profile, from, Publish::Nothing, true);
            for p in &pages {
                assert_eq!(ok(p)["before"], json!(1), "{p}");
            }
            assert!(pages.iter().any(|p| ok(p)["rank"]["profile"] == "strict"));
            let (got, _) = transcript(profile, from, publish, true);
            assert_eq!(got, base, "{profile:?} {publish:?}");
        }
    }
    let (_, pages) = transcript(ProfileSetting::Open, false, Publish::DropHidden, true);
    for (q, p) in paged().iter().zip(&pages) {
        if q["order"] == "rank" {
            assert_eq!(
                p["err"]["error"]["code"],
                json!("snapshot_expired"),
                "{q} {p}"
            );
        } else {
            assert_eq!(ok(p)["before"], json!(1), "{q} {p}");
        }
    }
}

/// What the opt-in's refusal needs, so what it tells: a publish that
/// changed nothing the caller sees **and** a call of the caller's own
/// without a token between it and the resume (only that call moves a
/// lease's pin forward; resuming a cursor never does). Without the
/// forwarding call, and after a publish that changes a visible ref (a new
/// view generation: the call opens a new lease and the cursor's lease
/// keeps its pin), the open ranked cursor carries on, spans or not.
#[test]
fn the_opt_in_refusal_needs_a_hidden_only_publish_and_the_callers_own_forward() {
    let (base, pages) = transcript(ProfileSetting::Open, false, Publish::Nothing, true);
    for p in &pages {
        assert_eq!(ok(p)["before"], json!(1), "{p}");
        if p["ok"]["order"] == "rank" {
            assert_eq!(ok(p)["rank"]["profile"], json!("open"), "{p}");
        }
    }
    // No forwarding call: the hidden publish is not seen at all.
    for publish in [Publish::DropHidden, Publish::AddHidden] {
        let from = start_of(publish);
        let (quiet, _) = transcript(ProfileSetting::Open, from, Publish::Nothing, false);
        let (got, _) = transcript(ProfileSetting::Open, from, publish, false);
        assert_eq!(got, quiet, "{publish:?}");
    }
    // A visible publish: every cursor carries on, on its own lease.
    let (got, pages) = transcript(ProfileSetting::Open, false, Publish::Visible, true);
    assert_ne!(got, base, "a visible publish shows (a new view generation)");
    for (q, p) in paged().iter().zip(&pages) {
        assert_eq!(ok(p)["before"], json!(1), "{q} {p}");
    }
    // A hidden-only publish and the forwarding call: refused, spans or not.
    for publish in [Publish::DropHidden, Publish::AddHidden] {
        let (_, pages) = transcript(ProfileSetting::Open, start_of(publish), publish, true);
        for (q, p) in paged().iter().zip(&pages) {
            if q["order"] == "rank" {
                assert_eq!(
                    p["err"]["error"]["code"],
                    json!("snapshot_expired"),
                    "{q} {p}"
                );
                assert_eq!(p["err"]["error"]["hint"], json!("repeat without cursor"));
            } else {
                assert_eq!(ok(p)["before"], json!(1), "{q} {p}");
            }
        }
    }
}
