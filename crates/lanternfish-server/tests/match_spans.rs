//! `search_code`'s `spans` (lane `list-tree-cursor`, web UI roadmap 1.2,
//! web-ui.md Q5): where the matches fall in each shown line, taken from
//! the core's verified match.
//!
//! - **Units.** Byte offsets into the line's text as returned (UTF-8, on
//!   character boundaries), `[start, end)`, sorted and merged where they
//!   overlap or touch: what `web/spans.rs` computes today from the query,
//!   so on whole UTF-8 lines the two agree exactly (the differential test
//!   below). Lines cut at the line budget keep the spans inside the cut.
//! - **Surface.** The default arm's agent transports only, and only when
//!   asked for (`spans: true`); `matches` mode only. Every evaluation arm
//!   and the web UI's calls neither list nor accept nor return them.
//! - Non-UTF-8 lines: end to end below (`invalid_utf8_lines_end_to_end`,
//!   whole and cut), and in the unit tests of `core::lossy_spans`; the
//!   leak suite compares answers with spans against the visible-only
//!   oracle (`leak.rs`), but its fixture corpus has no non-UTF-8 content
//!   line.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/corpus.rs"]
mod corpus;

use std::sync::{Arc, OnceLock};

use corpus::{RepoSpec, build_index, make_corpus, make_corpus_bytes};
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::rank::{ProfileSetting, RankConfig};
use lanternfish_server::snapshot::{IndexSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::AllVisible;
use lanternfish_server::web::spans::Matcher;
use serde_json::{Value, json};

const REPO: &str = "h/acme/spans";

fn files() -> Vec<(&'static str, String)> {
    let long = |pad: usize, tail: &str| format!("needle {}{tail}\n", "x".repeat(pad));
    let mut many = String::new();
    for i in 0..12 {
        many.push_str(&format!("let v{i} = needle(foo, needle);\n"));
    }
    vec![
        (
            "src/a.go",
            "foo bar foo\nnothing here\nxfooy foofoo\n".into(),
        ),
        ("src/b.go", "foobar\nbarfoo\nfoo_bar_baz\n".into()),
        (
            "src/utf.txt",
            "héllo wörld\nWÖRLD wörld world\nnaïve needle ünïcode\n".into(),
        ),
        // Line budget 512: the second needle lies past the cut; the third
        // line's needle straddles it.
        (
            "src/cut.txt",
            format!(
                "{}{}{}needle\n",
                long(505, "needle tail"),
                long(1, "needle"),
                "y".repeat(509)
            ),
        ),
        ("src/many.rs", many),
        ("docs/needle.md", "A needle, a NEEDLE, needles.\n".into()),
    ]
}

fn specs() -> Vec<RepoSpec> {
    vec![(REPO, "main", vec![("main", files())])]
}

struct Fx {
    _dir: tempfile::TempDir,
    snap: Arc<dyn IndexSnapshot>,
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = make_corpus(&dir.path().join("mirrors"), "spans", specs());
        let snap = build_index(&m, &dir.path().join("idx"));
        Fx { _dir: dir, snap }
    })
}

fn core_with(arm: Arm, budgets: Budgets) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        Arc::new(AllVisible::new(ManualClock::fixed().now())),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(arm, None).unwrap(),
            budgets: budgets.without_wall_time(),
            rank: RankConfig {
                profile: ProfileSetting::Strict,
                ..RankConfig::default()
            },
            ..Default::default()
        },
    )
}

