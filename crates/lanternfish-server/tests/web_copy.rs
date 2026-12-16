//! Copy as tool call, the citation, "Go to line" and `Server-Timing`
//! (design `web-ui.md` §17.5, §17.6, §17.8 `web_copy.rs`).
//!
//! - The copy block's JSON parses to `{"name", "arguments"}`, and the
//!   arguments equal the call the page sent: the query log's line for that
//!   call (its `redact_args` only touches `snapshot`, `cursor` and
//!   `snippet`; the block drops `snapshot` and the UI sends neither of the
//!   others), and for `/file` and `/tree` the recorded call of the `pub`
//!   builders on every branch of §17.5 R5.
//! - No snapshot token, CSRF value or session cookie value in a block.
//! - Hostile input: the block is escaped, holds no placeholder span, has
//!   the benign skeleton, and decodes to the exact arguments.
//! - Hidden and nonexistent targets give the same block, name for name.
//! - The citation's three lines; a bidi name is marked and gets no Copy
//!   button. Copy buttons are `hidden` in the HTML; no CSS gives them a
//!   `display`.
//! - "Go to line": one 303 with `#L<a>` and no call, the page's own 400,
//!   the uniform signed-out answer.
//! - `Server-Timing` is held back (§17.6, Q4): absent on every response,
//!   signed-in pages included.
//! - The `t` and `l` keys and the Copy button names, by a static read of
//!   `app.js` and the page.
//! - Pages stay complete without JavaScript: the call text is in the
//!   HTML, every form is a GET form, nothing relies on a script.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/web.rs"]
mod web;

use std::sync::{Arc, OnceLock};

use corpus::make_corpus;
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::error::{ErrorCode, ToolError};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::RefSetVisibility;
use lanternfish_server::web::asset_sources;
use lanternfish_server::web::file::{Shown, build_traced, jump_target, render_page};
use lanternfish_server::web::search::search_args;
use lanternfish_server::web::url::{FileParams, SearchParams, decode_query};
use serde_json::{Value, json};
use web::*;

// ------------------------------------------------------------- helpers

const PRE: &str = "<pre class=\"calljson\" id=\"call-json\">";

/// The call block of a page: from `<details class="call"` to its
/// `</details>`.
fn details(t: &str) -> Option<&str> {
    let a = t.find("<details class=\"call\" id=\"call\">")?;
    let b = a + t[a..].find("</details>")?;
    Some(&t[a..b])
}

/// The block's JSON, decoded from the page text. Panics on markup inside
/// the `<pre>`.
fn block_json(t: &str) -> Option<Value> {
    let a = t.find(PRE)? + PRE.len();
    let b = a + t[a..].find("</pre>").unwrap();
    let inner = &t[a..b];
    assert!(!inner.contains('<'), "markup in the call text: {inner}");
    Some(serde_json::from_str(&unescape(inner)).unwrap_or_else(|e| panic!("{e}: {inner}")))
}

/// `arguments` without `snapshot`.
fn no_snapshot(v: &Value) -> Value {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("snapshot");
    }
    v
}

/// The query-log lines of a server as `(transport, tool, args)`.
fn log_lines(path: &std::path::Path) -> Vec<(String, String, Value)> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            (
                v["transport"].as_str().unwrap().to_string(),
                v["tool"].as_str().unwrap().to_string(),
                v["args"].clone(),
            )
        })
        .collect()
}

/// A server over `core` with a query log.
fn log_server(core: Core) -> (Srv, std::path::PathBuf, tempfile::TempDir) {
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
    let s = serve(core, tokens(), None, move |cfg| cfg.query_log = Some(log));
    (s, path, dir)
}

fn tip(repo: &str, rf: &str) -> String {
    fixture()
        .manifest
        .repo(repo)
        .unwrap()
        .refs
        .iter()
        .find(|r| r.name == rf)
        .unwrap_or_else(|| panic!("{repo} {rf}"))
        .commit
        .clone()
}

/// A recording caller as alice through the UI transport, with an
/// optional failure injected on the `n`-th call of `tool` (0-based).
fn recording<'a>(
    core: &'a Core,
    log: &'a mut Vec<(String, Value)>,
    fail: Option<(&'a str, usize, ErrorCode)>,
) -> impl FnMut(&str, &Value) -> Result<Value, ToolError> + 'a {
    let mut seen = 0usize;
    move |tool: &str, args: &Value| {
        log.push((tool.to_string(), args.clone()));
        if let Some((t, n, code)) = fail
            && t == tool
        {
            let hit = seen == n;
            seen += 1;
            if hit {
                return Err(ToolError::new(code));
            }
        }
        tools::call_as(
            core,
            &Principal::user("alice"),
            tool,
            args,
            CancelToken::new(),
            true,
        )
        .map(|o| o.structured)
    }
}

fn file_params(q: &str) -> FileParams {
    FileParams::from_pairs(&decode_query(q).unwrap())
}

// --------------------------------------------------------- nav corpus

struct NavFx {
    _dir: tempfile::TempDir,
    _m: Manifest,
    snap: Arc<dyn IndexSnapshot>,
}

