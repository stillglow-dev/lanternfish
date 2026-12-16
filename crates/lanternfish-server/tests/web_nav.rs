//! Code navigation in the web UI (design `web-ui.md` §16.3): the outline
//! on the file view, the `/symbol` page, their honest labels and every
//! "no outline" state, and the gating of the nav tools: the UI calls them
//! only when the server has nav on, and `lf_nav_outline` is an agent tool
//! on the default arm with nav on only (D47 item 1). The leak differentials are in `leak_nav.rs` (A versus R, pages
//! and calls) and `leak_synced.rs`.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/web.rs"]
mod web;

use std::sync::{Arc, OnceLock};

use corpus::{RepoSpec, make_corpus};
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::error::ErrorCode;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::RefSetVisibility;
use lanternfish_server::{nav, tools};
use serde_json::json;
use web::*;

const CONFIG_GO: &str = "package config

// parseConfig reads the file.
func parseConfig(path string) error {
\tmsg := \"parseConfig failed\"
\treturn helper(path, msg)
}

func helper(p, m string) error { return nil }
";

fn specs() -> Vec<RepoSpec> {
    vec![
        (
            "h/acme/api",
            "main",
            vec![(
                "main",
                vec![
                    ("src/config.go", CONFIG_GO.into()),
                    (
                        "docs/setup.md",
                        "Call parseConfig, then onlyInDocs.\n".into(),
                    ),
                    (
                        "broken/b.go",
                        "package b\nfunc ( { parseConfig ]]] {{\n".into(),
                    ),
                    ("src/<odd>.go", "package odd\nfunc Odd<T>() {}\n".into()),
                    (
                        "src/partial.go",
                        "package p\n\nfunc GoodOne() {}\n\nfunc GoodTwo() {}\n\nfunc ( { Broken ]]] {{\n"
                            .into(),
                    ),
                    // Path-only (binary): the symbol page says such files
                    // are not searched by name (R114 stage B counts).
                    ("assets/blob.bin", "\u{0}parseConfig\n".into()),
                    (
                        "src/long.go",
                        format!("package l\n\nfunc {}() {{}}\n\nfunc Short() {{}}\n", "L".repeat(130)),
                    ),
                ],
            )],
        ),
        (
            "h/acme/vault",
            "main",
            vec![(
                "main",
                vec![("src/vault.go", "package v\nfunc onlyInDocs() {}\n".into())],
            )],
        ),
    ]
}

struct Fx {
    _dir: tempfile::TempDir,
    m: Manifest,
    nav: Arc<dyn IndexSnapshot>,
    plain: Arc<dyn IndexSnapshot>,
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = crate::web::dirs::static_tempdir();
        let m = make_corpus(&dir.path().join("mirrors"), "webnav", specs());
        let open = |name: &str, with: bool| -> Arc<dyn IndexSnapshot> {
            let d = dir.path().join(name);
            std::fs::create_dir_all(&d).unwrap();
            let mut e = if with {
                SpikeEngine::legacy_d2().with_nav(NavBuild::in_process())
            } else {
                SpikeEngine::legacy_d2()
            };
            e.index(&m, &d).unwrap();
            Arc::new(
                SpikeSnapshot::open(&m, &d, 1)
                    .unwrap()
                    .with_nav(NavBuild::in_process().scheme())
                    .unwrap(),
            )
        };
        let nav = open("nav", true);
        let plain = open("plain", false);
        Fx {
            _dir: dir,
            m,
            nav,
            plain,
        }
    })
}

/// alice reads everything; bob reads `api` only.
fn core_of(snap: &Arc<dyn IndexSnapshot>, nav_on: bool) -> Core {
    core_budgets(snap, nav_on, Budgets::default())
}

fn core_budgets(snap: &Arc<dyn IndexSnapshot>, nav_on: bool, budgets: Budgets) -> Core {
    let _ = &fx().m;
    let alice: &[&str] = &["h/acme/*"];
    let bob: &[&str] = &["h/acme/api@refs/heads/main"];
    let vis =
        RefSetVisibility::from_rules([("alice", alice), ("bob", bob)], ManualClock::fixed().now())
            .unwrap();
    let toolset = Toolset::new(Arm::Default, None)
        .unwrap()
        .with_nav(nav_on)
        .unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        Arc::new(vis),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset,
            budgets,
            ..Default::default()
        },
    )
}