fn call_as(core: &Core, tool: &str, args: &Value, ui: bool) -> Value {
    match tools::call_as(
        core,
        &Principal::user("alice"),
        tool,
        args,
        CancelToken::new(),
        ui,
    ) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

fn call(core: &Core, args: &Value) -> Value {
    call_as(core, "search_code", args, false)
}

fn ok(v: &Value) -> &Value {
    assert!(v.get("ok").is_some(), "{v}");
    &v["ok"]
}

fn code(v: &Value) -> &str {
    v["err"]["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("{v}"))
}

fn rows(v: &Value) -> Vec<Value> {
    ok(v)["results"].as_array().unwrap().clone()
}

fn with(a: &Value, extra: Value) -> Value {
    let mut x = a.clone();
    for (k, v) in extra.as_object().unwrap() {
        x[k] = v.clone();
    }
    x
}

/// `(line text, spans)` of every shown line of `path`.
fn line_spans(v: &Value, path: &str) -> Vec<(String, Vec<(usize, usize)>)> {
    let r = rows(v)
        .into_iter()
        .find(|r| r["path"] == path)
        .unwrap_or_else(|| panic!("no row {path}: {v}"));
    let lines = r["lines"].as_array().unwrap();
    let spans = r["spans"].as_array().unwrap_or_else(|| panic!("{r}"));
    assert_eq!(lines.len(), spans.len(), "{r}");
    lines
        .iter()
        .zip(spans)
        .map(|(l, s)| {
            let sp = s
                .as_array()
                .unwrap()
                .iter()
                .map(|p| {
                    (
                        p[0].as_u64().unwrap() as usize,
                        p[1].as_u64().unwrap() as usize,
                    )
                })
                .collect();
            (l[1].as_str().unwrap().to_string(), sp)
        })
        .collect()
}

fn marked(text: &str, spans: &[(usize, usize)]) -> Vec<String> {
    spans.iter().map(|&(s, e)| text[s..e].to_string()).collect()
}

/// The searches of the differential test: literals, regexes, case,
/// alternations, negations and path filters.
fn battery() -> Vec<Value> {
    let mut v = Vec::new();
    for (q, re, cs) in [
        ("foo", false, true),
        ("needle", false, false),
        ("NEEDLE", false, true),
        ("foo|bar", true, true),
        ("o+", true, true),
        ("w..rld", true, true),
        ("h.", true, true),
        ("[a-z]+", true, false),
        ("^foo", true, true),
        ("foo$", true, true),
        ("\\bneedle\\b", true, true),
    ] {
        v.push(json!({"query": q, "regex": re, "case_sensitive": cs}));
    }
    for z in [
        "foo or bar",
        "foo -nothing",
        "foo or oob",
        "needle file:\\.rs$",
        "case:yes needle -NEEDLE",
        "(foo bar) or needle",
    ] {
        v.push(json!({"query": z, "syntax": "zoekt"}));
    }
    v
}

/// On whole UTF-8 lines the core's spans are exactly the UI's recompute
/// (`web/spans.rs`, which this lane does not change): the same atoms,
/// matched the same way, merged the same way.
#[test]
fn spans_equal_the_uis_recompute_on_whole_lines() {
    let c = core_with(Arm::Default, Budgets::default());
    let mut checked = 0;
    for a in battery() {
        let a = with(&a, json!({"k": null, "refs": ["refs/heads/*"]}));
        let v = call(&c, &with(&a, json!({"spans": true})));
        let m = Matcher::for_search(&a).unwrap_or_else(|| panic!("{a}"));
        for r in rows(&v) {
            let path = r["path"].as_str().unwrap();
            for (text, spans) in line_spans(&v, path) {
                if path == "src/cut.txt" {
                    continue;
                }
                assert_eq!(spans, m.spans(&text), "{a} {path} {text:?}");
                checked += 1;
            }
        }
        // Spans add a field and change nothing else.
        let plain = call(&c, &a);
        let mut stripped = ok(&v).clone();
        for r in stripped["results"].as_array_mut().unwrap() {
            r.as_object_mut().unwrap().remove("spans");
        }
        stripped["snapshot"] = ok(&plain)["snapshot"].clone();
        assert_eq!(&stripped, ok(&plain), "{a}");
        assert_eq!(
            v["text"]
                .as_str()
                .unwrap()
                .replace(ok(&v)["snapshot"].as_str().unwrap(), "T"),
            plain["text"]
                .as_str()
                .unwrap()
                .replace(ok(&plain)["snapshot"].as_str().unwrap(), "T"),
            "{a}: the concise text is unchanged"
        );
    }
    assert!(checked > 40, "{checked}");
}

#[test]
fn spans_for_the_reviewed_cases() {
    let c = core_with(Arm::Default, Budgets::default());
    let s = |a: Value, path: &str| line_spans(&call(&c, &with(&a, json!({"spans": true}))), path);
    // Several matches in one line, in order.
    let a = s(json!({"query": "foo", "case_sensitive": true}), "src/a.go");
    assert_eq!(a[0].1, vec![(0, 3), (8, 11)]);
    assert_eq!(marked(&a[1].0, &a[1].1), vec!["foo", "foofoo"]);
    assert_eq!(a[1].1, vec![(1, 4), (6, 12)], "touching matches merge");
    // Overlapping atoms merge; touching atoms merge.
    let o = s(
        json!({"query": "foo or oob", "syntax": "zoekt"}),
        "src/b.go",
    );
    assert_eq!(marked(&o[0].0, &o[0].1), vec!["foob"]);
    let t = s(
        json!({"query": "foo or bar", "syntax": "zoekt"}),
        "src/b.go",
    );
    assert_eq!(marked(&t[0].0, &t[0].1), vec!["foobar"]);
    assert_eq!(marked(&t[2].0, &t[2].1), vec!["foo", "bar"]);
    // A negated atom is never marked.
    let n = s(
        json!({"query": "case:yes needle -NEEDLE", "syntax": "zoekt"}),
        "src/many.rs",
    );
    assert!(
        n.iter()
            .all(|(t, sp)| marked(t, sp) == vec!["needle", "needle"])
    );
    // Multi-byte characters: a byte regex that takes half of `ö` or `é`
    // marks the whole character; offsets are UTF-8 bytes of the text.
    let u = s(
        json!({"query": "w..rld", "regex": true, "case_sensitive": true}),
        "src/utf.txt",
    );
    assert_eq!(u[0].0, "héllo wörld");
    assert_eq!(u[0].1, vec![(7, 13)]);
    assert_eq!(marked(&u[0].0, &u[0].1), vec!["wörld"]);
    let h = s(
        json!({"query": "h.", "regex": true, "case_sensitive": true}),
        "src/utf.txt",
    );
    assert_eq!(marked(&h[0].0, &h[0].1), vec!["hé"]);
    // Case-insensitive matching is ASCII (`(?i-u)`): `WÖRLD` is not
    // `wörld`, `world` is.
    let w = s(
        json!({"query": "world", "case_sensitive": false}),
        "src/utf.txt",
    );
    assert_eq!(w.len(), 1);
    assert_eq!(marked(&w[0].0, &w[0].1), vec!["world"]);
    // Cut lines: spans stay inside the text; a match past the cut is
    // dropped; one across it is clipped at it.
    let cut = s(
        json!({"query": "needle", "case_sensitive": true}),
        "src/cut.txt",
    );
    assert_eq!(cut.len(), 3);
    assert_eq!(cut[0].0.len(), 512);
    assert_eq!(cut[0].1, vec![(0, 6)], "{:?}", cut[0]);
    assert_eq!(marked(&cut[1].0, &cut[1].1), vec!["needle", "needle"]);
    assert_eq!(cut[2].1, vec![(509, 512)]);
    for (t, sp) in &cut {
        assert!(sp.iter().all(|&(a, b)| a < b && b <= t.len()));
    }
    // A pattern that can match the empty string is refused, so every
    // matched line has a span within its uncut text.
    let e = call(&c, &json!({"query": "x*", "regex": true, "spans": true}));
    assert_eq!(code(&e), "invalid_query", "{e}");
    // `lines_per_file`: one list per shown line.
    let lp = s(
        json!({"query": "needle", "lines_per_file": 2}),
        "src/many.rs",
    );
    assert_eq!(lp.len(), 2);
    // Context lines carry none: `spans` is parallel to `lines` only.
    let cx = call(
        &c,
        &json!({"query": "nothing", "context": 1, "spans": true}),
    );
    let r = &rows(&cx)[0];
    assert!(!r["context"].as_array().unwrap().is_empty(), "{r}");
    assert_eq!(r["spans"].as_array().unwrap().len(), 1, "{r}");
}

#[test]
fn ranked_and_paged_answers_carry_the_same_spans() {
    let c = core_with(Arm::Default, Budgets::default());
    let a = json!({"query": "needle", "spans": true, "k": null});
    let canon = rows(&call(&c, &a));
    let ranked = rows(&call(&c, &with(&a, json!({"order": "rank"}))));
    assert_eq!(ranked.len(), canon.len());
    for r in &ranked {
        let mut r = r.clone();
        r.as_object_mut().unwrap().remove("category");
        assert!(canon.contains(&r), "{r}");
    }
    // Pages under a small cap concatenate to the whole answer, spans
    // included.
    let small = core_with(
        Arm::Default,
        Budgets {
            response_bytes: 700,
            ..Budgets::default()
        },
    );
    for order in ["canonical", "rank"] {
        let whole = rows(&call(&c, &with(&a, json!({"order": order}))));
        let mut args = with(&a, json!({"k": 2, "order": order}));
        let mut got = Vec::new();
        let mut pages = 0;
        loop {
            let v = call(&small, &args);
            got.extend(rows(&v));
            pages += 1;
            match ok(&v).get("cursor") {
                Some(cur) => args["cursor"] = cur.clone(),
                None => break,
            }
        }
        assert!(pages > 2, "{pages}");
        assert_eq!(got, whole, "{order}");
        // `spans` is bound by the cursor: a page asked without it is the
        // owner's invalid_argument.
        let first = call(&small, &with(&a, json!({"k": 1, "order": order})));
        let cur = ok(&first)["cursor"].clone();
        let mut x = with(&a, json!({"k": 1, "order": order, "cursor": cur}));
        x.as_object_mut().unwrap().remove("spans");
        assert_eq!(code(&call(&small, &x)), "invalid_argument");
    }
}

#[test]
fn spans_are_refused_where_they_are_not_offered() {
    let def = core_with(Arm::Default, Budgets::default());
    let d = def
        .toolset()
        .definitions()
        .into_iter()
        .find(|d| d["name"] == "search_code")
        .unwrap();
    assert!(d["inputSchema"]["properties"].get("spans").is_some());
    let a = json!({"query": "needle"});
    // Without `spans` (or false, or null) the answer is the one it was.
    let plain = call(&def, &a);
    assert!(rows(&plain).iter().all(|r| r.get("spans").is_none()));
    for x in [json!(false), json!(null)] {
        let v = call(&def, &with(&a, json!({"spans": x})));
        assert_eq!(rows(&v), rows(&plain), "{x}");
    }
    // Only `matches` mode, and only a boolean.
    for mode in ["files", "repo_counts"] {
        let v = call(&def, &with(&a, json!({"spans": true, "mode": mode})));
        assert_eq!(code(&v), "invalid_query", "{v}");
    }
    let v = call(&def, &with(&a, json!({"spans": "yes"})));
    assert_eq!(code(&v), "invalid_argument", "{v}");
    // `explain_query` takes none, and the web UI's calls send none yet
    // (TODO(web) in tools.rs): both refuse it as an unknown field.
    let unknown = |v: &Value| {
        assert_eq!(code(v), "invalid_argument", "{v}");
        assert!(
            v["err"]["error"]["detail"]
                .as_str()
                .unwrap()
                .starts_with("unknown field `spans`"),
            "{v}"
        );
    };
    unknown(&call_as(
        &def,
        "explain_query",
        &with(&a, json!({"spans": true})),
        false,
    ));
    unknown(&call_as(
        &def,
        "search_code",
        &with(&a, json!({"spans": true})),
        true,
    ));
    // The evaluation arms neither list nor accept it, and answer as before.
    for arm in [Arm::Search, Arm::SearchRanked1] {
        let c = core_with(arm, Budgets::default());
        for d in c.toolset().definitions() {
            assert!(
                d["inputSchema"]["properties"].get("spans").is_none(),
                "{arm:?} {d}"
            );
        }
        for ui in [false, true] {
            unknown(&call_as(
                &c,
                "search_code",
                &with(&a, json!({"spans": true})),
                ui,
            ));
            let v = call_as(&c, "search_code", &a, ui);
            assert!(rows(&v).iter().all(|r| r.get("spans").is_none()), "{v}");
        }
    }
}

/// Lines that are not UTF-8, end to end through `search_code`: the text is
/// `String::from_utf8_lossy` of the raw line, and the spans are the raw
/// matches of the same byte regex mapped by `core::lossy_spans` (each
/// invalid sequence one U+FFFD, a match ending inside one covering it) and
/// clipped at the line's cut, under the default line budget and a small
/// one that cuts every line.
#[test]
fn invalid_utf8_lines_end_to_end() {
    use lanternfish_server::core::lossy_spans;
    let lines: [&[u8]; 4] = [
        b"caf\xe9 needle \xff\xfe needle",
        b"\xe2\x82needle\xe2\x82\xac needle \xc3",
        b"x\xf0\x9f\x98 needle\xed\xa0\x80needle needle",
        b"needle needle needle needle \xff needle",
    ];
    let mut body = Vec::new();
    for l in lines {
        body.extend_from_slice(l);
        body.push(b'\n');
    }
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = make_corpus_bytes(
        &dir.path().join("mirrors"),
        "spans-bytes",
        vec![(
            "h/acme/bytes",
            "main",
            vec![("main", vec![("bad.txt", body)])],
        )],
    );
    let snap = build_index(&m, &dir.path().join("idx"));
    let mut checked = 0;
    for line_bytes in [512, 20, 9] {
        let core = Core::with_config(
            Arc::new(StaticSource::new(snap.clone())),
            Arc::new(AllVisible::new(ManualClock::fixed().now())),
            Arc::new(ManualClock::fixed()),
            CoreConfig {
                toolset: Toolset::new(Arm::Default, None).unwrap(),
                budgets: Budgets {
                    line_bytes,
                    ..Budgets::default()
                }
                .without_wall_time(),
                ..Default::default()
            },
        );
        // A literal, and byte regexes whose matches end or start inside an
        // invalid sequence or a character.
        for (q, re, rx) in [
            ("needle", false, "needle"),
            ("needle .", true, "needle ."),
            (".needle", true, ".needle"),
            ("e...n", true, "e...n"),
        ] {
            let v = call(
                &core,
                &json!({"query": q, "regex": re, "case_sensitive": true, "spans": true}),
            );
            let rx = regex::bytes::Regex::new(&format!("(?-u){rx}")).unwrap();
            let got = line_spans(&v, "bad.txt");
            let row = &rows(&v)[0];
            let numbers: Vec<usize> = row["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l[0].as_u64().unwrap() as usize)
                .collect();
            let want_lines: Vec<usize> = (1..=lines.len())
                .filter(|n| rx.is_match(lines[n - 1]))
                .collect();
            assert_eq!(numbers, want_lines, "{q} {v}");
            for ((text, spans), n) in got.iter().zip(&numbers) {
                let raw = lines[n - 1];
                let found: Vec<std::ops::Range<usize>> =
                    rx.find_iter(raw).map(|m| m.range()).collect();
                let (lossy, all) = lossy_spans(raw, &found);
                let mut shown = line_bytes.min(lossy.len());
                while !lossy.is_char_boundary(shown) {
                    shown -= 1;
                }
                assert_eq!(text, &lossy[..shown], "{q} line {n}");
                let want: Vec<(usize, usize)> = all
                    .iter()
                    .filter(|(s, _)| *s < shown)
                    .map(|&(s, e)| (s, e.min(shown)))
                    .collect();
                assert_eq!(spans, &want, "{q} line {n} budget {line_bytes}");
                for &(s, e) in spans {
                    assert!(s < e && text.is_char_boundary(s) && text.is_char_boundary(e));
                }
                checked += usize::from(!raw.is_ascii() && !spans.is_empty());
                // A match ending inside an invalid sequence marks its whole
                // replacement character.
                if line_bytes == 512 && q == "needle ." && *n == 1 {
                    assert_eq!(marked(text, spans), vec!["needle \u{FFFD}"]);
                }
            }
        }
    }
    assert!(checked > 0);
}

// ------------------------------------------------- spans and ranking R2

/// A Go blob defining `NewClient`, held by three repos (the duplicate
/// term), on a nav-built index (the definition term).
const R2_SHARED: &str = "package a\n\nfunc NewClient() {}\n\nvar client = NewClient()\n";

fn r2_specs() -> Vec<RepoSpec> {
    let f = |p: &'static str, c: &str| (p, c.to_string());
    vec![
        (
            "r/a",
            "main",
            vec![(
                "main",
                vec![
                    f("src/client.go", R2_SHARED),
                    f("docs/client.md", "The client: NewClient.\nclient client\n"),
                    f(
                        "tests/client_test.go",
                        "package a\n\nfunc TestClient() { NewClient() }\n",
                    ),
                    f("src/use.go", "package a\n\nvar c = NewClient()\nc.Dial()\n"),
                ],
            )],
        ),
        (
            "r/b",
            "main",
            vec![(
                "main",
                vec![
                    f("vendor/a/client.go", R2_SHARED),
                    f("lib/b.go", "package b\n\nvar client = 1\n"),
                ],
            )],
        ),
        (
            "r/c",
            "main",
            vec![(
                "main",
                vec![
                    f("third/client.go", R2_SHARED),
                    f(
                        "src/lib.rs",
                        "pub struct Client {}\nfn new_client() -> Client {}\n",
                    ),
                ],
            )],
        ),
    ]
}

fn r2fx() -> &'static Fx {
    use lanternfish_core::Engine;
    use lanternfish_index::SpikeEngine;
    use lanternfish_index::nav::NavBuild;
    use lanternfish_server::snapshot::SpikeSnapshot;
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = make_corpus(&dir.path().join("mirrors"), "spansr2", r2_specs());
        let idx = dir.path().join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        let nb = NavBuild::in_process();
        let scheme = nb.scheme();
        SpikeEngine::legacy_d2()
            .with_nav(nb)
            .index(&m, &idx)
            .unwrap();
        let snap = SpikeSnapshot::open(&m, &idx, 1)
            .unwrap()
            .with_nav(scheme)
            .unwrap();
        assert!(snap.nav_available());
        Fx {
            _dir: dir,
            snap: Arc::new(snap),
        }
    })
}