fn nav_fx() -> &'static NavFx {
    static F: OnceLock<NavFx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = crate::web::dirs::static_tempdir();
        let m = make_corpus(
            &dir.path().join("mirrors"),
            "webcopy",
            vec![
                (
                    "h/acme/api",
                    "main",
                    vec![(
                        "main",
                        vec![(
                            "src/config.go",
                            "package config\n\nfunc parseConfig() {}\n".into(),
                        )],
                    )],
                ),
                (
                    "h/acme/vault",
                    "main",
                    vec![(
                        "main",
                        vec![("src/vault.go", "package v\nfunc parseConfig() {}\n".into())],
                    )],
                ),
            ],
        );
        let d = dir.path().join("nav");
        std::fs::create_dir_all(&d).unwrap();
        SpikeEngine::legacy_d2()
            .with_nav(NavBuild::in_process())
            .index(&m, &d)
            .unwrap();
        let snap: Arc<dyn IndexSnapshot> = Arc::new(
            SpikeSnapshot::open(&m, &d, 1)
                .unwrap()
                .with_nav(NavBuild::in_process().scheme())
                .unwrap(),
        );
        NavFx {
            _dir: dir,
            _m: m,
            snap,
        }
    })
}

/// alice reads both repos; bob reads `api` only (`vault` is hidden).
fn nav_core() -> Core {
    let alice: &[&str] = &["h/acme/*"];
    let bob: &[&str] = &["h/acme/api"];
    let vis =
        RefSetVisibility::from_rules([("alice", alice), ("bob", bob)], ManualClock::fixed().now())
            .unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(nav_fx().snap.clone())),
        Arc::new(vis),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Default, None)
                .unwrap()
                .with_nav(true)
                .unwrap(),
            ..Default::default()
        },
    )
}

// ------------------------------------------- the block is the call sent

#[test]
fn block_equals_the_logged_call_on_every_page() {
    let (s, log, _d) = log_server(core());
    let c = s.sign_in(ALICE);
    let main = tip("fixtures/alpha", "refs/heads/main");
    let pages = [
        "/search?q=func",
        "/search?q=select%3Afile+func",
        "/search?q=select%3Arepo+func&refs=refs%2F**",
        "/search?q=func&repo=fixtures%2Falpha&dir=src&k=3&ctx=5",
        "/search?q=func&lpf=all",
        "/search?q=nothing_matches_this_zzz",
        // Refused by the tool: the block is still the call sent.
        "/search?q=func&refs=%40",
        "/explain?q=func&refs=refs%2Fheads%2Fmain",
        "/explain?q=func&refs=%40",
        "/find?q=main",
        "/find?q=src%2F*.go&repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&k=2",
        "/find?q=%2Fsrc%2F*.go",
        "/tree?repo=fixtures%2Falpha",
        "/tree?repo=fixtures%2Falpha&path=src",
        "/tree?repo=fixtures%2Fnope",
        "/file?repo=fixtures%2Falpha&path=src%2Fmain.go",
        "/file?repo=fixtures%2Falpha&path=src%2Fmain.go&lines=2-3",
        "/file?repo=fixtures%2Falpha&path=nope.go",
        // R89: the compare page's one call, listed, a file view, refused.
        "/compare?repo=fixtures%2Falpha&base=v0.9&head=main",
        "/compare?repo=fixtures%2Falpha&base=v0.9&head=main&path=src%2Fmain.go",
        "/compare?repo=fixtures%2Falpha&base=nope&head=main",
    ];
    let mut pinned =
        format!("/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fmain.go&at={main}");
    let pages: Vec<String> = pages
        .iter()
        .map(|p| p.to_string())
        .chain([std::mem::take(&mut pinned)])
        .collect();
    for u in &pages {
        let before = log_lines(&log).len();
        let r = s.get(u, Some(&c), &[]);
        let t = r.text();
        let lines = log_lines(&log);
        let mine = &lines[before..];
        assert!(!mine.is_empty(), "{u}: no call logged");
        assert!(mine.iter().all(|(tr, _, _)| tr == "ui"), "{u}");
        let b = block_json(&t).unwrap_or_else(|| panic!("{u}: no block\n{t}"));
        let name = b["name"].as_str().unwrap();
        let args = &b["arguments"];
        assert_eq!(b.as_object().unwrap().len(), 2, "{u}");
        // The shown call is the first call on these pages (§17.5): the
        // search, the explain, the glob, the `list_tree`, the first
        // `read_file`.
        let (_, tool, logged) = &mine[0];
        assert_eq!(name, tool, "{u}");
        assert_eq!(args, &no_snapshot(logged), "{u}");
        // `/search` and `/explain`: the pure function the handler sends.
        if u.starts_with("/search") || u.starts_with("/explain") {
            let q = u.split_once('?').unwrap().1;
            let p = SearchParams::from_pairs(&decode_query(q).unwrap());
            assert_eq!(args, &search_args(&p).unwrap(), "{u}");
        }
        // Only one block per page.
        assert_eq!(t.matches("<details class=\"call\"").count(), 1, "{u}");
    }
}

#[test]
fn no_block_without_a_call() {
    let (s, log, _d) = log_server(core());
    let c = s.sign_in(ALICE);
    for u in [
        "/search",
        "/search?q=func&ctx=x",
        "/explain",
        "/explain?q=func&ctx=99",
        "/find",
        "/tree?repo=fixtures%2Falpha&at=xyz",
        "/file?repo=fixtures%2Falpha&path=src%2Fmain.go&lines=x",
        "/file?repo=fixtures%2Falpha&path=src%2Fmain.go&at=xyz",
        "/symbol?sym=main",
        "/compare",
        "/compare?repo=fixtures%2Falpha&head=main",
    ] {
        let before = log_lines(&log).len();
        let t = s.get(u, Some(&c), &[]).text();
        assert_eq!(log_lines(&log).len(), before, "{u}: a call was made");
        assert!(details(&t).is_none(), "{u}: block without a call\n{t}");
    }
}

