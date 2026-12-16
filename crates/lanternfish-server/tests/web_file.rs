//! The file view, the ref switcher and commit-pinned permalinks (design
//! `web-ui.md` §4.2, §4.3; test plan items 16 (file half), 20, 32 and 33),
//! in process on `127.0.0.1:0` over the fixtures and a generated corpus
//! with one long file.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/web.rs"]
mod web;

use std::sync::{Arc, OnceLock};

use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::error::ToolError;
use lanternfish_server::lease::LeaseConfig;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, StaticSource, SwappableSource};
use lanternfish_server::tools;
use lanternfish_server::visibility::{AllVisible, PermStale, Visibility, VisibleView};
use lanternfish_server::web::file::{LINE_CHUNK, PAGE_LINES, build, render};
use lanternfish_server::web::url::{FileParams, decode_query};
use lanternfish_server::web::{asset_paths, asset_sources};
use serde_json::{Value, json};
use web::*;

// ---------------------------------------------------------------- helpers

fn fparams(q: &str) -> FileParams {
    FileParams::from_pairs(&decode_query(q).unwrap())
}

/// The commit of `repo`'s `rf` in the fixtures.
fn tip(repo: &str, rf: &str) -> String {
    let m = &fixture().manifest;
    m.repo(repo)
        .unwrap()
        .refs
        .iter()
        .find(|r| r.name == rf)
        .unwrap_or_else(|| panic!("{repo} {rf}"))
        .commit
        .clone()
}

/// One table row of a file page: `(line, text, class)`.
type Row = (u64, String, String);

fn rows(html: &str) -> Vec<Row> {
    let toks = html_tokens(html);
    let attr = |a: &[(String, String)], k: &str| {
        a.iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        if let Tok::Open(n, a) = &toks[i]
            && n == "tr"
            && attr(a, "id").starts_with('L')
        {
            let line: u64 = attr(a, "id")[1..].parse().unwrap();
            let class = attr(a, "class");
            // Skip to <code>, then collect text until </code>.
            while !matches!(&toks[i], Tok::Open(c, _) if c == "code") {
                i += 1;
            }
            let mut s = String::new();
            i += 1;
            while !matches!(&toks[i], Tok::Close(c) if c == "code") {
                match &toks[i] {
                    Tok::Text(t) => s.push_str(&unescape(t)),
                    Tok::Open(_, a) if attr(a, "class") == "ph" => {
                        let Tok::Text(code) = &toks[i + 1] else {
                            panic!("placeholder text")
                        };
                        let cp = u32::from_str_radix(code.trim_start_matches("U+"), 16).unwrap();
                        s.push(char::from_u32(cp).unwrap());
                        i += 2;
                    }
                    _ => {}
                }
                i += 1;
            }
            out.push((line, s, class));
        }
        i += 1;
    }
    out
}

/// The `<option value>`s of the ref switcher.
fn options(html: &str) -> Vec<String> {
    html_tokens(html)
        .into_iter()
        .filter_map(|t| match t {
            Tok::Open(n, a) if n == "option" => {
                a.into_iter().find(|(k, _)| k == "value").map(|(_, v)| v)
            }
            _ => None,
        })
        .collect()
}

/// The `href` of `<a id="permalink">`.
fn permalink(html: &str) -> Option<String> {
    html_tokens(html).into_iter().find_map(|t| match t {
        Tok::Open(n, a) if n == "a" && a.iter().any(|(k, v)| k == "id" && v == "permalink") => {
            a.into_iter().find(|(k, _)| k == "href").map(|(_, v)| v)
        }
        _ => None,
    })
}

/// The `read_file` JSON for the same arguments, as `who`.
fn tool(core: &Core, who: &str, name: &str, args: Value) -> Result<Value, ToolError> {
    tools::call(core, &Principal::user(who), name, &args, CancelToken::new()).map(|o| o.structured)
}

// --------------------------------------------------- the long-file corpus

const BIG_LINES: usize = 4500;

struct Big {
    _dir: tempfile::TempDir,
    /// `main` (v1 text), `next` (v2 text).
    full: Arc<dyn IndexSnapshot>,
    /// `main` moved to `next`'s commit.
    moved: Arc<dyn IndexSnapshot>,
    /// `main` only (another view generation).
    main_only: Arc<dyn IndexSnapshot>,
}

fn big_text(v: &str) -> String {
    (1..=BIG_LINES).map(|n| format!("{v} line {n}\n")).collect()
}

fn big() -> &'static Big {
    static B: OnceLock<Big> = OnceLock::new();
    B.get_or_init(|| {
        let dir = crate::web::dirs::static_tempdir();
        let root = dir.path().to_path_buf();
        let m = corpus::make_corpus(
            &root,
            "t",
            vec![(
                "big/repo",
                "main",
                vec![
                    ("main", vec![("big.txt", big_text("v1"))]),
                    ("next", vec![("big.txt", big_text("v2"))]),
                ],
            )],
        );
        let full = corpus::build_index(&m, &root.join("full"));
        let mut mv = m.clone();
        let next = mv.repos[0].refs[1].clone();
        assert_eq!(next.name, "refs/heads/next");
        mv.repos[0].refs[0].commit = next.commit.clone();
        mv.repos[0].refs[0].root_tree = next.root_tree.clone();
        let moved = corpus::build_index(&mv, &root.join("moved"));
        let mo = corpus::restrict(&m, |_, r| r == "refs/heads/main");
        let main_only = corpus::build_index(&mo, &root.join("main_only"));
        Big {
            _dir: dir,
            full,
            moved,
            main_only,
        }
    })
}

fn big_core(src: Arc<SwappableSource>, leases: LeaseConfig) -> Core {
    Core::with_config(
        src,
        Arc::new(AllVisible::new(ManualClock::fixed().now())),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            leases,
            ..CoreConfig::default()
        },
    )
}

// ------------------------------------------------------------------ tests