/// The default arm on [`r2fx`] with the evaluation variants on; every
/// caller sees every ref, so `auto` resolves to `open`.
fn r2_core(arm: Arm, profile: ProfileSetting, budgets: Budgets) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(r2fx().snap.clone())),
        Arc::new(AllVisible::new(ManualClock::fixed().now())),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(arm, None).unwrap(),
            budgets: budgets.without_wall_time(),
            rank: RankConfig {
                profile,
                eval_variants: true,
                ..RankConfig::default()
            },
            ..Default::default()
        },
    )
}

fn r2_queries() -> Vec<Value> {
    let mut v = Vec::new();
    for q in [
        json!({"query": "NewClient", "case_sensitive": true}),
        json!({"query": "client"}),
        json!({"query": "client or Dial", "syntax": "zoekt"}),
        json!({"query": "client -package", "syntax": "zoekt", "lines_per_file": 1}),
        json!({"query": "client", "per_repo_limit": 1}),
        json!({"query": "client", "k": 3}),
    ] {
        v.push(with(
            &json!({"order": "rank", "refs": ["refs/**"], "k": null}),
            q,
        ));
    }
    v
}

/// The evaluation variants the R2 terms add, the full table, BM25 alone
/// and a forced `strict`.
fn r2_variants() -> Vec<Option<Value>> {
    vec![
        None,
        Some(json!({"score": "no_duplicates"})),
        Some(json!({"score": "no_corpus_stats"})),
        Some(json!({"score": "no_definition"})),
        Some(json!({"score": "bm25"})),
        Some(json!({"profile": "strict"})),
    ]
}