#[test]
fn symbol_block_equals_the_logged_call() {
    let (s, log, _d) = log_server(nav_core());
    let c = s.sign_in(ALICE);
    for u in [
        "/symbol?sym=parseConfig",
        "/symbol?sym=parseConfig&kind=references&repo=h%2Facme%2Fapi",
        "/symbol?sym=parseConfig&repo=h%2Facme%2Fapi&ref=refs%2Fheads%2Fnope",
    ] {
        let before = log_lines(&log).len();
        let t = s.get(u, Some(&c), &[]).text();
        let lines = log_lines(&log);
        assert_eq!(lines.len(), before + 1, "{u}");
        let b = block_json(&t).unwrap_or_else(|| panic!("{u}\n{t}"));
        assert_eq!(b["name"], json!(lines[before].1), "{u}");
        assert_eq!(b["arguments"], no_snapshot(&lines[before].2), "{u}");
        assert!(
            details(&t).unwrap().contains("needs code navigation"),
            "{u}"
        );
    }
    // A request the page refuses itself makes no call and has no block.
    let t = s.get("/symbol?sym=x&in=repo", Some(&c), &[]).text();
    assert!(details(&t).is_none());
}

/// `/file`: the block is the call `build_traced` recorded on each branch
/// of §17.5 R5, minus `snapshot`.
#[test]
fn file_block_is_the_shown_call_on_every_branch() {
    let core = core();
    let main = tip("fixtures/alpha", "refs/heads/main");
    let rel = tip("fixtures/alpha", "refs/heads/release-1.0");
    let base = "repo=fixtures%2Falpha&path=src%2Fmain.go";
    // (query, injected failure, the index of the expected shown call, its
    // tool)
    type Case<'a> = (String, Option<(&'a str, usize, ErrorCode)>, usize, &'a str);
    let cases: Vec<Case> = vec![
        // Plain: the first window.
        (base.into(), None, 0, "read_file"),
        // Pinned, exact: the first window.
        (
            format!("{base}&ref=refs%2Fheads%2Fmain&at={main}"),
            None,
            0,
            "read_file",
        ),
        // Step 3 (no ref at the pin): step 1's window under the notice.
        (
            format!("{base}&ref=refs%2Fheads%2Fmain&at={}", "0".repeat(40)),
            None,
            0,
            "read_file",
        ),
        // Step 1 refused: that call.
        ("repo=fixtures%2Fnope&path=a".into(), None, 0, "read_file"),
        // `lines` past the end on a later page: step 1's start is past the
        // end too, and the probe at `a` replaces its refusal (B3).
        (format!("{base}&lines=99999"), None, 1, "read_file"),
        // `lines` past the end of a one-page file: the probe after the
        // window.
        (format!("{base}&lines=500"), None, 1, "read_file"),
        // The ref switcher's `list_refs` refused: that call.
        (
            base.into(),
            Some(("list_refs", 0, ErrorCode::SnapshotExpired)),
            1,
            "list_refs",
        ),
        // Step 2's `list_refs` refused.
        (
            format!("{base}&ref=refs%2Fheads%2Fmain&at={rel}"),
            Some(("list_refs", 0, ErrorCode::SnapshotExpired)),
            1,
            "list_refs",
        ),
        // Step 2's read refused (not `unknown_path`): that read.
        (
            format!(
                "repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=config%2Fapp.yaml&at={rel}"
            ),
            Some(("read_file", 1, ErrorCode::SnapshotExpired)),
            2,
            "read_file",
        ),
    ];
    let assets = lanternfish_server::web::asset_paths();
    for (q, fail, want, tool) in cases {
        let p = file_params(&q);
        let mut rec = Vec::new();
        let (v, shown) = {
            let mut call = recording(&core, &mut rec, fail);
            build_traced(&mut call, &p, false)
        };
        let shown = shown.unwrap_or_else(|| panic!("{q}: nothing recorded"));
        assert!(want < rec.len(), "{q}: {rec:?}");
        assert_eq!(rec[want].0, tool, "{q}: {rec:?}");
        assert_eq!(
            shown,
            json!({"name": tool, "arguments": rec[want].1}),
            "{q}: {rec:?}"
        );
        // The rendered block is that call without `snapshot`.
        let (_, t) = render_page(
            &p,
            &v,
            Some(Shown {
                call: &shown,
                origin: "https://lf.example",
            }),
            &assets,
            Some(("alice", "c")),
        );
        let b = block_json(&t).unwrap();
        assert_eq!(b["name"], json!(tool), "{q}");
        assert_eq!(b["arguments"], no_snapshot(&rec[want].1), "{q}");
        assert!(!details(&t).unwrap().contains("snapshot\""), "{q}");
    }
    // A request the page refuses before any call records nothing.
    for q in [format!("{base}&lines=0"), format!("{base}&at=xyz")] {
        let mut rec = Vec::new();
        let (_, shown) = {
            let mut call = recording(&core, &mut rec, None);
            build_traced(&mut call, &file_params(&q), false)
        };
        assert!(rec.is_empty() && shown.is_none(), "{q}");
    }
}