#[test]
fn file_page_lines_links_and_permalink() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let r = s.get(
        "/file?repo=fixtures%2Falpha&path=src%2Fmain.go",
        Some(&c),
        &[],
    );
    assert_eq!(r.status, 200, "{}", r.text());
    let t = r.text();
    let want = tool(
        &core(),
        "alice",
        "read_file",
        json!({"repo": "fixtures/alpha", "path": "src/main.go"}),
    )
    .unwrap();
    let lines: Vec<(u64, String)> = rows(&t).into_iter().map(|(n, s, _)| (n, s)).collect();
    let want_lines: Vec<(u64, String)> =
        serde_json::from_value(want["results"]["lines"].clone()).unwrap();
    assert_eq!(lines, want_lines);
    let c2 = tip("fixtures/alpha", "refs/heads/main");
    assert_eq!(
        permalink(&t).unwrap(),
        format!("/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fmain.go&at={c2}")
    );
    assert!(t.contains("<strong>Complete</strong> · lines 1–"), "{t}");
    assert!(
        t.contains("href=\"/file?repo=fixtures%2Falpha&amp;path=src%2Fmain.go&amp;lines=3#L3\"")
    );
    assert!(!t.contains("first k files"), "no top-k line on a file");
    // The switcher lists exactly list_refs, branches then tags.
    let refs = tool(
        &core(),
        "alice",
        "list_refs",
        json!({"repo": "fixtures/alpha"}),
    )
    .unwrap();
    let mut names: Vec<String> = refs["results"]["refs"]
        .as_array()
        .unwrap()
        .iter()
        // The default branch is offered as "no ref" (its value is empty).
        .map(|r| {
            if r["is_default"] == true {
                String::new()
            } else {
                r["name"].as_str().unwrap().to_string()
            }
        })
        .collect();
    names.sort_by_key(|n| n.starts_with("refs/tags/"));
    assert_eq!(options(&t), names);
    assert!(t.contains("<option value=\"\" selected>main (branch, default)</option>"));

    // A line range marks its rows and keeps the fragment form.
    let r = s.get(
        "/file?repo=fixtures%2Falpha&path=src%2Fmain.go&lines=3-5",
        Some(&c),
        &[],
    );
    let sel: Vec<u64> = rows(&r.text())
        .into_iter()
        .filter(|(_, _, c)| c == "sel")
        .map(|(n, _, _)| n)
        .collect();
    assert_eq!(sel, vec![3, 4, 5]);
    assert_eq!(
        permalink(&r.text()).unwrap(),
        format!(
            "/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fmain.go&at={c2}&lines=3-5#L3"
        )
    );
    // A malformed range is refused before any call.
    let r = s.get(
        "/file?repo=fixtures%2Falpha&path=src%2Fmain.go&lines=5-3",
        Some(&c),
        &[],
    );
    assert_eq!(r.status, 400);
    assert!(
        r.text()
            .contains("error code <code>invalid_argument</code>")
    );
    // A bad query string is a fixed 400.
    let r = s.get("/file?repo=%zz", Some(&c), &[]);
    assert_eq!(r.status, 400);
    // Signed out: the uniform redirect, with /file rebuilt in return_to.
    let r = s.get("/file?path=a&x=1&repo=r", None, &[]);
    assert_eq!(r.status, 303);
    assert_eq!(
        r.header("location"),
        Some("/login?return_to=%2Ffile%3Frepo%3Dr%26path%3Da")
    );
}

#[test]
fn long_file_pages_and_pager() {
    let b = big();
    let src = Arc::new(SwappableSource::new(b.full.clone()));
    let s = serve(
        big_core(src, LeaseConfig::default()),
        tokens_for(&[(ALICE, "alice", "alice@example.test")]),
        None,
        |_| {},
    );
    let c = s.sign_in(ALICE);
    let base = "/file?repo=big%2Frepo&path=big.txt";
    let r = s.get(base, Some(&c), &[]);
    assert_eq!(r.status, 200);
    let t = r.text();
    let rs = rows(&t);
    assert_eq!(rs.len() as u64, PAGE_LINES);
    assert_eq!(rs[0].1, "v1 line 1");
    assert_eq!(rs.last().unwrap().0, PAGE_LINES);
    assert!(t.contains("lines 1–2000 of 4500"), "{t}");
    assert!(t.contains("href=\"/file?repo=big%2Frepo&amp;path=big.txt&amp;from=2001\">Next</a>"));
    assert!(!t.contains(">Previous</a>"));
    // from: the next page.
    let t = s.get(&format!("{base}&from=2001"), Some(&c), &[]).text();
    let rs = rows(&t);
    assert_eq!((rs[0].0, rs.last().unwrap().0), (2001, 4000));
    assert!(t.contains("from=1\">Previous</a>") && t.contains("from=4001\">Next</a>"));
    // lines: the page that holds the line, the line marked.
    let t = s
        .get(&format!("{base}&lines=4100-4102"), Some(&c), &[])
        .text();
    let rs = rows(&t);
    assert_eq!((rs[0].0, rs.last().unwrap().0), (4001, 4500));
    assert!(t.contains("lines 4001–4500 of 4500"));
    assert!(!t.contains(">Next</a>"));
    let sel: Vec<u64> = rs.iter().filter(|r| r.2 == "sel").map(|r| r.0).collect();
    assert_eq!(sel, vec![4100, 4101, 4102]);
    // A range end past the end only clamps the marking.
    let t = s
        .get(&format!("{base}&lines=4499-9999"), Some(&c), &[])
        .text();
    let sel: Vec<u64> = rows(&t)
        .iter()
        .filter(|r| r.2 == "sel")
        .map(|r| r.0)
        .collect();
    assert_eq!(sel, vec![4499, 4500]);
    // An unaligned from starts there.
    let rs = rows(&s.get(&format!("{base}&from=37"), Some(&c), &[]).text());
    assert_eq!((rs[0].0, rs.last().unwrap().0), (37, 2036));
}

/// The file table's `class` and its line numbers grouped by `tbody`.
fn chunks(html: &str) -> (String, Vec<Vec<u64>>) {
    let attr =
        |a: &[(String, String)], k: &str| a.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let mut class = None;
    let mut out: Vec<Vec<u64>> = Vec::new();
    for t in html_tokens(html) {
        match t {
            Tok::Open(n, a) if n == "table" && class.is_none() => {
                if attr(&a, "data-base").is_some() {
                    class = attr(&a, "class");
                }
            }
            Tok::Open(n, _) if n == "tbody" && class.is_some() => out.push(Vec::new()),
            Tok::Open(n, a) if n == "tr" && class.is_some() => {
                if let Some(id) =
                    attr(&a, "id").and_then(|i| i.strip_prefix('L').map(str::to_string))
                {
                    out.last_mut()
                        .expect("row inside a tbody")
                        .push(id.parse().unwrap());
                }
            }
            Tok::Close(n) if n == "table" && class.is_some() => break,
            _ => {}
        }
    }
    (class.expect("table.file"), out)
}