/// A shown line's text and spans.
type Shown = (String, Vec<(usize, usize)>);

/// A ranked group: `repo@ref:path`, score, lines, spans.
type RunGroup = (
    String,
    u64,
    Vec<(u64, String)>,
    Option<Vec<Vec<(usize, usize)>>>,
);

/// `(repo@ref:path) -> [(line text, spans)]` of an answer with spans.
fn spans_by_row(v: &Value) -> std::collections::BTreeMap<String, Vec<Shown>> {
    rows(v)
        .iter()
        .map(|r| {
            let key = format!(
                "{}@{}:{}",
                r["repo"].as_str().unwrap(),
                r["ref"].as_str().unwrap(),
                r["path"].as_str().unwrap()
            );
            let p = r["path"].as_str().unwrap();
            // `line_spans` finds the row by path; paths are unique per
            // repo here, and the rows of one path agree (one blob).
            (key, line_spans(v, p))
        })
        .collect()
}

/// R2 ranked answers with `spans: true`, under `strict` and `open` and
/// every R2 evaluation variant: the same rows in the same order as
/// without spans (the answer gains the field and nothing else), and the
/// spans are the UI's recompute of each shown line, the same in every
/// profile and variant (the order never touches them).
#[test]
fn r2_ranked_answers_are_the_same_with_and_without_spans() {
    let canon = r2_core(Arm::Default, ProfileSetting::Auto, Budgets::default());
    let mut checked = 0;
    for (setting, profile) in [
        (ProfileSetting::Strict, "strict"),
        (ProfileSetting::Auto, "open"),
    ] {
        let c = r2_core(Arm::Default, setting, Budgets::default());
        for q in r2_queries() {
            let m = Matcher::for_search(&q).unwrap_or_else(|| panic!("{q}"));
            let mut canon_q = q.clone();
            canon_q["order"] = json!("canonical");
            canon_q.as_object_mut().unwrap().remove("per_repo_limit");
            canon_q["k"] = Value::Null;
            let want = spans_by_row(&call(&canon, &with(&canon_q, json!({"spans": true}))));
            for e in r2_variants() {
                let a = match &e {
                    Some(e) => with(&q, json!({"rank_eval": e})),
                    None => q.clone(),
                };
                if setting == ProfileSetting::Strict
                    && e.as_ref().is_some_and(|e| e.get("profile").is_some())
                {
                    continue;
                }
                let plain = call(&c, &a);
                let v = call(&c, &with(&a, json!({"spans": true})));
                let forced = e.as_ref().is_some_and(|e| e.get("profile").is_some());
                assert_eq!(
                    ok(&v)["rank"]["profile"],
                    json!(if forced { "strict" } else { profile }),
                    "{a}"
                );
                assert_eq!(ok(&v)["rank"]["version"], json!("r2"), "{a}");
                assert!(!rows(&v).is_empty(), "{a}");
                let mut stripped = ok(&v).clone();
                for r in stripped["results"].as_array_mut().unwrap() {
                    assert!(r.get("spans").is_some(), "{a}: {r}");
                    r.as_object_mut().unwrap().remove("spans");
                }
                // Snapshot and cursor tokens are random per lease and per
                // page; a cursor is there on both or neither.
                let tokens = |v: &Value| {
                    let mut t = v["text"]
                        .as_str()
                        .unwrap()
                        .replace(ok(v)["snapshot"].as_str().unwrap(), "T");
                    if let Some(c) = ok(v)["cursor"].as_str() {
                        t = t.replace(c, "C");
                    }
                    t
                };
                assert_eq!(tokens(&v), tokens(&plain), "{a}");
                stripped["snapshot"] = ok(&plain)["snapshot"].clone();
                if let Some(c) = ok(&plain).get("cursor") {
                    assert!(stripped.get("cursor").is_some(), "{a}");
                    stripped["cursor"] = c.clone();
                }
                assert_eq!(&stripped, ok(&plain), "{a}");
                for (key, lines) in spans_by_row(&v) {
                    let all = &want[&key];
                    assert_eq!(&lines[..], &all[..lines.len()], "{a} {key}");
                    for (text, spans) in &lines {
                        assert_eq!(spans, &m.spans(text), "{a} {key} {text:?}");
                        checked += 1;
                    }
                }
            }
        }
    }
    assert!(checked > 200, "{checked}");
}