#[test]
fn outline_lists_definitions_with_links_and_labels() {
    let s = serve(core_of(&fx().nav, true), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let r = s.get(
        "/file?repo=h%2Facme%2Fapi&path=src%2Fconfig.go",
        Some(&c),
        &[],
    );
    assert_eq!(r.status, 200, "{}", r.text());
    let t = r.text();
    assert!(t.contains("Symbols in this file: 2"), "{t}");
    assert!(t.contains("(by name, not type-checked)"), "{t}");
    assert!(t.contains("<code>parseConfig</code>"), "{t}");
    assert!(t.contains("<code>helper</code>"), "{t}");
    assert!(
        t.contains(
            "href=\"/symbol?sym=parseConfig&amp;repo=h%2Facme%2Fapi&amp;ref=refs%2Fheads%2Fmain\""
        ),
        "{t}"
    );
    assert!(
        t.contains(
            "href=\"/symbol?sym=parseConfig&amp;kind=references&amp;repo=h%2Facme%2Fapi&amp;ref=refs%2Fheads%2Fmain\""
        ),
        "{t}"
    );
    // The name links to its line.
    assert!(
        t.contains("path=src%2Fconfig.go&amp;lines=4#L4\"><code>parseConfig"),
        "{t}"
    );
}

#[test]
fn every_no_outline_state_says_why() {
    let on = serve(core_of(&fx().nav, true), tokens(), None, |_| {});
    let c = on.sign_in(ALICE);
    let get = |s: &Srv, c: &str, path: &str| {
        let r = s.get(
            &format!("/file?repo=h%2Facme%2Fapi&path={}", enc(path)),
            Some(c),
            &[],
        );
        assert_eq!(r.status, 200, "{}", r.text());
        r.text()
    };
    let t = get(&on, &c, "docs/setup.md");
    assert!(
        t.contains("Symbols: none listed, language not supported for navigation."),
        "{t}"
    );
    let t = get(&on, &c, "broken/b.go");
    assert!(
        t.contains("Symbols: no definitions found by name in this file.")
            || t.contains("regions the parser could not read"),
        "{t}"
    );
    // Nav unavailable for the index (built without nav, served with it).
    let un = serve(core_of(&fx().plain, true), tokens(), None, |_| {});
    let cu = un.sign_in(ALICE);
    let t = get(&un, &cu, "src/config.go");
    assert!(
        t.contains("Symbols: none listed, navigation data is not available for this index yet."),
        "{t}"
    );
    // Nav off: no call, and the page says so.
    let off = serve(core_of(&fx().nav, false), tokens(), None, |_| {});
    let co = off.sign_in(ALICE);
    let t = get(&off, &co, "src/config.go");
    assert!(
        t.contains("Symbols: code navigation is off on this server."),
        "{t}"
    );
    assert!(!t.contains("/symbol?"), "{t}");
}

#[test]
fn symbol_pages_label_honestly() {
    let s = serve(core_of(&fx().nav, true), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let r = s.get("/symbol?sym=parseConfig&repo=h%2Facme%2Fapi", Some(&c), &[]);
    assert_eq!(r.status, 200, "{}", r.text());
    let t = r.text();
    assert!(t.contains("Definitions of <code>parseConfig</code>"), "{t}");
    assert!(t.contains("By name, not type-checked"), "{t}");
    assert!(
        t.contains("function definition (syntactic, by name)"),
        "{t}"
    );
    assert!(t.contains("in a comment"), "{t}");
    assert!(t.contains("in a string"), "{t}");
    assert!(t.contains("<mark>parseConfig</mark>"), "{t}");
    // Line links open the file at the line.
    assert!(
        t.contains("/file?repo=h%2Facme%2Fapi&amp;ref=refs%2Fheads%2Fmain&amp;path=src%2Fconfig.go&amp;lines=4#L4"),
        "{t}"
    );
    assert!(!t.contains("the definition"), "never *the* definition: {t}");
    // Path-only files are said not to be searched, in the open.
    assert!(t.contains("Files indexed by path only"), "{t}");
    // References: the same set, another order and heading.
    let r = s.get(
        "/symbol?sym=parseConfig&kind=references&repo=h%2Facme%2Fapi",
        Some(&c),
        &[],
    );
    assert_eq!(r.status, 200);
    assert!(r.text().contains("References to <code>parseConfig</code>"));
}

#[test]
fn no_definition_is_never_an_empty_complete_list() {
    let s = serve(core_of(&fx().nav, true), tokens(), None, |_| {});
    // bob cannot read the vault, where onlyInDocs is defined; alice can.
    let b = s.sign_in(BOB);
    let t = s.get("/symbol?sym=onlyInDocs", Some(&b), &[]).text();
    assert!(t.contains("No syntactic definition found by name."), "{t}");
    assert!(t.contains("not parsed: language not supported"), "{t}");
    let a = s.sign_in(ALICE);
    let t = s.get("/symbol?sym=onlyInDocs", Some(&a), &[]).text();
    assert!(
        t.contains("function definition (syntactic, by name)"),
        "{t}"
    );
    // A name that occurs nowhere.
    let t = s.get("/symbol?sym=zzNothing", Some(&a), &[]).text();
    assert!(t.contains("The name does not occur."), "{t}");
    assert!(t.contains("0 occurrences in 0 files."), "{t}");
}

#[test]
fn symbol_page_requests_and_escaping() {
    let s = serve(core_of(&fx().nav, true), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    // The form, with no call.
    let r = s.get("/symbol", Some(&c), &[]);
    assert_eq!(r.status, 200);
    assert!(r.text().contains("<form class=\"symform\""));
    // Refused by the page itself.
    for u in [
        "/symbol?sym=x&kind=both",
        "/symbol?sym=x&in=world",
        "/symbol?sym=x&in=repo",
    ] {
        assert_eq!(s.get(u, Some(&c), &[]).status, 400, "{u}");
    }
    // The tool's refusal, escaped.
    let r = s.get("/symbol?sym=%3Cscript%3E%20x", Some(&c), &[]);
    assert_eq!(r.status, 400, "{}", r.text());
    assert!(!r.text().contains("<script>"));
    let r = s.get("/symbol?sym=%3Cb%3Ex", Some(&c), &[]);
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(r.text().contains("<code>&lt;b&gt;x</code>"));
    assert!(!r.text().contains("<b>x"));
    // A hidden repository answers as a missing one.
    let b = s.sign_in(BOB);
    let hidden = s.get("/symbol?sym=x&repo=h%2Facme%2Fvault", Some(&b), &[]);
    let missing = s.get("/symbol?sym=x&repo=h%2Facme%2Fnope", Some(&b), &[]);
    assert_eq!(hidden.status, 404);
    assert_eq!(
        mask_csrf(&hidden.text()).replace("vault", "N"),
        mask_csrf(&missing.text()).replace("nope", "N")
    );
    // Signed out: the sign-in redirect keeps the page.
    let r = s.get("/symbol?sym=x&kind=references&zz=1", None, &[]);
    assert_eq!(r.status, 303);
    assert!(
        r.header("location")
            .unwrap()
            .contains("return_to=%2Fsymbol%3Fsym%3Dx%26kind%3Dreferences"),
        "{:?}",
        r.header("location")
    );
    assert_eq!(
        r.header("cache-control"),
        Some("no-store"),
        "signed-out answer is not stored"
    );
}

/// A query log in a fresh directory, and its file.
fn query_log() -> (
    Arc<lanternfish_server::query_log::QueryLog>,
    std::path::PathBuf,
    tempfile::TempDir,
) {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let k = d.path().join("key");
    std::fs::write(&k, [7u8; 32]).unwrap();
    std::fs::set_permissions(&k, std::fs::Permissions::from_mode(0o600)).unwrap();
    let p = d.path().join("q.log");
    let log = lanternfish_server::query_log::QueryLog::open(
        &p,
        &k,
        64 << 20,
        Arc::new(ManualClock::fixed()),
    )
    .unwrap();
    (Arc::new(log), p, d)
}

fn logged(p: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            v["tool"].as_str().unwrap().to_string()
        })
        .collect()
}

/// R15: the web UI's search and query-help pages show the `sym:` refusal
/// with the parser's hint byte for byte, nav on or off. The new hint names
/// an agent tool (`lf_nav_definitions`), which a person on these pages
/// does not call; it is given on the default arm's agent transports only.
#[test]
fn ui_sym_refusal_keeps_its_hint_with_nav_on_or_off() {
    const OLD: &str =
        "symbol search is not available; search the definition text, e.g. `func Name\\(`";
    for nav_on in [true, false] {
        let s = serve(core_of(&fx().nav, nav_on), tokens(), None, |_| {});
        let c = s.sign_in(ALICE);
        for page in ["/search", "/explain"] {
            let r = s.get(
                &format!("{page}?q={}", enc("sym:parseConfig")),
                Some(&c),
                &[],
            );
            let t = r.text();
            assert_ne!(r.status, 200, "{page} {nav_on}: {t}");
            assert!(t.contains(OLD), "{page} {nav_on}: {t}");
            assert!(!t.contains("lf_nav_definitions"), "{page} {nav_on}: {t}");
        }
    }
}

#[test]
fn symbol_page_with_nav_off_is_404_before_any_call() {
    let (log, p, _d) = query_log();
    let s = serve(core_of(&fx().nav, false), tokens(), None, |c| {
        c.query_log = Some(log)
    });
    let c = s.sign_in(ALICE);
    let r = s.get("/symbol?sym=parseConfig", Some(&c), &[]);
    assert_eq!(r.status, 404);
    assert!(r.text().contains("Code navigation is off on this server."));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    // And the file view makes no outline call.
    let r = s.get(
        "/file?repo=h%2Facme%2Fapi&path=src%2Fconfig.go",
        Some(&c),
        &[],
    );
    assert_eq!(r.status, 200);
    let tools = logged(&p);
    assert!(!tools.is_empty(), "the file page's own calls are logged");
    assert!(tools.iter().all(|t| !t.starts_with("lf_nav_")), "{tools:?}");
}

#[test]
fn nav_pages_make_one_nav_call_each() {
    let (log, p, _d) = query_log();
    let s = serve(core_of(&fx().nav, true), tokens(), None, |c| {
        c.query_log = Some(log)
    });
    let c = s.sign_in(ALICE);
    let mut seen = 0;
    for (u, want) in [
        ("/symbol?sym=parseConfig", vec!["lf_nav_definitions"]),
        (
            "/symbol?sym=zzNothing&kind=references",
            vec!["lf_nav_references"],
        ),
        ("/symbol?sym=parseConfig&kind=x", vec![]),
        ("/symbol", vec![]),
    ] {
        s.get(u, Some(&c), &[]);
        let all = logged(&p);
        assert_eq!(all[seen..], want[..], "{u}");
        seen = all.len();
    }
    s.get(
        "/file?repo=h%2Facme%2Fapi&path=src%2Fconfig.go",
        Some(&c),
        &[],
    );
    let all = logged(&p);
    assert_eq!(all.last().map(String::as_str), Some(nav::OUTLINE));
    assert_eq!(
        all[seen..]
            .iter()
            .filter(|t| t.as_str() == nav::OUTLINE)
            .count(),
        1
    );
}

#[test]
fn hostile_content_adds_no_markup_to_nav_pages() {
    let s = serve(core_of(&fx().nav, true), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for u in [
        "/file?repo=h%2Facme%2Fapi&path=src%2F%3Codd%3E.go",
        "/file?repo=h%2Facme%2Fapi&path=src%2Fconfig.go",
        "/file?repo=h%2Facme%2Fapi&path=broken%2Fb.go",
        "/symbol?sym=Odd",
        "/symbol?sym=Odd&kind=references",
        "/symbol?sym=%3Cb%3Ex",
        "/symbol?sym=parseConfig",
        "/symbol?sym=parseConfig&kind=references&repo=h%2Facme%2Fapi",
        "/symbol?sym=x&repo=%3Ci%3E",
        "/symbol?sym=x&kind=%3Ci%3E",
        "/symbol",
    ] {
        let r = s.get(u, Some(&c), &[]);
        // Panics on any raw markup outside the page's own.
        html_tokens(&r.text());
        assert!(!r.text().contains("<odd>"), "{u}");
        assert!(!r.text().contains("<i>"), "{u}");
    }
    let t = s
        .get(
            "/file?repo=h%2Facme%2Fapi&path=src%2F%3Codd%3E.go",
            Some(&c),
            &[],
        )
        .text();
    // `Odd<T>` is not Go, so the parser finds no definition: said so.
    assert!(
        t.contains("Symbols: no definitions found by name in this file."),
        "{t}"
    );
    assert!(t.contains("&lt;odd&gt;"), "{t}");
}

/// D47 item 1: the outline is an agent tool on the default arm with nav
/// on, answering exactly as the UI's call; with nav off it is refused
/// everywhere, and an evaluation arm with nav never lists it.
#[test]
fn outline_is_an_agent_tool_only_on_the_default_arm_with_nav() {
    let p = Principal::user("alice");
    let a = json!({"repo": "h/acme/api", "path": "src/config.go"});
    for nav_on in [false, true] {
        let core = core_of(&fx().nav, nav_on);
        assert_eq!(core.toolset().contains(nav::OUTLINE), nav_on);
        let agent = tools::call(&core, &p, nav::OUTLINE, &a, CancelToken::new());
        match &agent {
            Ok(o) => assert!(nav_on && o.structured["results"]["total"].as_u64() > Some(0)),
            Err(e) => {
                assert!(!nav_on);
                assert_eq!(e.code, ErrorCode::UnknownTool);
            }
        }
        // The UI's: only with nav on; the other nav tools likewise.
        for tool in [nav::OUTLINE, "lf_nav_definitions", "lf_nav_references"] {
            let args = if tool == nav::OUTLINE {
                a.clone()
            } else {
                json!({"symbol": "parseConfig"})
            };
            let r = tools::call_as(&core, &p, tool, &args, CancelToken::new(), true);
            assert_eq!(r.is_ok(), nav_on, "{tool} nav={nav_on}");
            match r {
                Err(e) => assert_eq!(e.code, ErrorCode::UnknownTool),
                Ok(ui) if tool == nav::OUTLINE => {
                    // The agent's answer is the UI's, rows and text.
                    let ag = agent.as_ref().unwrap();
                    assert_eq!(ui.structured["results"], ag.structured["results"]);
                    assert_eq!(ui.text, ag.text);
                }
                Ok(_) => {}
            }
        }
    }
    // An evaluation arm with nav keeps its two nav tools only.
    let search = Core::with_config(
        Arc::new(StaticSource::new(fx().nav.clone())),
        Arc::new(lanternfish_server::visibility::AllVisible::new(
            ManualClock::fixed().now(),
        )),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Search, None)
                .unwrap()
                .with_nav(true)
                .unwrap(),
            ..Default::default()
        },
    );
    assert!(!search.toolset().contains(nav::OUTLINE));
    let e = tools::call(&search, &p, nav::OUTLINE, &a, CancelToken::new()).unwrap_err();
    assert_eq!(e.code, ErrorCode::UnknownTool);
    assert!(tools::call_as(&search, &p, nav::OUTLINE, &a, CancelToken::new(), true).is_ok());
    // Over HTTP: refused with nav off, served with nav on.
    let bearer = format!("Bearer {ALICE}");
    let body = a.to_string();
    for nav_on in [false, true] {
        let s = serve(core_of(&fx().nav, nav_on), tokens(), None, |_| {});
        let r = raw(
            &s.addr,
            "POST",
            &format!("/v1/tools/{}", nav::OUTLINE),
            &[
                ("Host", &s.host),
                ("Authorization", &bearer),
                ("Content-Type", "application/json"),
            ],
            body.as_bytes(),
        );
        if nav_on {
            assert_eq!(r.status, 200, "{}", r.text());
            assert!(r.text().contains("\"symbols\""), "{}", r.text());
        } else {
            assert!(
                r.text().contains("unknown_tool"),
                "{} {}",
                r.status,
                r.text()
            );
        }
    }
}