/// `/tree`: `list_tree`, or the follow-up `list_refs` whose refusal is the
/// page.
#[test]
fn tree_block_is_the_shown_call() {
    use lanternfish_server::web::browse::{build_tree, render_tree};
    use lanternfish_server::web::url::TreeParams;
    let core = core();
    let assets = lanternfish_server::web::asset_paths();
    for (q, fail, want, tool) in [
        ("repo=fixtures%2Falpha&path=src", None, 0, "list_tree"),
        ("repo=fixtures%2Fnope", None, 0, "list_tree"),
        (
            "repo=fixtures%2Falpha",
            Some(("list_refs", 0, ErrorCode::SnapshotExpired)),
            1,
            "list_refs",
        ),
    ] {
        let p = TreeParams::from_pairs(&decode_query(q).unwrap());
        let mut rec = Vec::new();
        let v = {
            let mut call = recording(&core, &mut rec, fail);
            build_tree(&mut call, &p)
        };
        let (st, t) = render_tree(&p, &v, &assets, Some(("alice", "c")));
        let b = block_json(&t).unwrap_or_else(|| panic!("{q} {st}\n{t}"));
        assert_eq!(rec[want].0, tool, "{q}");
        assert_eq!(b["name"], json!(tool), "{q}");
        assert_eq!(b["arguments"], no_snapshot(&rec[want].1), "{q}");
    }
}

// ------------------------------------------ nothing but what was sent

#[test]
fn block_holds_no_token_or_session_value() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let session = c.split_once('=').unwrap().1.to_string();
    let main = tip("fixtures/alpha", "refs/heads/main");
    for u in [
        "/search?q=func".to_string(),
        "/explain?q=func".into(),
        "/find?q=main".into(),
        "/tree?repo=fixtures%2Falpha".into(),
        "/file?repo=fixtures%2Falpha&path=src%2Fmain.go&lines=2".into(),
        format!("/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fmain.go&at={main}"),
    ] {
        let t = s.get(&u, Some(&c), &[]).text();
        let d = details(&t).unwrap_or_else(|| panic!("{u}\n{t}"));
        let csrf = csrf_field(&t).unwrap();
        assert!(!d.contains(&csrf), "{u}: CSRF value in the block");
        assert!(!d.contains(&session), "{u}: session value in the block");
        assert!(!d.contains("\"snapshot\""), "{u}");
        assert!(!d.contains("&quot;snapshot&quot;"), "{u}");
        assert!(!d.contains("csrf"), "{u}");
        // Keys are only the call's: name and arguments.
        let b = block_json(&t).unwrap();
        assert!(b["arguments"].get("snapshot").is_none(), "{u}");
        assert!(!b["arguments"].to_string().contains("generation"), "{u}");
    }
}

#[test]
fn hostile_input_is_escaped_and_keeps_the_skeleton() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let hostile = [
        "<script>alert(1)</script>",
        "\"><img src=x>",
        "'&amp;",
        "\u{202E}gnp.exe",
        "x\u{2066}y\u{200E}\u{061C}",
        "\u{7f}\u{85}\t",
        "</pre></details>",
    ];
    for route in ["/search?q=", "/explain?q=", "/find?q=", "/symbol?sym="] {
        let benign = s
            .get(&format!("{route}{}", enc("benignxx")), Some(&c), &[])
            .text();
        let bd = details(&benign).map(skeleton);
        for h in hostile {
            let u = format!("{route}{}", enc(h));
            let t = s.get(&u, Some(&c), &[]).text();
            if route == "/symbol?sym=" {
                // Nav is off on this core: no call, no block.
                assert!(details(&t).is_none(), "{u}");
                continue;
            }
            let d = details(&t).unwrap_or_else(|| panic!("{u}\n{t}"));
            assert!(
                !d.contains("class=\"ph\""),
                "{u}: placeholder span in the block"
            );
            assert!(
                !d.chars()
                    .any(|c| c == '\u{202E}' || c == '\u{2066}' || c == '\u{85}')
            );
            assert_eq!(
                Some(skeleton(d)),
                bd,
                "{u}: content changed the block's tags"
            );
            let b = block_json(&t).unwrap();
            let sent = &b["arguments"];
            let want = match route {
                "/find?q=" => {
                    let p = lanternfish_server::web::url::FindParams::from_pairs(
                        &decode_query(&format!("q={}", enc(h))).unwrap(),
                    );
                    lanternfish_server::web::find::find_args(&p).unwrap()
                }
                _ => search_args(&SearchParams {
                    q: Some(h.to_string()),
                    ..Default::default()
                })
                .unwrap(),
            };
            assert_eq!(sent, &want, "{u}");
        }
    }
}

// ---------------------------------------- hidden equals nonexistent