/// Every group of a ranked run with its score, lines and spans.
fn r2_run(
    rank: lanternfish_server::rank::RankOpts,
    q: &Value,
    spans: Option<usize>,
) -> Vec<RunGroup> {
    use lanternfish_server::core::RunOpts;
    use lanternfish_server::search_code::{SearchCodeArgs, compile};
    let c = r2_core(Arm::Default, ProfileSetting::Auto, Budgets::default());
    let a: SearchCodeArgs = serde_json::from_value(q.clone()).unwrap();
    let cp = compile(&a).unwrap();
    let ctx = c.begin(&Principal::user("alice"), None).unwrap();
    let scope = ctx
        .scope_where(None, a.refs.as_deref(), &|r| cp.program.repo_may_pass(r))
        .unwrap();
    let opts = RunOpts {
        k: None,
        class: cp.class,
        line_text: true,
        shown: None,
        cancel: CancelToken::new(),
        per_repo_limit: None,
        post: None,
        rank: Some(rank),
    };
    let o = match spans {
        Some(n) => ctx.run_spans(&cp.program, &scope, &opts, Some(n)),
        None => ctx.run(&cp.program, &scope, &opts),
    }
    .unwrap();
    o.groups
        .iter()
        .map(|g| {
            let (repo, rf) = ctx.ref_name(&g.rf);
            (
                format!("{repo}@{rf}:{}", g.path),
                g.score,
                g.lines.iter().map(|(n, t)| (n, t.to_string())).collect(),
                g.spans.as_ref().map(|s| s.iter().collect()),
            )
        })
        .collect()
}