#[test]
fn long_windows_are_split_into_chunks() {
    // Roadmap 2.7: a window of more than LINE_CHUNK lines is one tbody per
    // LINE_CHUNK lines, with `long d<N>`; the rows and their text are the
    // same as unsplit. A window of at most LINE_CHUNK lines is unchanged.
    let b = big();
    let src = Arc::new(SwappableSource::new(b.full.clone()));
    let s = serve(
        big_core(src, LeaseConfig::default()),
        tokens_for(&[(ALICE, "alice", "alice@example.test")]),
        None,
        |_| {},
    );
    let c = s.sign_in(ALICE);
    let base = "/file?repo=big%2Frepo&path=big.txt";
    let chunk = LINE_CHUNK as u64;
    // (query, first line, last line)
    for (q, a, z) in [
        ("", 1, PAGE_LINES),
        ("&from=37", 37, 2036),
        ("&lines=4100-4102", 4001, 4500),
        ("&from=4400", 4400, 4500),
        ("&from=4401", 4401, 4500),
    ] {
        let t = s.get(&format!("{base}{q}"), Some(&c), &[]).text();
        let (class, groups) = chunks(&t);
        let n = z - a + 1;
        if n > chunk {
            assert_eq!(class, "code file long d4", "{q}");
        } else {
            assert_eq!(class, "code file", "{q}: a short window is one plain tbody");
        }
        assert_eq!(groups.len() as u64, n.div_ceil(chunk), "{q}");
        for (i, g) in groups.iter().enumerate() {
            let from = a + i as u64 * chunk;
            let want: Vec<u64> = (from..=z.min(from + chunk - 1)).collect();
            assert_eq!(g, &want, "{q}: chunk {i}");
        }
        // The text is not cut or changed by the split.
        let rs = rows(&t);
        assert_eq!(rs.len() as u64, n, "{q}");
        for (line, text, _) in &rs {
            assert_eq!(text, &format!("v1 line {line}"), "{q}");
        }
    }
    // The tool's own small file: one tbody, the plain class.
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s
        .get(
            "/file?repo=fixtures%2Falpha&path=src%2Fmain.go",
            Some(&c),
            &[],
        )
        .text();
    let (class, groups) = chunks(&t);
    assert_eq!(class, "code file");
    assert_eq!(groups.len(), 1);
    assert!(t.contains("<table class=\"code file\" data-base="));
}

#[test]
fn long_window_css_keeps_its_gate_print_rule_and_estimate() {
    // Roadmap 2.7, D91: content-visibility only behind the anchor-name gate
    // (Safari before 26 cannot find skipped text), on screen only (print
    // lays out every line), and the skipped chunk's height estimate is
    // LINE_CHUNK rows at the table's 13px/1.5 line height (1.5em a row).
    let css = std::str::from_utf8(
        asset_sources()
            .iter()
            .find(|(n, _)| *n == "app.css")
            .expect("app.css")
            .1,
    )
    .unwrap();
    let gate = "@supports (content-visibility: auto) and (anchor-name: --a) { @media screen {";
    assert_eq!(
        css.matches(gate).count(),
        1,
        "the gate and its screen-only block"
    );
    let start = css.find(gate).unwrap();
    let block = &css[start..start + css[start..].find("\n} }").expect("block end")];
    assert_eq!(
        css.matches("content-visibility: auto;").count(),
        1,
        "content-visibility is set in one place"
    );
    let rule = block
        .lines()
        .find(|l| l.contains("content-visibility: auto;"))
        .expect("content-visibility inside the gated block");
    let estimate = format!("auto none auto {}em;", LINE_CHUNK * 3 / 2);
    assert!(rule.contains(&estimate), "{rule} lacks {estimate}");
    assert_eq!(
        LINE_CHUNK % 2,
        0,
        "1.5em rows: an even chunk gives a whole em"
    );
}

#[test]
fn past_the_end_links_to_line_one() {
    let b = big();
    let src = Arc::new(SwappableSource::new(b.full.clone()));
    let s = serve(
        big_core(src, LeaseConfig::default()),
        tokens_for(&[(ALICE, "alice", "alice@example.test")]),
        None,
        |_| {},
    );
    let c = s.sign_in(ALICE);
    for (q, offset) in [
        ("from=9999", 9999),
        ("lines=4501", 4501),
        ("lines=6001-6002", 6001),
    ] {
        let r = s.get(
            &format!("/file?repo=big%2Frepo&path=big.txt&{q}"),
            Some(&c),
            &[],
        );
        assert_eq!(r.status, 400, "{q}");
        let t = r.text();
        assert!(
            t.contains("error code <code>invalid_argument</code>"),
            "{q}"
        );
        assert!(
            t.contains(&format!("offset {offset} is past the end (4500 lines)")),
            "{q}: the tool's own refusal\n{t}"
        );
        assert!(
            t.contains("<a href=\"/file?repo=big%2Frepo&amp;path=big.txt\">Go to line 1</a>"),
            "{q}"
        );
        assert!(rows(&t).is_empty(), "{q}: no lines");
    }
    // A non-numeric from is the tool's refusal too.
    let r = s.get("/file?repo=big%2Frepo&path=big.txt&from=x", Some(&c), &[]);
    assert_eq!(r.status, 400);
    assert!(
        r.text()
            .contains("error code <code>invalid_argument</code>")
    );
}

#[test]
fn windows_share_one_snapshot() {
    // A publish between windows moves main to other bytes; the page keeps
    // reading the first window's state.
    let b = big();
    let src = Arc::new(SwappableSource::new(b.full.clone()));
    let core = big_core(src.clone(), LeaseConfig::default());
    let p = Principal::user("alice");
    let mut calls = Vec::new();
    let mut call = |name: &str, args: &Value| {
        calls.push((name.to_string(), args.clone()));
        let r = tools::call(&core, &p, name, args, CancelToken::new()).map(|o| o.structured);
        if calls.len() == 1 {
            src.publish(b.moved.clone());
            // A fresh call now sees the new state.
            let now = tools::call(
                &core,
                &p,
                "read_file",
                &json!({"repo": "big/repo", "path": "big.txt", "limit": 1}),
                CancelToken::new(),
            )
            .unwrap();
            assert_eq!(now.structured["results"]["lines"][0][1], "v2 line 1");
        }
        r
    };
    let v = build(&mut call, &fparams("repo=big/repo&path=big.txt"), false);
    let pg = v.page.as_ref().unwrap();
    assert_eq!(pg.results.lines.len() as u64, PAGE_LINES);
    assert!(
        pg.results
            .lines
            .iter()
            .all(|(n, t)| *t == format!("v1 line {n}")),
        "windows from two index states"
    );
    // Four read_file windows and one list_refs, all with the first token.
    let token = pg.snapshot.clone();
    assert_eq!(calls.len(), 5);
    for (i, (name, a)) in calls.iter().enumerate() {
        let want = if i == 4 { "list_refs" } else { "read_file" };
        assert_eq!(name, want);
        if i > 0 {
            assert_eq!(a["snapshot"], json!(token), "call {i}");
        } else {
            assert!(a.get("snapshot").is_none());
        }
    }
    let refs = v.refs.as_ref().unwrap();
    assert_eq!(
        refs.results.refs[0].commit, pg.results.indexed_commit,
        "the switcher shares the snapshot"
    );
    src.publish(b.full.clone());
}