/// As bob, a hidden repository or ref and a nonexistent one give the same
/// block, once the asked name is replaced by a fixed word.
#[test]
fn hidden_and_nonexistent_give_the_same_block() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(BOB);
    // (hidden, nonexistent, the words that tell them apart). A scoped
    // search sends the repo as an escaped regex, so names are compared
    // word by word.
    type Pair = (
        &'static str,
        &'static str,
        [(&'static str, &'static str); 2],
    );
    let pairs: [Pair; 2] = [
        (
            "fixtures/alpha-fork",
            "fixtures/zzzzz-yyyy",
            [("alpha", "zzzzz"), ("fork", "yyyy")],
        ),
        (
            "refs/heads/feature-x",
            "refs/heads/zzzzzzz-y",
            [("feature-x", "zzzzzzz-y"), ("", "")],
        ),
    ];
    let pages = |name: &str| -> Vec<String> {
        let e = enc(name);
        if name.starts_with("refs/") {
            vec![
                format!("/file?repo=fixtures%2Falpha&ref={e}&path=src%2Fmain.go"),
                format!("/tree?repo=fixtures%2Falpha&ref={e}"),
                format!("/find?q=main&repo=fixtures%2Falpha&ref={e}"),
                format!("/search?q=func&refs={e}"),
                format!("/explain?q=func&refs={e}"),
                format!("/compare?repo=fixtures%2Falpha&base=main&head={e}"),
            ]
        } else {
            vec![
                format!("/file?repo={e}&path=src%2Fmain.go"),
                format!("/tree?repo={e}"),
                format!("/find?q=main&repo={e}"),
                format!("/search?q=func&repo={e}"),
                format!("/explain?q=func&repo={e}"),
                format!("/compare?repo={e}&base=main&head=main&path=src%2Fmain.go"),
            ]
        }
    };
    let mut seen = 0;
    for (hidden, absent, words) in pairs {
        for (uh, ua) in pages(hidden).into_iter().zip(pages(absent)) {
            let ph = s.get(&uh, Some(&c), &[]);
            let pa = s.get(&ua, Some(&c), &[]);
            assert_eq!(ph.status, pa.status, "{uh}");
            let (th, ta) = (ph.text(), pa.text());
            let (dh, da) = (details(&th), details(&ta));
            assert!(dh.is_some(), "{uh}: positive control, no block\n{th}");
            let norm = |d: &str, hidden_side: bool| {
                let mut d = d.to_string();
                for (i, (h, a)) in words.iter().enumerate() {
                    let w = if hidden_side { h } else { a };
                    if !w.is_empty() {
                        d = d.replace(w, &format!("W{i}"));
                    }
                }
                d
            };
            assert_eq!(
                norm(dh.unwrap(), true),
                norm(da.unwrap(), false),
                "{uh} vs {ua}"
            );
            seen += 1;
        }
    }
    assert_eq!(seen, 12);
}

// --------------------------------------------------------- citation

/// The citation's three lines, read from the page text between the tags.
fn citation(t: &str) -> (String, String, String) {
    let a = t.find("<pre class=\"cite\" id=\"cite\"").unwrap();
    let a = a + t[a..].find('>').unwrap() + 1;
    let b = a + t[a..].find("</pre>").unwrap();
    // Drop the three spans' tags; the newlines are the page's own.
    let inner = t[a..b]
        .replace("<span class=\"cite-head\">", "")
        .replace("<span class=\"cite-lines\">", "")
        .replace("<span class=\"cite-url\">", "")
        .replace("</span>", "");
    let inner = unescape(&inner);
    let ls: Vec<&str> = inner.split('\n').collect();
    assert_eq!(ls.len(), 3, "{inner}");
    (ls[0].into(), ls[1].into(), ls[2].into())
}

fn permalink(t: &str) -> String {
    let a = t.find("<a id=\"permalink\" href=\"").unwrap() + "<a id=\"permalink\" href=\"".len();
    unescape(&t[a..a + t[a..].find('"').unwrap()])
}

#[test]
fn citation_lines_pin_the_commit_shown() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let main = tip("fixtures/alpha", "refs/heads/main");
    let rel = tip("fixtures/alpha", "refs/heads/release-1.0");
    let head = "fixtures/alpha@refs/heads/main:src/main.go";
    for (q, lines) in [("", ""), ("&lines=3", ":L3"), ("&lines=2-4", ":L2-L4")] {
        let t = s
            .get(
                &format!("/file?repo=fixtures%2Falpha&path=src%2Fmain.go{q}"),
                Some(&c),
                &[],
            )
            .text();
        let (l1, l2, l3) = citation(&t);
        assert_eq!(l1, format!("{head}{lines}"), "{q}");
        assert_eq!(l2, format!("commit {main}"));
        assert_eq!(l3, format!("{}{}", s.origin, permalink(&t)), "{q}");
        assert!(l3.contains(&format!("at={main}")));
        assert!(t.contains(&format!("data-origin=\"{}\"", s.origin)));
        assert!(t.contains("data-copy=\"cite\""), "{q}");
    }
    // Step 3: no ref at the pin; the citation pins the tip shown.
    let t = s
        .get(
            &format!(
                "/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fmain.go&at={}&lines=2",
                "0".repeat(40)
            ),
            Some(&c),
            &[],
        )
        .text();
    let (l1, l2, _) = citation(&t);
    assert_eq!(l1, format!("{head}:L2"));
    assert_eq!(l2, format!("commit {main}"));
    // Step 2: the ref moved; the citation names the ref and commit shown.
    let t = s
        .get(
            &format!(
                "/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=config%2Fapp.yaml&at={rel}"
            ),
            Some(&c),
            &[],
        )
        .text();
    let (l1, l2, _) = citation(&t);
    assert_eq!(l1, "fixtures/alpha@refs/heads/release-1.0:config/app.yaml");
    assert_eq!(l2, format!("commit {rel}"));
    // An error page has the call block only.
    let t = s
        .get("/file?repo=fixtures%2Falpha&path=nope.go", Some(&c), &[])
        .text();
    assert!(details(&t).is_some() && !t.contains("id=\"cite\""));
}

const RTL_PATH: &str = "a\u{202E}b.txt";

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
                    ("rtl\u{202E}x", vec![(RTL_PATH, "rtl text\n".to_string())]),
                ],
            )],
        );
        let snap = corpus::build_index(&m, &root.join("idx"));
        (dir, snap)
    });
    all_visible_core(snap)
}