/// The definition term reads navigation data and spans read the
/// verifier: neither changes the other's output. Through the core, under
/// `strict` and `open`, with the full table and each R2 term zeroed: the
/// groups, their order, scores and lines are the same with and without
/// spans, and the spans are the same whatever the table. Positive
/// controls: the definition term really adds `w_def` to
/// `src/client.go`, and the `open` terms really move scores.
#[test]
fn r2_definition_term_and_spans_are_independent() {
    use lanternfish_server::rank::{EvalVariant, Profile, RankOpts};
    let variant = |s: &str| -> EvalVariant { serde_json::from_value(json!({"score": s})).unwrap() };
    let q = json!({"query": "NewClient", "case_sensitive": true, "refs": ["refs/**"]});
    let mut by_table = Vec::new();
    for profile in [Profile::Strict, Profile::Open] {
        let tables = [
            ("full", RankOpts::new(profile)),
            (
                "no_definition",
                RankOpts::with_eval(profile, variant("no_definition")),
            ),
            (
                "no_duplicates",
                RankOpts::with_eval(profile, variant("no_duplicates")),
            ),
            (
                "no_corpus_stats",
                RankOpts::with_eval(profile, variant("no_corpus_stats")),
            ),
        ];
        for (name, t) in tables {
            let plain = r2_run(t, &q, None);
            let sp = r2_run(t, &q, Some(usize::MAX));
            assert!(plain.len() >= 6, "{plain:?}");
            for (x, y) in plain.iter().zip(&sp) {
                assert_eq!((&x.0, x.1, &x.2), (&y.0, y.1, &y.2), "{profile:?} {name}");
                assert!(x.3.is_none());
                assert_eq!(y.3.as_ref().map(Vec::len), Some(y.2.len()));
            }
            assert_eq!(plain.len(), sp.len());
            by_table.push((profile, name, sp));
        }
    }
    let spans_of = |g: &[RunGroup]| {
        let mut s: Vec<_> = g.iter().map(|x| (x.0.clone(), x.3.clone())).collect();
        s.sort();
        s
    };
    let score_of = |profile: Profile, name: &str, key: &str| -> u64 {
        let g = &by_table
            .iter()
            .find(|(p, n, _)| *p == profile && *n == name)
            .unwrap()
            .2;
        g.iter().find(|x| x.0 == key).unwrap().1
    };
    let first = spans_of(&by_table[0].2);
    for (p, n, g) in &by_table {
        assert_eq!(spans_of(g), first, "{p:?} {n}");
    }
    let w_def = RankOpts::new(Profile::Strict).weights.w_def;
    assert!(w_def > 0);
    for profile in [Profile::Strict, Profile::Open] {
        let key = "r/a@refs/heads/main:src/client.go";
        assert_eq!(
            score_of(profile, "full", key) - score_of(profile, "no_definition", key),
            w_def,
            "{profile:?}"
        );
    }
    let key = "r/a@refs/heads/main:src/client.go";
    assert_ne!(
        score_of(Profile::Open, "full", key),
        score_of(Profile::Strict, "full", key)
    );
    assert_ne!(
        score_of(Profile::Open, "full", key),
        score_of(Profile::Open, "no_duplicates", key)
    );
    assert_ne!(
        score_of(Profile::Open, "full", key),
        score_of(Profile::Open, "no_corpus_stats", key)
    );
}