#[test]
fn evicted_lease_between_windows_is_the_error_page() {
    let b = big();
    let src = Arc::new(SwappableSource::new(b.full.clone()));
    let core = big_core(
        src.clone(),
        LeaseConfig {
            per_principal_cap: 1,
            ..LeaseConfig::default()
        },
    );
    let p = Principal::user("alice");
    let mut n = 0;
    let mut call = |name: &str, args: &Value| {
        n += 1;
        let r = tools::call(&core, &p, name, args, CancelToken::new()).map(|o| o.structured);
        if n == 2 {
            // per_principal_cap leases opened in between: the page's lease
            // is evicted.
            src.publish(b.main_only.clone());
            tools::call(
                &core,
                &p,
                "list_refs",
                &json!({"repo": "big/repo"}),
                CancelToken::new(),
            )
            .unwrap();
        }
        r
    };
    let q = fparams("repo=big/repo&path=big.txt");
    let v = build(&mut call, &q, false);
    let f = v.page.as_ref().unwrap_err();
    assert_eq!(f.code.as_str(), "snapshot_expired");
    assert!(v.refs.is_none());
    let (st, t) = render(&q, &v, &asset_paths(), Some(("alice", "c")));
    assert_eq!(st, 409);
    assert!(t.contains("error code <code>snapshot_expired</code>"));
    assert!(rows(&t).is_empty(), "never the windows read so far");
    assert!(!t.contains("v1 line"));
    src.publish(b.full.clone());
}

/// `inner`'s view with a host-level `perm_stale` disclosure.
#[derive(Debug)]
struct StaleVis(Arc<dyn Visibility>);

impl Visibility for StaleVis {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        Ok(self.0.view(p, snap)?.with_freshness(
            3600,
            Some(PermStale {
                hosts: 1,
                hint: "host h: not yet probed".into(),
                wait_only: false,
            }),
        ))
    }
}

#[test]
fn perm_stale_reads_every_window_and_lists_every_ref() {
    let b = big();
    let core = Core::with_config(
        Arc::new(StaticSource::new(b.full.clone())),
        Arc::new(StaleVis(Arc::new(AllVisible::new(
            ManualClock::fixed().now(),
        )))),
        Arc::new(ManualClock::fixed()),
        CoreConfig::default(),
    );
    let w = tool(
        &core,
        "alice",
        "read_file",
        json!({"repo": "big/repo", "path": "big.txt"}),
    )
    .unwrap();
    assert_eq!(w["complete"], json!(false), "perm_stale clears complete");
    assert!(w["truncation_reason"].is_null());
    let s = serve(
        core,
        tokens_for(&[(ALICE, "alice", "alice@example.test")]),
        None,
        |_| {},
    );
    let c = s.sign_in(ALICE);
    let t = s
        .get("/file?repo=big%2Frepo&path=big.txt", Some(&c), &[])
        .text();
    assert_eq!(rows(&t).len() as u64, PAGE_LINES, "every window read");
    assert_eq!(options(&t), vec!["", "refs/heads/next"]);
    assert!(t.contains("Incomplete: permissions stale"), "{t}");
    assert!(t.contains("host h: not yet probed"));
    assert!(t.contains("· <strong>stale</strong>"));
    assert_eq!(
        t.matches("<td>permissions stale (perm_stale)</td>").count(),
        1,
        "one entry, not one per window"
    );
}

#[test]
fn stalled_window_is_disclosed() {
    // A response cap below one line: the window makes no progress. The
    // page stops and says `cap`; it never loops or hides the cut.
    let core = Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        visibility(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            budgets: Budgets {
                response_bytes: 8,
                ..Budgets::default()
            },
            ..CoreConfig::default()
        },
    );
    let p = Principal::user("alice");
    let mut n = 0;
    let mut call = |name: &str, args: &Value| {
        n += 1;
        tools::call(&core, &p, name, args, CancelToken::new()).map(|o| o.structured)
    };
    let q = fparams("repo=fixtures/alpha&path=src/main.go");
    let v = build(&mut call, &q, false);
    let pg = v.page.as_ref().unwrap();
    assert!(pg.results.lines.is_empty());
    assert!(!pg.complete);
    assert_eq!(pg.truncation_reason.as_ref().unwrap().kind, "cap");
    let (st, t) = render(&q, &v, &asset_paths(), Some(("alice", "c")));
    assert_eq!(st, 200);
    assert!(t.contains("Incomplete: cap"), "{t}");
    assert!(t.contains("no lines shown of"));
    // The capped ref list is a text box, and says so.
    assert!(
        t.contains("The ref list was cut at 0 entries; type a ref name."),
        "{t}"
    );
    assert!(options(&t).is_empty());
    assert_eq!(n, 2, "one stalled window and the ref list");
}

#[test]
fn response_cap_windows_are_continued() {
    // A small response cap cuts every window; the page continues each at
    // its next_offset under the first token and shows the whole file as
    // complete.
    let core = Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        visibility(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            budgets: Budgets {
                response_bytes: 300,
                ..Budgets::default()
            },
            ..CoreConfig::default()
        },
    );
    let p = Principal::user("alice");
    let mut windows = 0;
    let mut call = |name: &str, args: &Value| {
        windows += usize::from(name == "read_file");
        tools::call(&core, &p, name, args, CancelToken::new()).map(|o| o.structured)
    };
    let v = build(
        &mut call,
        &fparams("repo=fixtures/alpha&path=src/main.go"),
        false,
    );
    let pg = v.page.as_ref().unwrap();
    let whole = tool(
        &core_with(&fixture().snap, visibility()),
        "alice",
        "read_file",
        json!({"repo": "fixtures/alpha", "path": "src/main.go"}),
    )
    .unwrap();
    let want: Vec<(u64, String)> =
        serde_json::from_value(whole["results"]["lines"].clone()).unwrap();
    assert_eq!(pg.results.lines, want);
    assert!(windows > 2, "cut into {windows} windows");
    assert!(
        pg.complete && pg.truncation_reason.is_none(),
        "continued cuts are not a shortfall"
    );
}