/// Round 2: the /symbol form keeps a symbol with a bidi control as it is
/// (a numeric reference, not placeholder text), so pressing Find searches
/// the same string.
#[test]
fn symbol_form_round_trips_controls() {
    let s = serve(core_of(&fx().nav, true), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s
        .get(
            "/symbol?sym=ab%E2%80%AEcd&repo=h%2Facme%2Fapi%E2%80%AE&kind=both",
            Some(&c),
            &[],
        )
        .text();
    assert!(t.contains("name=\"sym\" type=\"text\""), "{t}");
    assert!(t.contains("value=\"ab&#x202E;cd\""), "{t}");
    assert!(t.contains("value=\"h/acme/api&#x202E;\""), "{t}");
    assert!(!t.contains("value=\"abU+202Ecd\""), "{t}");
}

/// Round 2: a cut, lossy or over-128-byte outline name keeps its line link
/// and gets no definitions/references links.
#[test]
fn outline_links_only_names_the_tools_take() {
    let s = serve(core_of(&fx().nav, true), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s
        .get(
            "/file?repo=h%2Facme%2Fapi&path=src%2Flong.go",
            Some(&c),
            &[],
        )
        .text();
    let long = "L".repeat(130);
    assert!(t.contains(&format!("<code>{long}</code>")), "{t}");
    assert!(!t.contains(&format!("sym={long}")), "{t}");
    assert!(t.contains("sym=Short&amp;"), "{t}");
    // Names cut at a small line budget: no links for the cut one.
    let small = Budgets {
        line_bytes: 8,
        ..Budgets::default()
    };
    let s = serve(core_budgets(&fx().nav, true, small), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s
        .get(
            "/file?repo=h%2Facme%2Fapi&path=src%2Fconfig.go",
            Some(&c),
            &[],
        )
        .text();
    assert!(t.contains("<code>parseCon</code>"), "{t}");
    assert!(!t.contains("sym=parseCon"), "{t}");
    assert!(t.contains("sym=helper&amp;"), "{t}");
}

/// Round 2: a partial parse is said on the outline.
#[test]
fn partial_parse_is_said() {
    let s = serve(core_of(&fx().nav, true), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s
        .get(
            "/file?repo=h%2Facme%2Fapi&path=src%2Fpartial.go",
            Some(&c),
            &[],
        )
        .text();
    assert!(t.contains("<code>GoodOne</code>"), "{t}");
    assert!(t.contains("partial parse"), "{t}");
    assert!(
        t.contains(
            "This file did not parse cleanly; definitions inside the broken region may be missing"
        ),
        "{t}"
    );
    assert!(
        t.contains("<a class=\"symctl\" href=\"#outline\">Symbols ("),
        "{t}"
    );
    assert!(
        t.contains("<details class=\"outline\" id=\"outline\">"),
        "{t}"
    );
}

/// Round 2: every outline status renders its own sentence (the browser
/// could not produce most of them), hostile names are escaped, and the
/// rendering is pure.
#[test]
fn every_outline_status_renders() {
    use lanternfish_server::web::file::{FileView, Pin, render};
    use lanternfish_server::web::url::FileParams;
    let core = core_of(&fx().nav, true);
    let p = Principal::user("alice");
    let page = tools::call(
        &core,
        &p,
        "read_file",
        &json!({"repo": "h/acme/api", "path": "src/config.go"}),
        CancelToken::new(),
    )
    .unwrap()
    .structured;
    let env = |results: serde_json::Value| {
        let mut e = page.clone();
        e["results"] = results;
        e
    };
    let outline = |status: &str, symbols: serde_json::Value, total: u64, errs: u64, pe: bool| {
        env(json!({
            "repo": "h/acme/api", "ref": "refs/heads/main", "path": "src/config.go",
            "indexed_commit": page["results"]["indexed_commit"], "nav": "available",
            "grammar": "go", "status": status, "in_error_regions": errs,
            "parse_errors": pe, "symbols": symbols, "total": total
        }))
    };
    let fp = FileParams {
        repo: Some("h/acme/api".into()),
        path: Some("src/config.go".into()),
        ..Default::default()
    };
    let view = |o: Option<serde_json::Value>| FileView {
        page: Ok(serde_json::from_value(page.clone()).unwrap()),
        refs: None,
        pin: Pin::None,
        at: None,
        sel: None,
        outline: o.map(|v| Ok(serde_json::from_value(v).unwrap())),
    };
    let assets = lanternfish_server::web::asset_paths();
    let cases: Vec<(Option<serde_json::Value>, &str)> = vec![
        (None, "Symbols: code navigation is off on this server."),
        (
            Some(outline("nav_unavailable", json!([]), 0, 0, false)),
            "Symbols: none listed, navigation data is not available for this index yet.",
        ),
        (
            Some(outline("unsupported_language", json!([]), 0, 0, false)),
            "Symbols: none listed, language not supported for navigation.",
        ),
        (
            Some(outline("not_indexed", json!([]), 0, 0, false)),
            "Symbols: none listed, not indexed as text",
        ),
        (
            Some(outline("too_large", json!([]), 0, 0, false)),
            "Symbols: none listed, file too large to parse.",
        ),
        (
            Some(outline("parse_budget", json!([]), 0, 0, false)),
            "Symbols: none listed, parse limit reached.",
        ),
        (
            Some(outline("timeout", json!([]), 0, 0, false)),
            "Symbols: none listed, parse timed out.",
        ),
        (
            Some(outline("crash", json!([]), 0, 0, false)),
            "Symbols: none listed, the parser failed on this file.",
        ),
        (
            Some(outline("parsed", json!([]), 0, 0, false)),
            "Symbols: no definitions found by name in this file.</p>",
        ),
        (
            Some(outline("parsed", json!([]), 0, 2, true)),
            "Symbols: no definitions found by name in this file. This file did not parse cleanly; definitions inside the broken region may be missing (2 found there are not listed).",
        ),
        (
            Some(outline(
                "parsed",
                json!([
                    {"name": "<script>x", "kind": "function", "line": 4, "col_start": 5, "col_end": 14},
                    {"name": "a\u{202e}b", "kind": "function", "line": 4, "col_start": 5, "col_end": 9},
                    {"name": "cutnam", "kind": "type", "line": 9, "col_start": 5, "col_end": 30, "name_cut": true}
                ]),
                3,
                0,
                false,
            )),
            "Symbols in this file: 3",
        ),
    ];
    for (o, want) in cases {
        let (status, t) = render(&fp, &view(o), &assets, None);
        assert_eq!(status, 200);
        assert!(t.contains(want), "{want}\n{t}");
        html_tokens(&t);
        assert!(!t.contains("<script>x"), "{t}");
        if want == "Symbols in this file: 3" {
            assert!(t.contains("<code>&lt;script&gt;x</code>"), "{t}");
            // A bidi control is a symbol the tools take: linked with its
            // real bytes. A cut name is not linked.
            assert!(t.contains("sym=a%E2%80%AEb&amp;"), "{t}");
            assert!(!t.contains("sym=cutnam"), "{t}");
            assert!(t.contains("sym=%3Cscript%3Ex"), "{t}");
        }
    }
    // A failed outline call.
    let mut v = view(None);
    v.outline = Some(Err(lanternfish_server::web::file::Fail::internal()));
    let (_, t) = render(&fp, &v, &assets, None);
    assert!(
        t.contains("Symbols could not be listed (error code <code>internal</code>)."),
        "{t}"
    );
}

/// Round 2: /symbol groups definitions first on the Definitions tab and
/// other occurrences first on the References tab, each file heading once
/// per part, rows movable with j/k (`tr.r`), and the page says when it
/// shows only the first rows and cannot page.
#[test]
fn symbol_parts_and_paging_note() {
    let s = serve(core_of(&fx().nav, true), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s
        .get("/symbol?sym=parseConfig&repo=h%2Facme%2Fapi", Some(&c), &[])
        .text();
    let d = t
        .find("<h2 class=\"navh\">Syntactic definitions (by name)</h2>")
        .expect(&t);
    let o = t
        .find("<summary>Other occurrences (not definitions): ")
        .expect(&t);
    assert!(d < o, "{t}");
    assert!(t.contains("<tr class=\"r\" tabindex=\"-1\">"), "{t}");
    // config.go has a definition and other rows: one heading per part.
    let head = "<span class=\"path\">src/config.go</span>";
    assert_eq!(t.matches(head).count(), 2, "{t}");
    let t = s
        .get(
            "/symbol?sym=parseConfig&kind=references&repo=h%2Facme%2Fapi",
            Some(&c),
            &[],
        )
        .text();
    let o = t
        .find("<h2 class=\"navh\">Other occurrences (not definitions)</h2>")
        .expect(&t);
    let d = t
        .find("<summary>Syntactic definitions (by name): ")
        .expect(&t);
    assert!(o < d, "{t}");
    // limit 100 is the page's; force the cut with a tight response budget:
    // the page says where it is and links the next page (D47 item 3).
    let tight = Budgets {
        response_bytes: 300,
        ..Budgets::default()
    };
    let s = serve(core_budgets(&fx().nav, true, tight), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s.get("/symbol?sym=parseConfig", Some(&c), &[]).text();
    assert!(t.contains("This page shows occurrences 1 to "), "{t}");
    assert!(t.contains(">Next page</a>"), "{t}");
    assert!(!t.contains("no next page"), "{t}");
}

/// The `rel="next"` link of a page, unescaped.
fn next_link(html: &str) -> Option<String> {
    let pat = "<a rel=\"next\" href=\"";
    let i = html.find(pat)? + pat.len();
    let e = html[i..].find('"')?;
    Some(html[i..i + e].replace("&amp;", "&"))
}

/// The occurrence rows of a symbol page.
fn page_rows(html: &str) -> Vec<String> {
    html.split("<tr class=\"r\"")
        .skip(1)
        .map(|r| r.split("</tr>").next().unwrap().to_string())
        .collect()
}

/// D47 item 3: following "Next page" from the first page shows every
/// occurrence of the one-page answer exactly once, as plain
/// links; a stale or another person's link says so and links the first
/// page; every switch and the form start from the first page.
#[test]
fn symbol_next_pages_cover_the_answer() {
    let full = serve(core_of(&fx().nav, true), tokens(), None, |_| {});
    let fc = full.sign_in(ALICE);
    let tight = Budgets {
        response_bytes: 300,
        ..Budgets::default()
    };
    let s = serve(core_budgets(&fx().nav, true, tight), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let mut paged = 0;
    for first in [
        "/symbol?sym=parseConfig",
        "/symbol?sym=parseConfig&kind=references",
        "/symbol?sym=parseConfig&kind=references&repo=h%2Facme%2Fapi",
    ] {
        let whole = full.get(first, Some(&fc), &[]).text();
        assert!(next_link(&whole).is_none(), "{whole}");
        let want = page_rows(&whole);
        let mut got = Vec::new();
        let mut u = first.to_string();
        let mut last = String::new();
        for n in 1.. {
            assert!(n < 100, "{first}: no end");
            let r = s.get(&u, Some(&c), &[]);
            assert_eq!(r.status, 200, "{u}");
            let t = r.text();
            got.extend(page_rows(&t));
            if n > 1 {
                assert!(t.contains(">First page</a>"), "{t}");
            }
            // Every switch, tab and form starts again from the first page:
            // the next-page link is the only one with a cursor.
            assert_eq!(
                t.matches("cursor=").count(),
                usize::from(next_link(&t).is_some()),
                "{t}"
            );
            assert!(!t.contains("name=\"cursor\""), "{t}");
            match next_link(&t) {
                Some(next) => {
                    assert!(next.starts_with("/symbol?") && next.contains("cursor=lfc1."));
                    last = next.clone();
                    u = next;
                    paged += 1;
                }
                None => break,
            }
        }
        // Each page groups its own rows by part and file (§16.5), so the
        // order across pages is the tool's but the order inside a page is
        // the page's: compare as sets, and say each row comes once.
        let (mut g, mut w) = (got.clone(), want.clone());
        g.sort();
        w.sort();
        assert_eq!(g, w, "{first}");
        g.dedup();
        assert_eq!(g.len(), got.len(), "{first}: a row on two pages");
        if last.is_empty() {
            continue;
        }
        // Bob cannot use alice's link: the tool's refusal, and the way back.
        let b = s.sign_in(BOB);
        let r = s.get(&last, Some(&b), &[]);
        let t = r.text();
        assert!(t.contains("This next-page link no longer works"), "{t}");
        assert!(t.contains(">Start again from the first page</a>"), "{t}");
        assert!(page_rows(&t).is_empty(), "{t}");
        // A garbage cursor is the same.
        let g = s
            .get(
                &format!("{first}&cursor=lfc1.AAAAAAAAAAAAAAAAAAAAAA"),
                Some(&c),
                &[],
            )
            .text();
        assert!(g.contains("This next-page link no longer works"), "{g}");
    }
    assert!(paged > 2, "{paged}");
}

/// Round 2: the nav pages work without JavaScript: no inline handlers,
/// every form a GET (or the sign-out POST).
#[test]
fn nav_pages_work_without_javascript() {
    let s = serve(core_of(&fx().nav, true), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for u in [
        "/symbol",
        "/symbol?sym=parseConfig",
        "/symbol?sym=parseConfig&kind=references&repo=h%2Facme%2Fapi",
        "/symbol?sym=onlyInDocs",
        "/file?repo=h%2Facme%2Fapi&path=src%2Fconfig.go",
        "/file?repo=h%2Facme%2Fapi&path=src%2Fpartial.go",
    ] {
        let t = s.get(u, Some(&c), &[]).text();
        for tok in html_tokens(&t) {
            if let Tok::Open(n, attrs) = tok {
                assert!(!attrs.iter().any(|(k, _)| k.starts_with("on")), "{u}");
                if n == "form" {
                    let m = attrs
                        .iter()
                        .find(|(k, _)| k == "method")
                        .map(|(_, v)| v.as_str());
                    let act = attrs
                        .iter()
                        .find(|(k, _)| k == "action")
                        .map(|(_, v)| v.as_str());
                    assert!(m == Some("get") || act == Some("/logout"), "{u}: {attrs:?}");
                }
            }
        }
    }
}
