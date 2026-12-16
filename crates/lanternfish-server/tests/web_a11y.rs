//! Accessibility baseline of the web UI (design `web-ui.md` §18, roadmap
//! 1.9, WCAG 2.2 AA): what can be checked from the markup, the CSS and
//! the script, without a browser or a screen reader.
//!
//! - Every page the UI serves, signed in and signed out: `lang`, a title,
//!   one `h1` and no skipped heading level, a skip link whose target is
//!   `<main>`, one `main`/banner/contentinfo, a name on every landmark of a
//!   kind that repeats (and no two alike), a label on every form control,
//!   a name on every link and button, unique button names, unique ids,
//!   and header cells on every table.
//! - Link names that repeat with different targets are allowed only where
//!   WCAG 2.4.4 gives them programmatic context: inside a list item or a
//!   table row (line numbers, "directory", a path in two repositories).
//!   Every other link name on a page means one target.
//! - Colour contrast of every text and non-text pair the CSS draws, in the
//!   light and the dark theme, computed from the variables in `app.css`,
//!   and the rules that draw them use those variables.
//! - Nothing by colour alone: marks, selected lines and matched lines have
//!   an edge or bar; breadcrumb links are underlined.
//! - Single-key shortcuts can be turned off (2.1.4), focus is not hidden
//!   under the sticky row of the repository list (2.4.11), small targets
//!   are 24px (2.5.8), the narrow layout's fixed columns fit 320px
//!   (1.4.10), and reduced motion turns view transitions off.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/repo_copies.rs"]
mod repo_copies;
#[path = "support/web.rs"]
mod web;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use lanternfish_core::Engine;
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::RefSetVisibility;
use lanternfish_server::web::asset_sources;
use web::*;

// ------------------------------------------------------------ fixtures

const CONFIG_GO: &str = "package config\n\nfunc parseConfig(path string) error {\n\treturn helper(path)\n}\n\nfunc helper(p string) error { return nil }\n";

/// A corpus with code navigation on, a 2,100-line file (two pagers on
/// `/file`) and 101 repositories (two pagers on `/repos`).
fn nav_specs(repeat: usize) -> Vec<corpus::RepoSpec> {
    let long: String = (1..=2100).map(|i| format!("line {i}\n")).collect();
    let mut specs: Vec<corpus::RepoSpec> = vec![(
        "h/acme/api",
        "main",
        vec![(
            "main",
            vec![
                ("src/config.go", CONFIG_GO.to_string()),
                ("README.md", "# api\n\nCall parseConfig.\n".to_string()),
                ("long.txt", long),
            ],
        )],
    )];
    for i in 0..repeat {
        let id: &'static str = Box::leak(format!("p/r{i:03}").into_boxed_str());
        specs.push((
            id,
            "main",
            vec![("main", vec![("a.txt", "x\n".to_string())])],
        ));
    }
    specs
}

#[test]
fn nav_copies_match_the_built_corpus() {
    repo_copies::assert_copies_match(|| nav_specs(2));
}

fn nav() -> &'static Arc<dyn IndexSnapshot> {
    static F: OnceLock<Arc<dyn IndexSnapshot>> = OnceLock::new();
    F.get_or_init(|| {
        let dir = web::fixture_dir();
        let m = repo_copies::make_corpus_copying(&dir.join("mirrors"), "a11y", nav_specs(101));
        let d = dir.join("idx");
        std::fs::create_dir_all(&d).unwrap();
        SpikeEngine::legacy_d2()
            .with_nav(NavBuild::in_process())
            .index(&m, &d)
            .unwrap();
        Arc::new(
            SpikeSnapshot::open(&m, &d, 1)
                .unwrap()
                .with_nav(NavBuild::in_process().scheme())
                .unwrap(),
        )
    })
}

fn nav_core() -> Core {
    let rules: &[&str] = &["h/acme/*", "p/*"];
    let vis = RefSetVisibility::from_rules([("alice", rules)], ManualClock::fixed().now()).unwrap();
    let toolset = Toolset::new(Arm::Default, None)
        .unwrap()
        .with_nav(true)
        .unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(nav().clone())),
        Arc::new(vis),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset,
            ..Default::default()
        },
    )
}