#[test]
fn bidi_names_are_escaped_in_the_json_and_marked_in_the_citation() {
    let s = serve(rtl_core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for u in [
        format!("/file?repo=weird%2Frepo&path={}", enc(RTL_PATH)),
        format!(
            "/file?repo=weird%2Frepo&ref={}&path={}&lines=1",
            enc("refs/heads/rtl\u{202E}x"),
            enc(RTL_PATH)
        ),
    ] {
        let r = s.get(&u, Some(&c), &[]);
        assert_eq!(r.status, 200, "{u}: {}", r.text());
        let t = r.text();
        assert!(!t.contains('\u{202E}'), "{u}: raw bidi control");
        let d = details(&t).unwrap();
        // The JSON holds the six characters `\u202e` and decodes to the
        // real name.
        let a = d.find(PRE).unwrap();
        let json_part = &d[a..a + d[a..].find("</pre>").unwrap()];
        assert!(json_part.contains("a\\u202eb.txt"), "{json_part}");
        assert!(!json_part.contains("class=\"ph\""));
        let b = block_json(&t).unwrap();
        assert_eq!(b["arguments"]["path"], json!(RTL_PATH));
        // The citation shows the marker, says so, and has no Copy button.
        assert!(d.contains("copy the permalink instead"), "{u}");
        assert!(!d.contains("data-copy=\"cite\""), "{u}");
        assert!(d.contains("data-copy=\"call-json\""), "{u}");
        let cite = &d[d.find("<pre class=\"cite\"").unwrap()..];
        assert!(cite.contains("<span class=\"ph\">U+202E</span>"), "{cite}");
    }
}

// -------------------------------------------- buttons, CSS, script

#[test]
fn copy_buttons_are_hidden_and_css_gives_them_no_display() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s
        .get(
            "/file?repo=fixtures%2Falpha&path=src%2Fmain.go",
            Some(&c),
            &[],
        )
        .text();
    let mut n = 0;
    for tok in html_tokens(&t) {
        if let Tok::Open(name, a) = tok
            && name == "button"
            && a.iter().any(|(k, v)| k == "class" && v == "copy")
        {
            assert!(a.iter().any(|(k, _)| k == "hidden"), "{a:?}");
            assert!(a.iter().any(|(k, v)| k == "type" && v == "button"));
            n += 1;
        }
    }
    assert_eq!(n, 2, "call and citation buttons");
    // Two buttons, two names; the result is announced from a live region.
    assert!(
        t.contains("data-copy=\"call-json\">Copy call</button>"),
        "{t}"
    );
    assert!(
        t.contains("data-copy=\"cite\">Copy citation</button>"),
        "{t}"
    );
    assert_eq!(
        t.matches("<p class=\"copyrow\" aria-live=\"polite\"><button")
            .count(),
        2
    );
    // The citation heading is an h2 under the page's h1.
    assert!(t.contains("<h2 class=\"citeh\">Citation</h2>"), "{t}");
    assert!(!t.contains("<h3 class=\"citeh\""), "{t}");
    let css = asset_sources()
        .into_iter()
        .find(|(n, _)| *n == "app.css")
        .map(|(_, b)| std::str::from_utf8(b).unwrap().to_string())
        .unwrap();
    assert!(css.contains("[hidden] { display: none !important; }"));
    // No rule naming `.copy` or `button` sets `display` (it would beat the
    // UA's `[hidden]` rule). Rules are `selector { body }`; nested
    // `@media` blocks are split the same way.
    for rule in css.split('}') {
        let Some((sel, body)) = rule.rsplit_once('{') else {
            continue;
        };
        if sel.contains(".copy") || sel.contains("button") {
            assert!(!body.contains("display"), "{sel} {{{body}}}");
        }
    }
    // The view transition is opt-in only without a reduced-motion
    // preference.
    let i = css.find("@view-transition").unwrap();
    let before = &css[..i];
    let open = before.rfind("@media").unwrap();
    assert!(before[open..].starts_with("@media (prefers-reduced-motion: no-preference)"));
    let js = asset_sources()
        .into_iter()
        .find(|(n, _)| *n == "app.js")
        .map(|(_, b)| std::str::from_utf8(b).unwrap().to_string())
        .unwrap();
    // The script writes text only into the button and the citation's two
    // constant-shaped spans.
    let writes: Vec<&str> = js
        .lines()
        .filter(|l| l.contains("textContent ="))
        .map(str::trim)
        .collect();
    assert_eq!(writes.len(), 5, "{writes:?}");
    for w in writes {
        assert!(
            w.starts_with("citeLines.textContent")
                || w.starts_with("citeUrl.textContent")
                || w.starts_with("b.textContent")
                || w == "citeCopy.textContent = \"Copy citation\";",
            "{w}"
        );
    }
    // A new selection resets the citation's button (it no longer says
    // "Copied" about text that has changed).
    let sel = &js[js.find("function select(").unwrap()..];
    let sel = &sel[..sel.find("\n  }\n").unwrap()];
    assert!(
        sel.contains("citeCopy.textContent = \"Copy citation\";"),
        "{sel}"
    );
    assert!(js.contains("navigator.clipboard.writeText(src.textContent)"));
    assert!(!js.contains("location.origin"));
}

// ---------------------------------------------------------- go to line