#[test]
fn permalink_steps() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let main = tip("fixtures/alpha", "refs/heads/main");
    let rel = tip("fixtures/alpha", "refs/heads/release-1.0");
    let fx = tip("fixtures/alpha", "refs/heads/feature-x");
    let get = |q: &str| s.get(&format!("/file?repo=fixtures%2Falpha&{q}"), Some(&c), &[]);

    // Step 0: a malformed at is refused by the request alone.
    for bad in ["abc", "zz", &main[..39], &format!("{main}0")] {
        let r = get(&format!("ref=main&path=README.md&at={bad}"));
        assert_eq!(r.status, 400, "{bad}");
        assert!(
            r.text().contains("error code <code>invalid_commit</code>"),
            "{bad}"
        );
    }
    // Step 1: pinned; upper case is canonicalized.
    let r = get(&format!(
        "ref=main&path=README.md&at={}",
        main.to_uppercase()
    ));
    assert_eq!(r.status, 200);
    let t = r.text();
    assert!(
        t.contains(&format!("Pinned at commit <code>{main}</code>.")),
        "{t}"
    );
    assert!(!t.contains(&main.to_uppercase()));
    assert!(
        t.contains(&format!("path=README.md&amp;at={main}&amp;lines=1#L1")),
        "links carry the canonical at"
    );
    // Step 2: main has moved past release-1.0's commit; the file is shown
    // from the first visible ref at that commit, in name order.
    let r = get(&format!("ref=main&path=config%2Fapp.yaml&at={rel}"));
    assert_eq!(r.status, 200);
    let t = r.text();
    assert!(
        t.contains(&format!("<code>main</code> has moved; shown from <code>refs/heads/release-1.0</code>, which is at the pinned commit <code>{rel}</code>.")),
        "{t}"
    );
    assert!(rows(&t).iter().any(|r| r.1.contains("version: \"1.0\"")));
    assert_eq!(
        permalink(&t).unwrap(),
        format!(
            "/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Frelease-1.0&path=config%2Fapp.yaml&at={rel}"
        )
    );
    // Step 2 from unknown_path: gone at the tip, present at the ref at `at`.
    let r = get(&format!("ref=main&path=src%2Ffeature_x.go&at={fx}&lines=3"));
    assert_eq!(r.status, 200, "{}", r.text());
    let t = r.text();
    assert!(t.contains("shown from <code>refs/heads/feature-x</code>"));
    assert!(rows(&t).iter().any(|r| r.1.contains("featureXHandler")));
    let sel: Vec<u64> = rows(&t)
        .iter()
        .filter(|r| r.2 == "sel")
        .map(|r| r.0)
        .collect();
    assert_eq!(sel, vec![3]);
    // Step 3: no visible ref at `at` (bob cannot see feature-x): the tip
    // under a notice, with the range muted.
    let cb = s.sign_in(BOB);
    let r = s.get(
        &format!("/file?repo=fixtures%2Falpha&ref=main&path=README.md&at={fx}&lines=1-2"),
        Some(&cb),
        &[],
    );
    assert_eq!(r.status, 200);
    let t = r.text();
    assert!(t.contains(&format!("This link was made at commit <code>{fx}</code>. <code>refs/heads/main</code> is now at <code>{main}</code>")), "{t}");
    assert!(t.contains("Line numbers may have moved."));
    assert!(!t.contains("Not all refs"));
    let muted: Vec<u64> = rows(&t)
        .iter()
        .filter(|r| r.2 == "sel old")
        .map(|r| r.0)
        .collect();
    assert_eq!(muted, vec![1, 2]);
    // ... and the unknown_path page under the same notice.
    let r = s.get(
        &format!("/file?repo=fixtures%2Falpha&ref=main&path=src%2Ffeature_x.go&at={fx}"),
        Some(&cb),
        &[],
    );
    assert_eq!(r.status, 404);
    let t = r.text();
    assert!(t.contains("error code <code>unknown_path</code>"));
    assert!(t.contains(&format!(
        "This link was made at commit <code>{fx}</code>. Only branch and tag tips"
    )));
    // unknown_repo and unknown_ref end at step 1.
    for (q, code, heading) in [
        (
            format!("/file?repo=fixtures%2Fnope&ref=main&path=README.md&at={main}"),
            "unknown_repo",
            "Repository not found",
        ),
        (
            format!("/file?repo=fixtures%2Falpha&ref=nope&path=README.md&at={main}"),
            "unknown_ref",
            "Ref not found",
        ),
    ] {
        let r = s.get(&q, Some(&c), &[]);
        assert_eq!(r.status, 404);
        assert!(
            r.text()
                .contains(&format!("error code <code>{code}</code>"))
        );
        // A sentence, not the code, as the heading (live check U4).
        assert!(r.text().contains(&format!("<h2>{heading}</h2>")), "{q}");
        assert!(!r.text().contains("This link was made"), "{q}");
    }
}