/// Every kind of page the UI serves, as `(label, status, html)`.
fn all_pages() -> &'static Vec<(String, u16, String)> {
    static P: OnceLock<Vec<(String, u16, String)>> = OnceLock::new();
    P.get_or_init(|| {
        let mut out = Vec::new();
        let s = serve(core(), tokens(), None, |_| {});
        // Signed out: sign-in, signed out, failed sign-in, the fixed 400
        // and 403 pages.
        for u in ["/login", "/login?signed_out=1"] {
            let r = s.get(u, None, &[]);
            out.push((u.to_string(), r.status, r.text()));
        }
        let r = s.get("/login", None, &[]);
        let login = r.cookie("lf_login").unwrap();
        let csrf = csrf_field(&r.text()).unwrap();
        let r = s.post_form(
            "/login",
            Some(&login),
            &format!("csrf={}&token=tok-unknown", enc(&csrf)),
        );
        out.push(("failed sign-in".into(), r.status, r.text()));
        let r = raw(
            &s.addr,
            "GET",
            "/search",
            // An allowed name that is not the public authority: the UI's
            // own 400 page (a foreign name gets the listener's 403, R128).
            &[("Host", "localhost")],
            b"",
        );
        out.push(("400 host".into(), r.status, r.text()));
        let r = s.get(
            "/search",
            None,
            &[("Sec-Fetch-Site", "cross-site"), ("Sec-Fetch-Mode", "cors")],
        );
        out.push(("403 fetch".into(), r.status, r.text()));
        // Signed in, over the fixtures.
        let c = s.sign_in(ALICE);
        for u in [
            "/search",
            "/search?q=HttpClient&refs=refs%2F**",
            "/search?q=HttpClient&ctx=2",
            "/search?q=func&repo=fixtures%2Falpha&dir=src",
            "/search?q=%28",
            "/search?q=zzzznothing",
            "/search?q=%ZZ",
            "/file?repo=fixtures%2Falpha-fork&path=src%2Fhttp_client.go&lines=3-5",
            "/file?repo=fixtures%2Fnope&path=x",
            "/file?repo=fixtures%2Falpha&path=src%2Fmain.go&jump=x",
            "/tree",
            "/tree?repo=fixtures%2Falpha",
            "/tree?repo=fixtures%2Falpha&path=src",
            "/tree?repo=fixtures%2Fnope",
            "/repos",
            "/repos?q=alpha",
            "/find",
            "/find?q=http_client",
            "/find?q=%5B",
            "/explain",
            "/explain?q=HttpClient&refs=refs%2F**",
            "/explain?q=%28",
            "/symbol",
        ] {
            let r = s.get(u, Some(&c), &[]);
            out.push((u.to_string(), r.status, r.text()));
        }
        // Navigation on, long file, paged repository list.
        let s = serve(nav_core(), tokens(), None, |_| {});
        let c = s.sign_in(ALICE);
        for u in [
            "/symbol?sym=parseConfig",
            "/symbol?sym=parseConfig&kind=references",
            "/symbol?sym=nosuchname",
            "/file?repo=h%2Facme%2Fapi&path=src%2Fconfig.go",
            "/file?repo=h%2Facme%2Fapi&path=long.txt",
            "/tree?repo=h%2Facme%2Fapi",
            "/repos",
        ] {
            let r = s.get(u, Some(&c), &[]);
            out.push((format!("nav {u}"), r.status, r.text()));
        }
        for (u, st, t) in &out {
            assert!(t.starts_with("<!DOCTYPE html>"), "{u} ({st}): {t}");
            // The navigation pages are the working ones, not refusals.
            if u.starts_with("nav ") && !u.contains("nosuchname") {
                assert_eq!(*st, 200, "{u}: {t}");
            }
        }
        out
    })
}

fn page(label: &str) -> &'static str {
    &all_pages()
        .iter()
        .find(|(u, _, _)| u == label)
        .unwrap_or_else(|| panic!("no page {label}"))
        .2
}

// ------------------------------------------------------- a small model

#[derive(Debug, Clone)]
struct El {
    name: String,
    attrs: Vec<(String, String)>,
    /// Text inside, whitespace collapsed (for links, buttons, headings,
    /// labels, summaries, captions and titles).
    text: String,
    /// The open ancestors' names, outermost first.
    within: Vec<String>,
}

impl El {
    fn get(&self, k: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(a, _)| a == k)
            .map(|(_, v)| v.as_str())
    }
    fn has(&self, k: &str) -> bool {
        self.attrs.iter().any(|(a, _)| a == k)
    }
    /// `aria-label`, else the text.
    fn name(&self) -> String {
        self.get("aria-label")
            .map(str::to_string)
            .unwrap_or_else(|| self.text.clone())
    }
    fn inside(&self, n: &str) -> bool {
        self.within.iter().any(|w| w == n)
    }
}