#[test]
fn go_to_line_redirects_without_a_call() {
    let (s, log, _d) = log_server(core());
    let c = s.sign_in(ALICE);
    // The form on a page: one hidden `to`, the box and a button.
    let t = s
        .get(
            "/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fmain.go&lines=3",
            Some(&c),
            &[],
        )
        .text();
    let a = t.find("<form class=\"jump\"").unwrap();
    let form = &t[a..a + t[a..].find("</form>").unwrap()];
    assert!(form.contains("method=\"get\" action=\"/file\""));
    assert!(form.contains(
        "<input type=\"hidden\" name=\"to\" value=\"/file?repo=fixtures%2Falpha&amp;ref=refs%2Fheads%2Fmain&amp;path=src%2Fmain.go\">"
    ), "{form}");
    assert!(form.contains("<input id=\"jump\" name=\"jump\""));
    assert!(form.contains("<button type=\"submit\">Go</button>"));
    let to = enc("/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fmain.go");
    let before = log_lines(&log).len();
    for (q, loc) in [
        (
            format!("to={to}&jump=5"),
            "/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fmain.go&lines=5#L5",
        ),
        (
            format!("to={to}&jump=2-4"),
            "/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fmain.go&lines=2-4#L2",
        ),
        (
            format!("to={to}&jump=05"),
            "/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fmain.go&lines=5#L5",
        ),
        // Without `to`: the request's own parameters; an empty `ref` is
        // dropped in the same one redirect, and `from` never survives.
        (
            "repo=fixtures%2Falpha&ref=&path=src%2Fmain.go&from=9&jump=7".into(),
            "/file?repo=fixtures%2Falpha&path=src%2Fmain.go&lines=7#L7",
        ),
    ] {
        let r = s.get(&format!("/file?{q}"), Some(&c), &[]);
        assert_eq!(r.status, 303, "{q}: {}", r.text());
        assert_eq!(r.header("location"), Some(loc), "{q}");
        assert!(r.header("server-timing").is_none(), "{q}");
    }
    for q in [
        format!("to={to}&jump=x"),
        format!("to={to}&jump=0"),
        format!("to={to}&jump=5-2"),
        format!("to={}&jump=5", enc("/tree?repo=fixtures%2Falpha")),
        format!("to={}&jump=5", enc("https://evil.example/file?repo=a")),
    ] {
        let r = s.get(&format!("/file?{q}"), Some(&c), &[]);
        assert_eq!(r.status, 400, "{q}");
        assert!(r.text().contains("Line must be a number n or a range a-b."));
        assert!(r.header("server-timing").is_none(), "{q}");
    }
    // An empty box, or a `to` with no box: back to the file, no selection,
    // no call (the form's own parameters live only inside `to`).
    for (q, loc) in [
        (
            format!("to={to}&jump="),
            Some("/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fmain.go"),
        ),
        (
            format!("to={to}"),
            Some("/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src%2Fmain.go"),
        ),
        (
            "repo=fixtures%2Falpha&ref=&path=src%2Fmain.go&lines=3&jump=".into(),
            Some("/file?repo=fixtures%2Falpha&path=src%2Fmain.go"),
        ),
        ("to=&jump=".into(), None),
        ("to=&jump=5".into(), None),
        (
            format!("to={}&jump=", enc("/tree?repo=fixtures%2Falpha")),
            None,
        ),
    ] {
        let r = s.get(&format!("/file?{q}"), Some(&c), &[]);
        match loc {
            Some(loc) => {
                assert_eq!(r.status, 303, "{q}: {}", r.text());
                assert_eq!(r.header("location"), Some(loc), "{q}");
            }
            None => {
                assert_eq!(r.status, 400, "{q}");
                assert!(r.text().contains("Line must be a number n or a range a-b."));
            }
        }
        assert!(!r.text().contains("missing field"), "{q}");
    }
    assert_eq!(log_lines(&log).len(), before, "jump made a call");
    // Signed out: the uniform 303, with `jump` dropped from `return_to`.
    let r = s.get(
        "/file?repo=fixtures%2Falpha&path=src%2Fmain.go&jump=5",
        None,
        &[],
    );
    assert_eq!(r.status, 303);
    assert_eq!(
        r.header("location"),
        Some("/login?return_to=%2Ffile%3Frepo%3Dfixtures%252Falpha%26path%3Dsrc%252Fmain.go")
    );
    // The pure function agrees.
    let p = file_params("repo=r&path=p&at=abc");
    assert_eq!(
        jump_target(&p, None, "3").as_deref(),
        Some("/file?repo=r&path=p&at=abc&lines=3#L3")
    );
    assert_eq!(
        jump_target(&p, Some("/file"), "3").as_deref(),
        Some("/file?lines=3#L3")
    );
    assert_eq!(jump_target(&p, Some("/filex?repo=r"), "3"), None);
}

// ------------------------------------------------------ Server-Timing

#[test]
fn server_timing_is_held_back_until_q4() {
    // §17.6, Q4: on `/explain` (and a search with no ref in scope) the
    // tool's time is mostly pre-ACL planning; the header would give it to
    // a UI reader as a clean number. Held back on every response.
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for u in [
        "/search?q=func",
        "/search",
        "/explain?q=func",
        "/explain?q=VaultOnlyZq&repo=zz",
        "/explain",
        "/find?q=main",
        "/find",
        "/repos",
        "/tree?repo=fixtures%2Falpha",
        "/file?repo=fixtures%2Falpha&path=src%2Fmain.go",
        "/file?repo=fixtures%2Falpha&path=nope.go",
        "/symbol?sym=main",
        "/search?q=%ZZ",
    ] {
        let r = s.get(u, Some(&c), &[]);
        assert!(r.status < 500, "{u}: {}", r.status);
        assert!(r.header("server-timing").is_none(), "{u}");
        assert!(r.header("timing-allow-origin").is_none());
    }
    let assets = lanternfish_server::web::asset_paths();
    type NoTiming<'a> = (String, Option<&'a str>, Vec<(&'a str, &'a str)>);
    let none: Vec<NoTiming> = vec![
        // Signed out: the uniform 303.
        ("/search?q=func".into(), None, vec![]),
        ("/file?repo=a&path=b".into(), None, vec![]),
        // Redirects.
        ("/".into(), Some(c.as_str()), vec![]),
        (
            "/file?repo=fixtures%2Falpha&ref=&path=a".into(),
            Some(c.as_str()),
            vec![],
        ),
        (
            "/tree?repo=fixtures%2Falpha&path=src%2F".into(),
            Some(c.as_str()),
            vec![],
        ),
        // Fixed pages.
        (
            "/search?q=func".into(),
            Some(c.as_str()),
            vec![
                ("Sec-Fetch-Site", "cross-site"),
                ("Sec-Fetch-Mode", "no-cors"),
                ("Sec-Fetch-Dest", "script"),
            ],
        ),
        // Sign-in and assets.
        ("/login".into(), None, vec![]),
        (assets.css.clone(), None, vec![]),
        (assets.js.clone(), None, vec![]),
    ];
    for (u, cookie, extra) in &none {
        let r = s.get(u, *cookie, extra);
        assert!(r.header("server-timing").is_none(), "{u}: {}", r.status);
    }
    // A wrong Host: the UI's fixed 400 (an allowed name that is not the
    // public authority), and the listener's 403 (a foreign name, R128).
    for (host, want) in [("localhost", 400), ("other.example", 403)] {
        let r = raw(
            &s.addr,
            "GET",
            "/search?q=func",
            &[("Host", host), ("Cookie", &c)],
            b"",
        );
        assert_eq!(r.status, want, "{host}");
        assert!(r.header("server-timing").is_none(), "{host}");
    }
}