/// Pages of a ranked spans answer under `open` (R2's duplicate,
/// corpus-statistics and definition terms live), and of each R2 variant,
/// concatenate to the one-page answer, spans included; the cursor binds
/// `spans` both ways.
#[test]
fn r2_ranked_spans_pages_concatenate_and_bind_spans() {
    let whole_core = r2_core(Arm::Default, ProfileSetting::Auto, Budgets::default());
    let small = r2_core(
        Arm::Default,
        ProfileSetting::Auto,
        Budgets {
            response_bytes: 900,
            ..Budgets::default()
        },
    );
    let base = json!({"query": "client", "order": "rank", "refs": ["refs/**"], "spans": true});
    for e in [
        None,
        Some(json!({"score": "no_duplicates"})),
        Some(json!({"score": "no_corpus_stats"})),
        Some(json!({"score": "no_definition"})),
    ] {
        let a = match &e {
            Some(e) => with(&base, json!({"rank_eval": e})),
            None => base.clone(),
        };
        let whole = call(&whole_core, &with(&a, json!({"k": null})));
        assert_eq!(ok(&whole)["rank"]["profile"], json!("open"), "{whole}");
        let whole = rows(&whole);
        let mut args = with(&a, json!({"k": 2}));
        let mut got = Vec::new();
        let mut pages = 0;
        loop {
            let v = call(&small, &args);
            assert_eq!(ok(&v)["rank"]["profile"], json!("open"), "{v}");
            got.extend(rows(&v));
            pages += 1;
            match ok(&v).get("cursor") {
                Some(cur) => args["cursor"] = cur.clone(),
                None => break,
            }
        }
        assert!(pages > 2, "{a}: {pages}");
        assert_eq!(got, whole, "{a}");
        // The digest binds `spans`: a later page asked without it, or a
        // spans page after a cursor minted without, is the owner's
        // invalid_argument.
        let first = call(&small, &with(&a, json!({"k": 1})));
        let mut x = with(&a, json!({"k": 1, "cursor": ok(&first)["cursor"].clone()}));
        x.as_object_mut().unwrap().remove("spans");
        assert_eq!(code(&call(&small, &x)), "invalid_argument", "{a}");
        let mut np = with(&a, json!({"k": 1}));
        np.as_object_mut().unwrap().remove("spans");
        let first = call(&small, &np);
        let y = with(&a, json!({"k": 1, "cursor": ok(&first)["cursor"].clone()}));
        assert_eq!(code(&call(&small, &y)), "invalid_argument", "{a}");
    }
}