const VOID: &[&str] = &["meta", "link", "input", "br", "col", "img", "hr"];

/// Every element of a page, in document order.
fn elements(html: &str) -> Vec<El> {
    let toks = html_tokens(html);
    let mut out: Vec<El> = Vec::new();
    // (name, index into out)
    let mut stack: Vec<(String, usize)> = Vec::new();
    for t in toks {
        match t {
            Tok::Open(n, a) => {
                out.push(El {
                    name: n.clone(),
                    attrs: a,
                    text: String::new(),
                    within: stack.iter().map(|s| s.0.clone()).collect(),
                });
                if !VOID.contains(&n.as_str()) {
                    stack.push((n, out.len() - 1));
                }
            }
            Tok::Close(n) => {
                let at = stack
                    .iter()
                    .rposition(|s| s.0 == n)
                    .unwrap_or_else(|| panic!("stray </{n}>"));
                stack.truncate(at);
            }
            Tok::Text(x) => {
                let x = unescape(&x);
                for s in &stack {
                    let e = &mut out[s.1];
                    e.text.push_str(&x);
                }
            }
        }
    }
    for e in &mut out {
        e.text = e.text.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    out
}

fn class_has(e: &El, c: &str) -> bool {
    e.get("class").is_some_and(|v| v.split(' ').any(|x| x == c))
}

// -------------------------------------------------- page-level checks

/// Pages and their failures, for one check.
fn each_page(check: impl Fn(&str, &[El]) -> Vec<String>) {
    let mut bad = Vec::new();
    for (u, st, t) in all_pages() {
        for f in check(t, &elements(t)) {
            bad.push(format!("{u} ({st}): {f}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn every_page_has_language_and_a_title() {
    each_page(|t, els| {
        let mut f = Vec::new();
        if !t.contains("<html lang=\"en\">") {
            f.push("no lang".into());
        }
        let title = els
            .iter()
            .find(|e| e.name == "title")
            .map(|e| e.text.clone());
        match title {
            Some(x) if x.ends_with(" · lanternfish") && x.len() > " · lanternfish".len() => {}
            x => f.push(format!("title {x:?}")),
        }
        f
    });
}

#[test]
fn one_h1_and_no_skipped_heading_level() {
    each_page(|_, els| {
        let levels: Vec<(u8, String)> = els
            .iter()
            .filter(|e| e.name.len() == 2 && e.name.starts_with('h') && e.name != "hr")
            .filter_map(|e| Some((e.name[1..].parse::<u8>().ok()?, e.text.clone())))
            .collect();
        let mut f = Vec::new();
        if levels.iter().filter(|l| l.0 == 1).count() != 1 {
            f.push(format!("h1 count: {levels:?}"));
        }
        if levels.first().is_some_and(|l| l.0 != 1) {
            f.push(format!("first heading is not h1: {levels:?}"));
        }
        for w in levels.windows(2) {
            if w[1].0 > w[0].0 + 1 {
                f.push(format!("skipped level: {:?} then {:?}", w[0], w[1]));
            }
        }
        for (_, x) in &levels {
            if x.is_empty() {
                f.push("empty heading".into());
            }
        }
        f
    });
}

#[test]
fn skip_link_is_first_and_reaches_main() {
    each_page(|_, els| {
        let mut f = Vec::new();
        let first = els.iter().find(|e| {
            matches!(
                e.name.as_str(),
                "a" | "button" | "input" | "select" | "summary"
            )
        });
        match first {
            Some(a)
                if a.name == "a"
                    && a.get("href") == Some("#main")
                    && a.text == "Skip to main content" => {}
            x => f.push(format!("first focusable: {x:?}")),
        }
        let mains: Vec<&El> = els.iter().filter(|e| e.name == "main").collect();
        if mains.len() != 1 || mains[0].get("id") != Some("main") {
            f.push("not one <main id=main>".into());
        }
        if els.iter().filter(|e| e.get("id") == Some("main")).count() != 1 {
            f.push("id main not unique".into());
        }
        f
    });
}

/// The landmark role of an element, if it is one.
fn landmark(e: &El) -> Option<&'static str> {
    let top = !e.inside("main") && !e.inside("section") && !e.inside("article");
    match (e.name.as_str(), e.get("role")) {
        (_, Some("search")) => Some("search"),
        (_, Some("navigation")) | ("nav", None) => Some("navigation"),
        ("main", None) => Some("main"),
        ("header", None) if top => Some("banner"),
        ("footer", None) if top => Some("contentinfo"),
        ("aside", None) => Some("complementary"),
        ("section", None) if e.has("aria-label") || e.has("aria-labelledby") => Some("region"),
        _ => None,
    }
}

#[test]
fn landmarks_that_repeat_have_distinct_names() {
    each_page(|_, els| {
        let mut by: BTreeMap<&str, Vec<Option<String>>> = BTreeMap::new();
        for e in els {
            if let Some(k) = landmark(e) {
                by.entry(k)
                    .or_default()
                    .push(e.get("aria-label").map(str::to_string));
            }
        }
        let mut f = Vec::new();
        for (k, names) in &by {
            if matches!(*k, "main" | "banner" | "contentinfo") && names.len() > 1 {
                f.push(format!("{} {k} landmarks", names.len()));
            }
            if names.len() > 1 {
                let set: BTreeSet<&Option<String>> = names.iter().collect();
                if names.iter().any(Option::is_none) || set.len() != names.len() {
                    f.push(format!("{k}: {names:?}"));
                }
            }
        }
        f
    });
}

#[test]
fn every_form_control_has_a_label() {
    each_page(|_, els| {
        let fors: BTreeSet<&str> = els
            .iter()
            .filter(|e| e.name == "label")
            .filter_map(|e| e.get("for"))
            .collect();
        let mut f = Vec::new();
        for e in els {
            if !matches!(e.name.as_str(), "input" | "select" | "textarea")
                || e.get("type") == Some("hidden")
            {
                continue;
            }
            let labelled = e.get("aria-label").is_some_and(|v| !v.is_empty())
                || e.inside("label")
                || e.get("id").is_some_and(|i| fors.contains(i));
            if !labelled {
                f.push(format!("unlabelled {:?}", e.attrs));
            }
        }
        for l in els.iter().filter(|e| e.name == "label") {
            if let Some(i) = l.get("for")
                && !els.iter().any(|e| e.get("id") == Some(i))
            {
                f.push(format!("label for missing id {i}"));
            }
            if l.text.is_empty() {
                f.push("empty label".into());
            }
        }
        f
    });
}

#[test]
fn ids_are_unique() {
    each_page(|_, els| {
        let mut seen = BTreeSet::new();
        els.iter()
            .filter_map(|e| e.get("id"))
            .filter(|i| !seen.insert(*i))
            .map(|i| format!("duplicate id {i}"))
            .collect()
    });
}

#[test]
fn buttons_have_unique_names_that_contain_their_text() {
    each_page(|_, els| {
        let mut f = Vec::new();
        let mut seen = BTreeSet::new();
        for b in els.iter().filter(|e| e.name == "button") {
            let n = b.name();
            if n.is_empty() {
                f.push("unnamed button".into());
            }
            // 2.5.3: the accessible name contains the visible text.
            if !n.to_lowercase().contains(&b.text.to_lowercase()) {
                f.push(format!("name {n:?} lacks its text {:?}", b.text));
            }
            if !seen.insert(n.clone()) {
                f.push(format!("two buttons named {n:?}"));
            }
        }
        f
    });
}

#[test]
fn link_names_are_set_and_mean_one_target_outside_rows_and_items() {
    each_page(|_, els| {
        let mut f = Vec::new();
        let mut targets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for a in els.iter().filter(|e| e.name == "a" && e.has("href")) {
            let n = a.name();
            if n.is_empty() {
                f.push(format!("unnamed link {:?}", a.get("href")));
            }
            // WCAG 2.4.4 (AA): a list item or a table row is the link's
            // programmatic context (design §18, decision A3).
            if a.inside("li") || a.inside("tr") {
                continue;
            }
            targets
                .entry(n)
                .or_default()
                .insert(a.get("href").unwrap().to_string());
        }
        for (n, hs) in targets {
            if hs.len() > 1 {
                f.push(format!("link {n:?} has {} targets: {hs:?}", hs.len()));
            }
        }
        f
    });
}

#[test]
fn data_tables_have_header_cells() {
    each_page(|_, els| {
        let mut f = Vec::new();
        // Each table and the header cells up to the next table.
        let tables: Vec<usize> = els
            .iter()
            .enumerate()
            .filter(|(_, e)| e.name == "table")
            .map(|(i, _)| i)
            .collect();
        for (n, &i) in tables.iter().enumerate() {
            let end = tables.get(n + 1).copied().unwrap_or(els.len());
            let t = &els[i];
            let ths: Vec<&El> = els[i + 1..end].iter().filter(|e| e.name == "th").collect();
            let class = t.get("class").unwrap_or("").to_string();
            let tds = els[i + 1..end].iter().filter(|e| e.name == "td").count();
            if class_has(t, "code") {
                // Code: one row header per line.
                if ths.iter().any(|h| h.get("scope") != Some("row")) {
                    f.push(format!("{class}: a th without scope=row"));
                }
            } else if !ths.iter().any(|h| h.get("scope") == Some("col")) && tds > 0 {
                f.push(format!("{class}: no column header"));
            }
        }
        f
    });
}

// ------------------------------------------------------- page-specific

#[test]
fn repository_and_directory_search_forms_are_named() {
    let t = page("/repos");
    assert!(
        t.contains("role=\"search\" aria-label=\"Filter repositories\">"),
        "{t}"
    );
    for (u, here) in [
        ("/tree?repo=fixtures%2Falpha", "Search in this repository"),
        (
            "/tree?repo=fixtures%2Falpha&path=src",
            "Search in this directory",
        ),
    ] {
        let t = page(u);
        assert!(
            t.contains(&format!(
                "<form class=\"insearch\" method=\"get\" action=\"/search\" role=\"search\" aria-label=\"{here}\">"
            )),
            "{u}"
        );
        assert!(
            t.contains(&format!(
                "<button type=\"submit\" aria-label=\"{here}\">Search</button>"
            )),
            "{u}"
        );
    }
}

#[test]
fn both_pagers_are_present_and_named_apart() {
    for u in ["nav /repos", "nav /file?repo=h%2Facme%2Fapi&path=long.txt"] {
        let t = page(u);
        let main = &t[t.find("<main").unwrap()..];
        assert_eq!(
            t.matches("<nav class=\"pager\" aria-label=\"Pages, top\">")
                .count(),
            1,
            "{u}: {}",
            &main[..main.len().min(3000)]
        );
        assert_eq!(
            t.matches("<nav class=\"pager\" aria-label=\"Pages, bottom\">")
                .count(),
            1,
            "{u}"
        );
    }
}

#[test]
fn search_result_groups_are_headings() {
    let t = page("/search?q=HttpClient&refs=refs%2F**");
    let els = elements(t);
    let groups = els
        .iter()
        .filter(|e| e.name == "li" && class_has(e, "g"))
        .count();
    let heads: Vec<&El> = els
        .iter()
        .filter(|e| e.name == "h2" && class_has(e, "gh") && e.inside("li"))
        .collect();
    assert!(groups > 1);
    assert_eq!(heads.len(), groups);
    for h in heads {
        assert!(h.text.contains("matching line"), "{h:?}");
    }
}

#[test]
fn finder_tables_have_column_headers() {
    let t = page("/find?q=http_client");
    let n = t.matches("<table class=\"list find\">").count();
    assert!(n > 1);
    assert_eq!(
        t.matches("<table class=\"list find\"><thead><tr><th scope=\"col\">path</th><th scope=\"col\">directory</th><th scope=\"col\">kind</th><th scope=\"col\">notes</th></tr></thead><tbody>").count(),
        n
    );
}

#[test]
fn shortcut_switch_is_in_every_page_footer_and_hidden_without_script() {
    const FOOT: &str = "<footer class=\"foot\"><p class=\"keys\" id=\"keys\" hidden>";
    for (u, st, t) in all_pages() {
        assert_eq!(t.matches(FOOT).count(), 1, "{u} ({st})");
        let foot = &t[t.find(FOOT).unwrap()..];
        assert!(
            foot.contains("<button type=\"button\" class=\"keysw\" id=\"keys-off\">Turn off single-key shortcuts</button><button type=\"button\" class=\"keysw\" id=\"keys-on\" hidden>Turn on single-key shortcuts</button></p></footer></body></html>"),
            "{u}"
        );
    }
}

// ---------------------------------------------------------- the script

fn asset(name: &str) -> String {
    asset_sources()
        .into_iter()
        .find(|(n, _)| *n == name)
        .map(|(_, b)| std::str::from_utf8(b).unwrap().to_string())
        .unwrap()
}

#[test]
fn single_key_shortcuts_can_be_turned_off() {
    let js = asset("app.js");
    // The switch is read from storage in a try (storage may be refused).
    let read = js
        .find("keysOff = window.localStorage.getItem(\"lf-keys\") === \"off\";")
        .expect("stored choice read");
    assert!(js[..read].trim_end().ends_with("try {"), "read outside try");
    // The document key handler returns when the keys are off, after the
    // typing check (so Escape still leaves a box) and before any key.
    let h = js.find("document.addEventListener(\"keydown\"").unwrap();
    let typing = h + js[h..].find("if (typing(document.activeElement))").unwrap();
    let off = h + js[h..]
        .find("if (keysOff) {\n      return;\n    }")
        .expect("keydown handler ignores keys when off");
    let sw = h + js[h..].find("switch (e.key)").unwrap();
    assert!(typing < off && off < sw);
    // Every single-character key is in that switch, after the check.
    for k in ["/", "j", "k", "t", "l", "y", "o"] {
        let at = js
            .find(&format!("case \"{k}\":"))
            .unwrap_or_else(|| panic!("{k}"));
        assert!(at > off, "{k} before the off check");
        assert_eq!(js.matches(&format!("case \"{k}\":")).count(), 1, "{k}");
    }
    // The two buttons swap; the choice is kept; the switch is shown only
    // where it is wired and on signed-in pages.
    for want in [
        "getElementById(\"keys-off\")",
        "getElementById(\"keys-on\")",
        "keysOffBtn.hidden = off;",
        "keysOnBtn.hidden = !off;",
        "window.localStorage.setItem(\"lf-keys\", off ? \"off\" : \"on\");",
        "document.querySelector(\"nav.nav\")",
        "keysBox.hidden = false;",
        "keysOnBtn.focus();",
        "keysOffBtn.focus();",
    ] {
        assert!(js.contains(want), "{want}");
    }
    // The line-number keys act only on a focused line number (2.1.4,
    // "active only on focus").
    let lines = js.find("table.addEventListener(\"keydown\"").unwrap();
    assert!(js[lines..].contains("var a = e.target.closest(\"th a\");\n      if (!a"));
}

// ------------------------------------------------------------- the CSS

/// `(selector, body)` of every rule; `@media` blocks are split the same
/// way, so a nested rule's selector is its own.
fn rules(css: &str) -> Vec<(String, String)> {
    css.split('}')
        .filter_map(|r| r.rsplit_once('{'))
        .map(|(s, b)| {
            let s = s.rsplit(['\n', ';']).next().unwrap_or(s).trim().to_string();
            (s, b.trim().to_string())
        })
        .collect()
}

fn rule<'a>(rs: &'a [(String, String)], sel: &str) -> &'a str {
    &rs.iter()
        .find(|(s, _)| s == sel)
        .unwrap_or_else(|| panic!("no rule {sel}"))
        .1
}

/// The colour variables of a theme: `:root`, with the dark block's
/// values on top for `dark`.
fn vars(css: &str, dark: bool) -> BTreeMap<String, String> {
    let (light, rest) = css
        .split_once("@media (prefers-color-scheme: dark)")
        .unwrap();
    let parse = |s: &str| -> BTreeMap<String, String> {
        s.lines()
            .filter_map(|l| {
                let l = l.trim();
                let (k, v) = l.strip_prefix("--")?.split_once(':')?;
                let v = v.trim().trim_end_matches(';');
                (v.len() == 7 && v.starts_with('#')).then(|| (k.to_string(), v.to_string()))
            })
            .collect()
    };
    let mut v = parse(light);
    if dark {
        let block = &rest[..rest.find("\n}\n").unwrap()];
        v.extend(parse(block));
    }
    v
}

fn luminance(hex: &str) -> f64 {
    let c = |i: usize| {
        let x = u8::from_str_radix(&hex[i..i + 2], 16).unwrap() as f64 / 255.0;
        if x <= 0.04045 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * c(1) + 0.7152 * c(3) + 0.0722 * c(5)
}

fn ratio(a: &str, b: &str) -> f64 {
    let (x, y) = (luminance(a), luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// Text on a background (4.5:1, WCAG 1.4.3): every pair the CSS draws.
/// A pair is listed when some rule sets that colour on an element that can
/// sit on that background; pairs that cannot occur (for example `--ok` on
/// `--mark-bg`) are not.
const TEXT: &[(&str, &str, &str)] = &[
    ("fg", "bg", "body text"),
    (
        "fg",
        "panel",
        "header, group heads, honesty panel, old selection",
    ),
    ("fg", "sel-bg", "selected lines"),
    ("fg", "mark-bg", "matches"),
    ("muted", "bg", "meta text, chips, context lines, footer"),
    ("muted", "panel", "refs label, counts in group heads, hints"),
    ("muted", "sel-bg", "line numbers of selected lines"),
    ("muted", "warn-bg", "small print in an error box"),
    ("accent", "bg", "links"),
    ("accent", "panel", "links in the header and group heads"),
    ("accent", "warn-bg", "links in an error box"),
    ("ok", "panel", "Complete in the honesty panel"),
    ("warn-fg", "warn-bg", "warnings and error boxes"),
    ("t-c", "bg", "comments"),
    ("t-s", "bg", "strings"),
    ("t-n", "bg", "numbers"),
    ("t-k", "bg", "keywords"),
    ("t-c", "sel-bg", "comments, selected"),
    ("t-s", "sel-bg", "strings, selected"),
    ("t-n", "sel-bg", "numbers, selected"),
    ("t-k", "sel-bg", "keywords, selected"),
    ("t-c", "mark-bg", "comments, matched"),
    ("t-s", "mark-bg", "strings, matched"),
    ("t-n", "mark-bg", "numbers, matched"),
    ("t-k", "mark-bg", "keywords, matched"),
    ("t-c", "panel", "comments, old selection"),
    ("t-s", "panel", "strings, old selection"),
    ("t-n", "panel", "numbers, old selection"),
    ("t-k", "panel", "keywords, old selection"),
    ("muted", "mark-bg", "placeholder inside a match"),
];

/// Non-text against what it sits on (3:1, WCAG 1.4.11): focus rings,
/// control borders, the mark edge and the selection and match bars.
const NON_TEXT: &[(&str, &str, &str)] = &[
    ("focus", "bg", "focus ring"),
    ("focus", "panel", "focus ring in the header"),
    ("focus", "sel-bg", "focus ring on a selected line number"),
    ("focus", "warn-bg", "focus ring in an error box"),
    ("ctl", "bg", "input, select and button borders"),
    ("ctl", "panel", "header inputs and buttons"),
    ("mark-edge", "bg", "mark edge, matched-line bar"),
    ("mark-edge", "sel-bg", "mark edge on a selected line"),
    ("mark-edge", "panel", "mark edge on an old selection"),
    ("accent", "sel-bg", "selected-line bar"),
    ("muted", "panel", "old-selection bar"),
    ("warn-fg", "bg", "attention bar in the repository list"),
];

#[test]
fn colour_contrast_meets_aa_in_both_themes() {
    let css = asset("app.css");
    let mut bad = Vec::new();
    for dark in [false, true] {
        let v = vars(&css, dark);
        let theme = if dark { "dark" } else { "light" };
        for (min, pairs) in [(4.5, TEXT), (3.0, NON_TEXT)] {
            for (f, b, why) in pairs {
                let (fc, bc) = (&v[*f], &v[*b]);
                let r = ratio(fc, bc);
                if r < min {
                    bad.push(format!(
                        "{theme}: --{f} {fc} on --{b} {bc} = {r:.2} < {min} ({why})"
                    ));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    // The formula, on known values: black on white is 21, a colour on
    // itself 1.
    assert!((ratio("#000000", "#ffffff") - 21.0).abs() < 1e-9);
    assert!((ratio("#0b5cad", "#0b5cad") - 1.0).abs() < 1e-9);
}

#[test]
fn rules_draw_with_the_checked_variables() {
    let css = asset("app.css");
    let rs = rules(&css);
    let has = |sel: &str, want: &str| {
        let b = rule(&rs, sel);
        assert!(b.contains(want), "{sel} {{{b}}} lacks {want}");
    };
    has("html, body", "background: var(--bg); color: var(--fg)");
    has(":focus-visible", "outline: 2px solid var(--focus)");
    has("mark", "background: var(--mark-bg)");
    has("mark", "outline: 1px solid var(--mark-edge)");
    has(
        ".file tr.sel td, .file tr.sel th",
        "background: var(--sel-bg)",
    );
    has(".file tr.sel th", "box-shadow: inset 3px 0 0 var(--accent)");
    has(
        ".file tr.sel.old th",
        "box-shadow: inset 3px 0 0 var(--muted)",
    );
    has(
        ".g .code tr:not(.ctx):not(.gap) th",
        "box-shadow: inset 3px 0 0 var(--mark-edge)",
    );
    has("::placeholder", "color: var(--muted); opacity: 1");
    for sel in [
        "button",
        ".qform input",
        ".login input",
        ".refsw select, .refsw input",
        ".filter input, .insearch input, .findform input",
    ] {
        has(sel, "border: 1px solid var(--ctl)");
    }
    // No control draws its border with the decorative line colour.
    for (s, b) in &rs {
        if ["input", "select", "button"].iter().any(|c| s.contains(c)) {
            assert!(!b.contains("var(--line)"), "{s} {{{b}}}");
        }
    }
    // No rule takes an outline away (2.4.7).
    for (s, b) in &rs {
        assert!(
            !b.contains("outline: none") && !b.contains("outline: 0"),
            "{s} {{{b}}}"
        );
    }
    // Breadcrumb links keep the default underline: the leaf is plain text
    // in a near colour (1.4.1).
    for (s, b) in &rs {
        if s.split(',').any(|x| x.trim() == ".crumbs a") {
            assert!(!b.contains("text-decoration: none"), "{s}");
        }
    }
}

#[test]
fn small_targets_focus_and_motion_rules() {
    let css = asset("app.css");
    let rs = rules(&css);
    // 2.5.8: 24px.
    let chip = rule(&rs, ".chip-x");
    assert!(chip.contains("min-width: 24px") && chip.contains("min-height: 24px"));
    assert!(rule(&rs, "button, input, select").contains("min-height: 24px"));
    assert!(rule(&rs, "summary").contains("min-height: 24px"));
    assert!(rule(&rs, ".brand, .nav a, .pager a").contains("padding: 3px 0"));
    let ctx = rule(&rs, ".ctxchoice a, .ctxchoice strong");
    assert!(ctx.contains("min-width: 24px") && ctx.contains("padding: 3px 0"));
    // 2.4.11: a row or link scrolled to the top stops below the sticky
    // host row of the repository list.
    assert!(rule(&rs, ".list tr.host th").contains("position: sticky"));
    assert!(rule(&rs, ".list tr.r, .list a").contains("scroll-margin-top: 4rem"));
    // 2.3.3 / reduced motion: the transition is opt-in, and turned off
    // again under `reduce` in case a browser ignores the condition.
    let vt = css.find("@view-transition").unwrap();
    assert!(
        css[..vt]
            .trim_end()
            .ends_with("@media (prefers-reduced-motion: no-preference) {")
    );
    let reduce = css
        .find("@media (prefers-reduced-motion: reduce) {")
        .expect("reduce block");
    assert!(reduce > vt);
    assert!(css[reduce..].contains("::view-transition-group(*), ::view-transition-old(*), ::view-transition-new(*) { animation: none !important; }"));
    // The principal stays shown in the narrow layout (1.4.10).
    for (s, b) in &rs {
        if s == ".who .principal" {
            assert!(!b.contains("display: none"), "{b}");
        }
    }
}

/// `width: <n>rem` of a rule body.
fn rem(body: &str) -> f64 {
    let w = body
        .split(';')
        .find_map(|d| d.trim().strip_prefix("width:"))
        .unwrap()
        .trim();
    w.strip_suffix("rem").unwrap().parse().unwrap()
}

#[test]
fn narrow_layout_columns_fit_320_css_pixels() {
    let css = asset("app.css");
    // The root font is 15px.
    assert!(css.contains("html, body { margin: 0; background: var(--bg); color: var(--fg); font: 15px/1.45 var(--sans); }"));
    let narrow = &css[css.find("@media (max-width: 40rem) {").unwrap()..];
    let narrow = &narrow[..narrow.find("\n}\n").unwrap()];
    let rs = rules(narrow);
    assert!(rule(&rs, "main").contains("padding: 8px"));
    // 320 - 2 * 8 of main's padding.
    let room = 320.0 - 16.0;
    // /tree: name + kind + size + notes; /find: path + directory + kind +
    // notes. The fixed columns leave the first column at least 6rem.
    let tree = 15.0
        * (rem(rule(&rs, ".list .c-kind"))
            + rem(rule(&rs, ".list .c-size"))
            + rem(rule(&rs, ".list .c-notes")));
    assert!(room - tree >= 90.0, "tree name column {}", room - tree);
    let find = 15.0
        * (rem(rule(&rs, ".find :is(td, th):nth-child(2)"))
            + rem(rule(&rs, ".find :is(td, th):nth-child(3)"))
            + rem(rule(&rs, ".find :is(td, th):nth-child(4)")));
    // The path column takes what is left (seen at 320px in a browser: an
    // unsized notes column left the path about four characters wide).
    assert!(room - find >= 135.0, "find path column {}", room - find);
    // The outline grid and the ref switcher never ask for more than the
    // line.
    assert!(css.contains("minmax(min(18rem, 100%), 1fr)"));
    assert!(css.contains("max-width: min(22rem, 100%)"));
}