// ------------------------------------------------ without JavaScript

#[test]
fn pages_are_complete_without_javascript() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for u in [
        "/search?q=func",
        "/explain?q=func",
        "/find?q=main",
        "/tree?repo=fixtures%2Falpha",
        "/file?repo=fixtures%2Falpha&path=src%2Fmain.go&lines=2",
    ] {
        let t = s.get(u, Some(&c), &[]).text();
        // The call text is in the HTML, whole, inside a closed details.
        let d = details(&t).unwrap();
        assert!(!d.starts_with("<details class=\"call\" id=\"call\" open"));
        assert!(block_json(&t).is_some(), "{u}");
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
                if n == "script" {
                    assert!(attrs.iter().any(|(k, _)| k == "src"), "{u}: inline script");
                }
            }
        }
        for x in urls(&t) {
            assert!(same_origin(&x), "{u}: {x}");
        }
    }
}

// ------------------------------------------------------------ keys

/// The `case "<key>":` block of the document keydown switch in `app.js`.
fn key_case<'a>(js: &'a str, key: &str) -> &'a str {
    let at = js
        .find(&format!("case \"{key}\":"))
        .unwrap_or_else(|| panic!("no case for {key}"));
    let rest = &js[at..];
    &rest[..rest.find("break;").unwrap()]
}

#[test]
fn t_and_l_keys_reach_the_server_rendered_targets() {
    let js = asset_sources()
        .into_iter()
        .find(|(n, _)| *n == "app.js")
        .map(|(_, b)| std::str::from_utf8(b).unwrap().to_string())
        .unwrap();
    // `t`: the finder box on /find, else the in-repository link, else the
    // header link; it clicks a link the server wrote.
    let t = key_case(&js, "t");
    for want in [
        "getElementById(\"fq\")",
        "getElementById(\"findhere\")",
        "getElementById(\"nav-find\")",
        "fq.focus()",
        "fl.click()",
    ] {
        assert!(t.contains(want), "{want}: {t}");
    }
    assert!(t.find("\"findhere\"").unwrap() < t.find("\"nav-find\"").unwrap());
    // `l`: focus the "Go to line" box.
    let l = key_case(&js, "l");
    assert!(l.contains("getElementById(\"jump\")"), "{l}");
    assert!(l.contains("jb.focus()"), "{l}");
    // Both sit after the shared typing and modifier checks.
    let guard = js.find("if (e.ctrlKey || e.metaKey || e.altKey) {\n      return;\n    }\n    var q = document.getElementById(\"q\");").unwrap();
    let typing = js[guard..]
        .find("if (typing(document.activeElement))")
        .unwrap()
        + guard;
    assert!(typing < js.find("case \"t\":").unwrap());
    assert!(typing < js.find("case \"l\":").unwrap());
    // The ids they look for are on the pages.
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let f = s
        .get(
            "/file?repo=fixtures%2Falpha&path=src%2Fmain.go",
            Some(&c),
            &[],
        )
        .text();
    assert!(
        f.contains("id=\"findhere\"") && f.contains("id=\"jump\""),
        "{f}"
    );
    let tr = s.get("/tree?repo=fixtures%2Falpha", Some(&c), &[]).text();
    assert!(tr.contains("id=\"findhere\""), "{tr}");
    let fd = s.get("/find", Some(&c), &[]).text();
    assert!(fd.contains("id=\"fq\""), "{fd}");
    let sr = s.get("/search?q=func", Some(&c), &[]).text();
    assert!(sr.contains("id=\"nav-find\""), "{sr}");
}

#[test]
fn the_other_calls_sentence_claims_no_call() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    // A refused first call: the only call made. The sentence must not say
    // that further windows were read or refs listed.
    for u in [
        "/file?repo=nosuch&path=a.go",
        "/file?repo=fixtures%2Falpha&path=src%2Fmain.go",
        "/tree?repo=nosuch",
        "/tree?repo=fixtures%2Falpha",
    ] {
        let t = s.get(u, Some(&c), &[]).text();
        let d = details(&t).unwrap_or_else(|| panic!("{u}: no block"));
        assert!(!d.contains("The page also"), "{u}: {d}");
        assert!(d.contains("may also have"), "{u}: {d}");
    }
}