#[test]
fn capped_ref_list_says_not_all_refs_were_checked() {
    // A response cap that cuts list_refs: the permalink search is partial
    // and the notice says so.
    let core = Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        visibility(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            budgets: Budgets {
                response_bytes: 600,
                ..Budgets::default()
            },
            ..CoreConfig::default()
        },
    );
    let refs = tool(
        &core,
        "alice",
        "list_refs",
        json!({"repo": "fixtures/alpha"}),
    )
    .unwrap();
    assert_eq!(refs["truncation_reason"]["kind"], json!("cap"), "{refs}");
    let shown: Vec<&str> = refs["results"]["refs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert!(!shown.contains(&"refs/tags/v1.0"), "{shown:?}");
    let s = serve(core, tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    // A commit no listed ref is at.
    let at = "0123456789abcdef0123456789abcdef01234567";
    let t = s
        .get(
            &format!("/file?repo=fixtures%2Falpha&ref=main&path=README.md&at={at}"),
            Some(&c),
            &[],
        )
        .text();
    assert!(
        t.contains("Not all refs could be checked: the ref list was cut."),
        "{t}"
    );
    assert!(
        t.contains("The ref list was cut at"),
        "the switcher says so too"
    );
}

#[test]
fn permalinks_and_switcher_leak_nothing() {
    let s = serve(core(), tokens(), None, |_| {});
    let ca = s.sign_in(ALICE);
    let cb = s.sign_in(BOB);
    let fx = tip("fixtures/alpha", "refs/heads/feature-x");
    let nowhere = "0123456789abcdef0123456789abcdef01234567";
    // A pinned link at a hidden ref's tip and one at a commit that does
    // not exist give bob the same page.
    for path in ["README.md", "src%2Ffeature_x.go"] {
        let hidden = s.get(
            &format!("/file?repo=fixtures%2Falpha&ref=main&path={path}&at={fx}&lines=2"),
            Some(&cb),
            &[],
        );
        let absent = s.get(
            &format!("/file?repo=fixtures%2Falpha&ref=main&path={path}&at={nowhere}&lines=2"),
            Some(&cb),
            &[],
        );
        assert_eq!(hidden.status, absent.status, "{path}");
        assert_eq!(
            mask_csrf(&hidden.text()).replace(&fx, "AT"),
            mask_csrf(&absent.text()).replace(nowhere, "AT"),
            "{path}"
        );
    }
    // The switcher lists exactly bob's list_refs.
    let t = s
        .get("/file?repo=fixtures%2Falpha&path=README.md", Some(&cb), &[])
        .text();
    let refs = tool(
        &core(),
        "bob",
        "list_refs",
        json!({"repo": "fixtures/alpha"}),
    )
    .unwrap();
    let mut want: Vec<String> = refs["results"]["refs"]
        .as_array()
        .unwrap()
        .iter()
        // The default branch is offered as "no ref" (its value is empty).
        .map(|r| {
            if r["is_default"] == true {
                String::new()
            } else {
                r["name"].as_str().unwrap().to_string()
            }
        })
        .collect();
    want.sort_by_key(|n| n.starts_with("refs/tags/"));
    assert_eq!(options(&t), want);
    assert!(!t.contains("feature-x"));
    // alice's permalink into the fork, opened by bob, is the page for a
    // repo that does not exist.
    let ta = s
        .get(
            "/file?repo=fixtures%2Falpha-fork&path=src%2Fhttp_client.go",
            Some(&ca),
            &[],
        )
        .text();
    let link = permalink(&ta).unwrap();
    assert!(link.contains("alpha-fork"));
    let shared = s.get(&link, Some(&cb), &[]);
    let fake = s.get(&link.replace("alpha-fork", "alpha-fake"), Some(&cb), &[]);
    assert_eq!(shared.status, 404);
    assert_eq!(shared.status, fake.status);
    assert_eq!(
        mask_csrf(&shared.text()).replace("alpha-fork", "X"),
        mask_csrf(&fake.text()).replace("alpha-fake", "X")
    );
    // Same for a hidden ref (feature-x) against a missing one.
    let hidden = s.get(
        "/file?repo=fixtures%2Falpha&ref=feature-x&path=src%2Ffeature_x.go&lines=1",
        Some(&cb),
        &[],
    );
    let missing = s.get(
        "/file?repo=fixtures%2Falpha&ref=feature-y&path=src%2Ffeature_x.go&lines=1",
        Some(&cb),
        &[],
    );
    assert_eq!(hidden.status, 404);
    assert_eq!(
        mask_csrf(&hidden.text()).replace("feature-x", "F"),
        mask_csrf(&missing.text()).replace("feature-y", "F")
    );
}

#[test]
fn search_rows_link_to_pinned_lines_and_marks_are_real_matches() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s
        .get(
            "/search?q=NewHttpClient&refs=refs%2F**&ctx=0",
            Some(&c),
            &[],
        )
        .text();
    let main = tip("fixtures/alpha", "refs/heads/main");
    let pinned = format!(
        "/file?repo=fixtures%2Falpha&amp;ref=refs%2Fheads%2Fmain&amp;path=src%2Fhttp_client.go&amp;at={main}"
    );
    assert!(
        t.contains(&format!("<a href=\"{pinned}\"><span class=\"path\">")),
        "{t}"
    );
    assert!(
        t.contains(&format!("{pinned}&amp;lines=")),
        "line numbers link to the line"
    );
    assert!(t.contains("<mark>NewHttpClient</mark>"));
    // A line link opens the pinned line.
    let href = urls(&t)
        .into_iter()
        .find(|u| u.contains("http_client.go") && u.contains("lines="))
        .unwrap();
    let r = s.get(&href, Some(&c), &[]);
    assert_eq!(r.status, 200);
    let line: u64 = href.rsplit("#L").next().unwrap().parse().unwrap();
    let t = r.text();
    assert!(t.contains("Pinned at commit"));
    assert!(
        rows(&t)
            .iter()
            .any(|r| r.0 == line && r.2 == "sel" && r.1.contains("NewHttpClient"))
    );
}

#[test]
fn file_view_logs_one_line_per_call() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    std::fs::write(&key, "ab".repeat(32)).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let path = dir.path().join("log.jsonl");
    let log = Arc::new(
        lanternfish_server::query_log::QueryLog::open(
            &path,
            &key,
            1 << 20,
            Arc::new(ManualClock::fixed()),
        )
        .unwrap(),
    );
    let s = serve(core(), tokens(), None, move |cfg| cfg.query_log = Some(log));
    let c = s.sign_in(ALICE);
    let r = s.get("/file?repo=fixtures%2Falpha&path=README.md", Some(&c), &[]);
    assert_eq!(r.status, 200);
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let tools: Vec<(&str, &str)> = lines
        .iter()
        .map(|l| {
            (
                l["transport"].as_str().unwrap(),
                l["tool"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(tools, vec![("ui", "read_file"), ("ui", "list_refs")]);
}

// ------------------------------------------------------- review findings

/// An attribute value (entities already decoded by `html_tokens`) with
/// its hexadecimal character references decoded, as a browser does.
fn attr_value(v: &str) -> String {
    let mut out = String::new();
    let mut rest = v;
    while let Some(i) = rest.find("&#x") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 3..];
        let j = tail.find(';').unwrap();
        let cp = u32::from_str_radix(&tail[..j], 16).unwrap();
        out.push(char::from_u32(cp).unwrap());
        rest = &tail[j + 1..];
    }
    out.push_str(rest);
    out
}

/// The decoded `value` of every `<input name=…>` and `<option>` on a page,
/// as `(name, value)` (`option` for options).
fn form_values(html: &str) -> Vec<(String, String)> {
    html_tokens(html)
        .into_iter()
        .filter_map(|t| match t {
            Tok::Open(n, a) if n == "input" || n == "option" => {
                let get = |k: &str| a.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone());
                let name = if n == "option" {
                    "option".to_string()
                } else {
                    get("name")?
                };
                Some((name, attr_value(&get("value")?)))
            }
            _ => None,
        })
        .collect()
}

const RTL_PATH: &str = "a\u{202E}b.txt";
const RTL_REF: &str = "refs/heads/rtl\u{202E}x";