/// The frozen arms, on the nav-built, duplicated fixture: `spans` on
/// `search_code` and `cursor` on `list_tree` are refused exactly as any
/// unknown argument is (name aside), and `search_ranked1` ranks with
/// `r1`, the same rows in both profiles (no `open` input, no definition
/// term).
#[test]
fn frozen_arms_refuse_spans_and_list_tree_cursor_as_unknown_arguments() {
    let same_as_unknown = |c: &Core, tool: &str, args: &Value, name: &str, ui: bool| {
        let got = call_as(c, tool, args, ui);
        let mut other = args.clone();
        let v = other.as_object_mut().unwrap().remove(name).unwrap();
        other["zz_unknown"] = v;
        let want = call_as(c, tool, &other, ui);
        assert_eq!(code(&got), "invalid_argument", "{got}");
        let d = got["err"]["error"]["detail"].as_str().unwrap();
        assert!(d.starts_with(&format!("unknown field `{name}`")), "{got}");
        assert_eq!(
            d.replace(name, "zz_unknown"),
            want["err"]["error"]["detail"].as_str().unwrap(),
            "{tool} {name}"
        );
        assert_eq!(got["err"]["error"]["hint"], want["err"]["error"]["hint"]);
        assert_eq!(
            got["text"].as_str().unwrap().replace(name, "zz_unknown"),
            want["text"].as_str().unwrap()
        );
    };
    for arm in [Arm::Search, Arm::SearchRanked1] {
        for profile in [ProfileSetting::Strict, ProfileSetting::Auto] {
            let c = r2_core(arm, profile, Budgets::default());
            for ui in [false, true] {
                same_as_unknown(
                    &c,
                    "search_code",
                    &json!({"query": "client", "spans": true}),
                    "spans",
                    ui,
                );
                same_as_unknown(
                    &c,
                    "list_tree",
                    &json!({"repo": "r/a", "cursor": "lfc1.AAAAAAAAAAAAAAAAAAAAAA"}),
                    "cursor",
                    ui,
                );
            }
        }
    }
    let q = json!({"query": "NewClient", "case_sensitive": true, "refs": ["refs/**"], "k": null});
    let strict = r2_core(
        Arm::SearchRanked1,
        ProfileSetting::Strict,
        Budgets::default(),
    );
    let auto = r2_core(Arm::SearchRanked1, ProfileSetting::Auto, Budgets::default());
    let (s, o) = (call(&strict, &q), call(&auto, &q));
    assert_eq!(ok(&s)["rank"]["version"], json!("r1"), "{s}");
    assert_eq!(ok(&o)["rank"]["version"], json!("r1"), "{o}");
    assert_eq!(ok(&o)["rank"]["profile"], json!("open"), "{o}");
    assert_eq!(rows(&s), rows(&o));
}

/// `spans` set in process on a frozen arm (not reachable from a request:
/// `tools.rs` takes it out on the default arm only) is refused with the
/// very error a request's `spans` gets there, before anything runs, and
/// on both entry points; the default arm still answers with spans.
#[test]
fn frozen_arms_refuse_spans_set_in_process_as_an_unknown_argument() {
    use lanternfish_server::search_code::{SearchCodeArgs, search_code, search_code_paged};
    let p = Principal::user("alice");
    for arm in [Arm::Search, Arm::SearchRanked1] {
        for profile in [ProfileSetting::Strict, ProfileSetting::Auto] {
            let c = r2_core(arm, profile, Budgets::default());
            for q in [
                json!({"query": "client"}),
                // (Not `order`: the dispatcher refuses it on a frozen arm
                // before the arguments are parsed.)
                json!({"query": "client", "case_sensitive": true}),
                // Would be refused for itself: the parse comes first.
                json!({"query": "client", "mode": "files"}),
            ] {
                let mut a: SearchCodeArgs = serde_json::from_value(q.clone()).unwrap();
                a.spans = true;
                let mut req = q.clone();
                req["spans"] = json!(true);
                let want = call_as(&c, "search_code", &req, false);
                assert_eq!(code(&want), "invalid_argument", "{want}");
                for paged in [false, true] {
                    let got = if paged {
                        search_code_paged(&c, &p, &a, CancelToken::new(), None)
                    } else {
                        search_code(&c, &p, &a, CancelToken::new())
                    };
                    let e = got.expect_err("spans on a frozen arm");
                    let got = json!({"err": e.to_json(), "text": tools::error_text(&e)});
                    assert_eq!(got, want, "{arm} {q} paged={paged}");
                }
            }
        }
    }
    let c = r2_core(Arm::Default, ProfileSetting::Auto, Budgets::default());
    let mut a: SearchCodeArgs = serde_json::from_value(json!({"query": "client"})).unwrap();
    a.spans = true;
    let r = serde_json::to_value(search_code(&c, &p, &a, CancelToken::new()).unwrap()).unwrap();
    let rows = r["results"].as_array().unwrap();
    assert!(!rows.is_empty(), "{r}");
    assert!(rows.iter().all(|row| row.get("spans").is_some()), "{r}");
}