fn rtl_core() -> Core {
    static S: OnceLock<(tempfile::TempDir, Arc<dyn IndexSnapshot>)> = OnceLock::new();
    let (_, snap) = S.get_or_init(|| {
        let dir = crate::web::dirs::static_tempdir();
        let root = dir.path().to_path_buf();
        let m = corpus::make_corpus(
            &root,
            "t",
            vec![(
                "weird/repo",
                "main",
                vec![
                    ("main", vec![(RTL_PATH, "main text\n".to_string())]),
                    ("release", vec![(RTL_PATH, "release text\n".to_string())]),
                    ("rtl\u{202E}x", vec![(RTL_PATH, "rtl text\n".to_string())]),
                ],
            )],
        );
        let snap = corpus::build_index(&m, &root.join("idx"));
        (dir, snap)
    });
    big_core(
        Arc::new(SwappableSource::new(snap.clone())),
        LeaseConfig::default(),
    )
}

#[test]
fn form_values_submit_the_real_names() {
    let s = serve(rtl_core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let r = s.get(
        &format!("/file?repo=weird%2Frepo&path={}", enc(RTL_PATH)),
        Some(&c),
        &[],
    );
    assert_eq!(r.status, 200, "{}", r.text());
    let t = r.text();
    let vals = form_values(&t);
    let get = |k: &str| {
        vals.iter()
            .filter(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(get("repo"), vec!["weird/repo".to_string()]);
    assert_eq!(get("path"), vec![RTL_PATH.to_string()], "{t}");
    let opts = get("option");
    assert!(opts.contains(&RTL_REF.to_string()), "{opts:?}");
    assert!(!t.contains("U+202E\""), "no placeholder in a value");
    // Submitting the switcher as a browser would reaches each ref.
    for (rf, want) in [
        ("refs/heads/release", "release text"),
        (RTL_REF, "rtl text"),
    ] {
        let q = format!(
            "/file?repo={}&path={}&ref={}",
            enc(&get("repo")[0]),
            enc(&get("path")[0]),
            enc(rf)
        );
        let r = s.get(&q, Some(&c), &[]);
        assert_eq!(r.status, 200, "{rf}: {}", r.text());
        assert!(rows(&r.text()).iter().any(|x| x.1 == want), "{rf}");
    }
    // The header query box and the refs box keep the query as typed.
    let q = "file:a\u{202E}b";
    let r = s.get(
        &format!("/search?q={}&refs={}", enc(q), enc(RTL_REF)),
        Some(&c),
        &[],
    );
    let vals = form_values(&r.text());
    assert!(vals.contains(&("q".to_string(), q.to_string())), "{vals:?}");
    assert!(
        vals.contains(&("refs".to_string(), RTL_REF.to_string())),
        "{vals:?}"
    );
}

#[test]
fn pinned_step_two_falls_back_when_the_path_is_not_at_the_pin() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let main = tip("fixtures/alpha", "refs/heads/main");
    let fx = tip("fixtures/alpha", "refs/heads/feature-x");
    let get = |q: &str| s.get(&format!("/file?repo=fixtures%2Falpha&{q}"), Some(&c), &[]);
    // (a) The file is at feature-x's tip but not at main, the only ref at
    // the pinned commit: step 3 shows the tip, not main's unknown_path.
    let r = get(&format!("ref=feature-x&path=src%2Ffeature_x.go&at={main}"));
    assert_eq!(r.status, 200, "{}", r.text());
    let t = r.text();
    assert!(!t.contains("has moved"), "{t}");
    assert!(
        t.contains(&format!(
            "This link was made at commit <code>{main}</code>. <code>refs/heads/feature-x</code> is now at <code>{fx}</code>"
        )),
        "{t}"
    );
    assert!(rows(&t).iter().any(|r| r.1.contains("featureXHandler")));
    // (b) main is at the pinned commit and has no such path: main has not
    // moved, so the page never says it has, and the pinned version is
    // available, so the page never says it is not (web UI LOW B6).
    // With no `ref`, the asked ref is the default
    // branch (RA-13).
    for rf in [
        Some("main"),
        Some("refs/heads/main"),
        Some("heads/main"),
        None,
    ] {
        let q = match rf {
            Some(rf) => format!("ref={}&path=nope.go&at={main}", enc(rf)),
            None => format!("path=nope.go&at={main}"),
        };
        let r = get(&q);
        assert_eq!(r.status, 404, "{rf:?}");
        let t = r.text();
        assert!(t.contains("error code <code>unknown_path</code>"), "{rf:?}");
        assert!(!t.contains("has moved"), "{rf:?}: {t}");
        assert!(
            t.contains(&format!(
                "<p class=\"pin warn\" role=\"status\"><code>refs/heads/main</code> is at the pinned commit <code>{main}</code>; this path does not exist there.</p>"
            )),
            "{rf:?}: {t}"
        );
        assert!(!t.contains("not available"), "{rf:?}: {t}");
    }
    // A ref that is not at the pin keeps step 3's notice over the
    // unknown_path page.
    let r = get(&format!("ref=feature-x&path=nope.go&at={main}"));
    assert_eq!(r.status, 404);
    let t = r.text();
    assert!(t.contains("so the pinned version is not available"), "{t}");
    assert!(!t.contains("this path does not exist there"), "{t}");
}

#[test]
fn permalink_with_a_selection_scrolls_to_it() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let main = tip("fixtures/alpha", "refs/heads/main");
    for (lines, frag) in [("20", "#L20"), ("3-7", "#L3")] {
        let r = s.get(
            &format!(
                "/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fhttp_client.go&lines={lines}"
            ),
            Some(&c),
            &[],
        );
        assert_eq!(r.status, 200, "{}", r.text());
        let p = permalink(&r.text()).unwrap();
        assert_eq!(
            p,
            format!(
                "/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fhttp_client.go&at={main}&lines={lines}{frag}"
            )
        );
    }
    // Without a selection, no fragment.
    let r = s.get(
        "/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fhttp_client.go",
        Some(&c),
        &[],
    );
    assert!(!permalink(&r.text()).unwrap().contains('#'));
}

// ------------------------------------------- web UI LOW B2, B3, B7

const CRLF_TEXT: &str = "alpha one\r\nbeta two\r\nmid\rline\r\nlast\r\n";

fn crlf_core() -> Core {
    static S: OnceLock<(tempfile::TempDir, Arc<dyn IndexSnapshot>)> = OnceLock::new();
    let (_, snap) = S.get_or_init(|| {
        let dir = crate::web::dirs::static_tempdir();
        let root = dir.path().to_path_buf();
        let m = corpus::make_corpus(
            &root,
            "t",
            vec![(
                "crlf/repo",
                "main",
                vec![("main", vec![("dos.txt", CRLF_TEXT.to_string())])],
            )],
        );
        let snap = corpus::build_index(&m, &root.join("idx"));
        (dir, snap)
    });
    big_core(
        Arc::new(SwappableSource::new(snap.clone())),
        LeaseConfig::default(),
    )
}

/// B2: a CRLF line shows no `U+000D` marker, in the file view and in
/// search snippets; a CR inside a line keeps its marker; the tool's output
/// keeps every `\r`.
#[test]
fn crlf_lines_show_no_marker() {
    // The tools are unchanged: each line still ends in `\r`.
    let want = tool(
        &crlf_core(),
        "alice",
        "read_file",
        json!({"repo": "crlf/repo", "path": "dos.txt"}),
    )
    .unwrap();
    let tool_lines: Vec<(u64, String)> =
        serde_json::from_value(want["results"]["lines"].clone()).unwrap();
    assert_eq!(
        tool_lines,
        vec![
            (1, "alpha one\r".to_string()),
            (2, "beta two\r".to_string()),
            (3, "mid\rline\r".to_string()),
            (4, "last\r".to_string()),
        ]
    );
    let s = serve(crlf_core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let r = s.get("/file?repo=crlf%2Frepo&path=dos.txt", Some(&c), &[]);
    assert_eq!(r.status, 200, "{}", r.text());
    let t = r.text();
    let got: Vec<(u64, String)> = rows(&t).into_iter().map(|(n, s, _)| (n, s)).collect();
    assert_eq!(
        got,
        vec![
            (1, "alpha one".to_string()),
            (2, "beta two".to_string()),
            (3, "mid\rline".to_string()),
            (4, "last".to_string()),
        ]
    );
    assert_eq!(t.matches("U+000D").count(), 1, "{t}");
    // Search snippets: the same lines, the same one marker.
    let r = s.get("/search?q=e", Some(&c), &[]);
    assert_eq!(r.status, 200, "{}", r.text());
    let t = r.text();
    assert!(t.contains("<code>b<mark>e</mark>ta two</code>"), "{t}");
    assert!(t.contains("<code>alpha on<mark>e</mark></code>"), "{t}");
    assert_eq!(t.matches("U+000D").count(), 1, "{t}");
    let r = s.get("/search?q=beta&ctx=0", Some(&c), &[]);
    let t = r.text();
    assert!(t.contains("<mark>beta</mark> two</code>"), "{t}");
    assert!(!t.contains("U+000D"), "{t}");
    // With context (§16.2) line 3 is a context line, with its one marker.
    let t = s.get("/search?q=beta", Some(&c), &[]).text();
    assert_eq!(t.matches("U+000D").count(), 1, "{t}");
    assert!(t.contains("<tr class=\"ctx\">"), "{t}");
}

/// B3: `lines=a` past the end of a file, with `a` on a later page than the
/// last one: the refusal names `a`, not the page start.
#[test]
fn lines_far_past_the_end_name_the_line_asked() {
    let b = big();
    let src = Arc::new(SwappableSource::new(b.full.clone()));
    let s = serve(
        big_core(src, LeaseConfig::default()),
        tokens_for(&[(ALICE, "alice", "alice@example.test")]),
        None,
        |_| {},
    );
    let c = s.sign_in(ALICE);
    // 4,500 lines: these pages start at 6001 and 8001.
    for (q, offset, start) in [("lines=6500", 6500, 6001), ("lines=8002-8010", 8002, 8001)] {
        let r = s.get(
            &format!("/file?repo=big%2Frepo&path=big.txt&{q}"),
            Some(&c),
            &[],
        );
        assert_eq!(r.status, 400, "{q}");
        let t = r.text();
        assert!(
            t.contains("error code <code>invalid_argument</code>"),
            "{q}"
        );
        assert!(
            t.contains(&format!("offset {offset} is past the end (4500 lines)")),
            "{q}: names the line asked\n{t}"
        );
        assert!(!t.contains(&format!("offset {start} ")), "{q}: {t}");
        assert!(rows(&t).is_empty(), "{q}");
    }
    // `from` is still passed verbatim: its own value is named.
    let r = s.get(
        "/file?repo=big%2Frepo&path=big.txt&from=6001&lines=6500",
        Some(&c),
        &[],
    );
    assert_eq!(r.status, 400);
    assert!(
        r.text()
            .contains("offset 6001 is past the end (4500 lines)")
    );
}

/// B7: the attributes `app.js` relies on for line selection (click and
/// keyboard): `table.file` with `data-base`, one `th a` per line whose
/// text is the line number, rows `id="L<n>"`. The server emits no
/// `tabindex` on line links: the roving tab stop is set by script only, so
/// the page without JavaScript is unchanged.
#[test]
fn file_page_carries_the_attributes_app_js_uses() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let r = s.get(
        "/file?repo=fixtures%2Falpha&path=src%2Fmain.go",
        Some(&c),
        &[],
    );
    assert_eq!(r.status, 200);
    let t = r.text();
    let toks = html_tokens(&t);
    let attr =
        |a: &[(String, String)], k: &str| a.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let table = toks
        .iter()
        .find_map(|x| match x {
            Tok::Open(n, a) if n == "table" && attr(a, "class").as_deref() == Some("code file") => {
                Some(a.clone())
            }
            _ => None,
        })
        .expect("table.file");
    assert_eq!(
        attr(&table, "data-base").as_deref(),
        Some("/file?repo=fixtures%2Falpha&path=src%2Fmain.go")
    );
    let n = rows(&t).len();
    assert!(n > 3);
    // Each row: <tr id="L<n>"><th scope="row"><a href=…>n</a></th>.
    for i in 1..=n {
        assert!(
            t.contains(&format!(
                "<tr id=\"L{i}\"><th scope=\"row\"><a href=\"/file?repo=fixtures%2Falpha&amp;path=src%2Fmain.go&amp;lines={i}#L{i}\">{i}</a></th>"
            )),
            "row {i}"
        );
    }
    assert!(
        !t.contains("tabindex"),
        "no server-set tabindex on a file page"
    );
    let perma = toks.iter().any(|x| {
        matches!(x, Tok::Open(n, a) if n == "a"
            && attr(a, "id").as_deref() == Some("permalink")
            && attr(a, "data-base").is_some())
    });
    assert!(perma, "permalink with data-base");
}
