//! The web UI's history pages (design `history.md` §7.4, roadmap 2.9;
//! slice S3): the History tab and the Blame view of a file.
//!
//! - **Off is today's UI, byte for byte.** With `[history]` off the pages
//!   that exist today are pinned against a golden captured on the code
//!   before S3 (`web_history_off.txt`, blessed once, never again), and the
//!   history routes answer exactly as an unknown path.
//! - **On**: the file view links to the History tab and the Blame view;
//!   the pages render the tools' answers (goldens `web_history_on.txt`),
//!   follow the tools' cursors to the same rows an agent gets, and say
//!   `snapshot_expired` with a restart, never a short list.
//! - **Hidden refs** (R44): bob's pages are the same bytes under every
//!   hidden variant of the S2 fixture.
//! - **Redaction** (H5): with `show_emails = false` no email reaches a page.
//! - **Escaping**: hostile commit messages, names, emails and paths, end
//!   to end and in every string field of a canned answer, add no markup.
//! - **The honesty rule**: every field the pages read is shown, or listed
//!   in `view::NOT_SHOWN`, or refused (`view::REFUSED`).

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/golden.rs"]
mod golden;
#[path = "support/history_web.rs"]
mod history_web;
#[path = "support/web.rs"]
mod web;

use std::sync::Arc;

use history_web::*;
use lanternfish_core::fixtures::history::Hidden;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::principal::Principal;
use lanternfish_server::tools;
use lanternfish_server::web::asset_paths;
use lanternfish_server::web::commits::{Kind, render as render_commits};
use lanternfish_server::web::history::{Outcome, render_blame, render_history};
use lanternfish_server::web::search::Outcome as SearchOutcome;
use lanternfish_server::web::url::{BlameParams, HistoryParams, decode_query};
use serde_json::{Value, json};
use web::*;

/// The start of a History row: its commit, linked to the commit page.
const ROW: &str = "<tr><td><a href=\"/commit?";

/// A fixed public URL, so the citation origin is the same every run.
const PUBLIC: &str = "http://127.0.0.1:8099";

/// The lease tokens a page may carry in a link (`lfc1.…`), by first
/// appearance: opaque handles, random per run.
fn mask_cursors(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    let mut seen: Vec<String> = Vec::new();
    while let Some(i) = rest.find("lfc1.") {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_'))
            .unwrap_or(tail.len());
        let tok = tail[..end].to_string();
        let n = seen.iter().position(|t| *t == tok).unwrap_or_else(|| {
            seen.push(tok.clone());
            seen.len() - 1
        });
        out.push_str(&format!("CURSOR{n}"));
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// Status and body of each page, CSRF and cursors masked.
fn transcript(s: &Srv, cookie: &str, urls: &[&str]) -> String {
    let mut out = String::new();
    for u in urls {
        let r = s.get(u, Some(cookie), &[]);
        out.push_str(&format!("==== GET {u}\nstatus {}\n", r.status));
        out.push_str(&mask_cursors(&mask_csrf(&r.text())));
        out.push('\n');
    }
    out
}

/// The pages that exist without history, and the two history routes.
fn off_urls() -> Vec<String> {
    let f = |q: &str| format!("/file?repo={REPO_Q}&{q}");
    vec![
        f("path=src%2Fb.rs"),
        f("path=src%2Fb.rs&lines=2-4"),
        f("ref=v1&path=src%2Fa.rs"),
        f("path=data%2Fbin.dat"),
        f("path=nope.txt"),
        format!("/tree?repo={REPO_Q}"),
        format!("/tree?repo={REPO_Q}&path=src"),
        "/repos".to_string(),
        "/search?q=needle".to_string(),
        "/search?q=line+k%3A1".to_string(),
        "/find?q=b.rs".to_string(),
        "/explain?q=needle".to_string(),
        format!("/history?repo={REPO_Q}&path=src%2Fb.rs"),
        format!("/blame?repo={REPO_Q}&path=src%2Fb.rs"),
    ]
}

/// History off: every page is today's bytes (the golden was captured on
/// main at the S3 branch point, before any S3 change; re-blessed once,
/// D100), for alice and for bob.
#[test]
fn history_off_is_byte_identical_to_today() {
    let b = built(Hidden::Base, false);
    let s = serve(
        history_core(&b.snap, false, true),
        tokens(),
        Some(PUBLIC),
        |_| {},
    );
    let urls = off_urls();
    let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
    let mut all = String::new();
    for who in [ALICE, BOB] {
        let c = s.sign_in(who);
        all.push_str(&transcript(&s, &c, &urls));
    }
    // S3's original bytes stay pinned. R65 changed only the stylesheet link
    // and the wrapper around the two principals' explain-terms tables here;
    // roadmap 2.7 changed only the stylesheet link again (app.css).
    let mut expected = include_str!("golden/web_history_off.txt").to_owned();
    for (before, after, occurrences) in [
        (
            r#"rel="stylesheet" href="/assets/10363c6154a9a677/app.css""#,
            r#"rel="stylesheet" href="/assets/cddb4aad1dc9010a/app.css""#,
            24,
        ),
        (
            r#"<h2>Content terms</h2><table class="list terms">"#,
            r#"<h2>Content terms</h2><div class="tscroll" role="region" aria-label="Content terms" tabindex="0"><table class="list terms">"#,
            2,
        ),
        (
            r#"</tbody></table></section><section class="explain-scope">"#,
            r#"</tbody></table></div></section><section class="explain-scope">"#,
            2,
        ),
    ] {
        assert_eq!(expected.matches(before).count(), occurrences, "{before}");
        expected = expected.replace(before, after);
    }
    // R20 adds one compare link on each tree page, in both principals' transcripts.
    // Keep the S3 fixture immutable and continue checking file pages byte for byte.
    let commit = r#"<span class="commit" title="182fb465893d18414fb86d4e0da1eac8bd1b9da2">182fb465893d</span>"#;
    let link = r#" <a href="/compare?repo=fixtures%2Fhistory&amp;head=refs%2Fheads%2Fmain">Compare revisions</a>"#;
    // Exactly four pages change: the root and `src` trees for each of the
    // two principals (review L1), so the splice cannot match more or fewer.
    let mut spliced = 0;
    let expected = expected
        .split("==== GET ")
        .map(|page| {
            if page.starts_with("/tree?") {
                assert_eq!(page.matches(commit).count(), 1);
                spliced += 1;
                page.replace(commit, &format!("{commit}{link}"))
            } else {
                assert_eq!(page.matches(link).count(), 0);
                page.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("==== GET ");
    assert_eq!(spliced, 4, "tree pages with the compare link");
    assert_eq!(all, expected);
}

/// The history routes with history off answer exactly as a path the UI
/// does not serve (the API router's answer), signed in or not.
#[test]
fn history_routes_off_are_unknown_paths() {
    let b = built(Hidden::Base, false);
    let s = serve(
        history_core(&b.snap, false, true),
        tokens(),
        Some(PUBLIC),
        |_| {},
    );
    let c = s.sign_in(BOB);
    let unknown = s.get("/no-such-page?repo=x&path=y", Some(&c), &[]);
    for u in [
        "/history?repo=x&path=y",
        "/blame?repo=x&path=y",
        "/commits?repo=x",
        "/commit?repo=x",
    ] {
        let r = s.get(u, Some(&c), &[]);
        assert_eq!(
            (r.status, r.text()),
            (unknown.status, unknown.text()),
            "{u}"
        );
        let r = s.get(u, None, &[]);
        let n = s.get("/no-such-page?repo=x&path=y", None, &[]);
        assert_eq!((r.status, r.text()), (n.status, n.text()), "{u}");
    }
    // And the UI transport refuses the history tools like unknown ones.
    let core = history_core(&b.snap, false, true);
    for t in tools::UI_HISTORY_TOOLS {
        let e = tools::call_as(
            &core,
            &Principal::user("bob"),
            t,
            &json!({"repo": REPO, "path": "src"}),
            CancelToken::new(),
            true,
        )
        .unwrap_err();
        assert_eq!(e.code.as_str(), "unknown_tool", "{t}");
    }
}

/// A budget that makes the history tools page every few rows.
fn small() -> Budgets {
    Budgets {
        response_bytes: 3000,
        ..Budgets::default()
    }
}

fn q(s: &str) -> String {
    enc(s)
}

/// The history-on pages of the transcripts: the file view's links, every
/// kind of History and Blame page, the refusals, and refs bob cannot see.
fn on_urls(main: &str) -> Vec<String> {
    let h = |x: &str| format!("/history?repo={REPO_Q}&{x}");
    let bl = |x: &str| format!("/blame?repo={REPO_Q}&{x}");
    let mut v = vec![
        format!("/file?repo={REPO_Q}&path=src%2Fb.rs"),
        format!("/file?repo={REPO_Q}&path=src%2Fb.rs&lines=2-4"),
        h("path=src"),
        h("path=src%2Fb.rs"),
        h("ref=v1&path=src%2Fa.rs"),
        h("path=src%2Fb.rs&lines=1-3"),
        h("ref=v1&path=data%2Fbin.dat&lines=1"),
        h("path=secret%2Fkey.pem"),
        h(&format!("path={}", q("docs/ünï.txt"))),
        h("path=.mailmap"),
        h("path=hidden-forge.txt"),
        h("path=nope.txt"),
        h("path=src%2Fb.rs&lines=x"),
        h("lines=1"),
        h("path=src&cursor=lfc1.bogus"),
        bl("path=src%2Fb.rs"),
        bl("path=src%2Fb.rs&from=5"),
        bl("ref=v1&path=src%2Fa.rs&from=3"),
        bl("ref=v1&path=data%2Fbin.dat"),
        bl("path=.mailmap"),
        bl("path=nope"),
        bl("path=src"),
        bl("path=src%2Fb.rs&from=abc"),
        bl("path=src%2Fb.rs&from=999"),
        "/history?repo=fixtures%2Fnope&path=src".to_string(),
        "/blame?repo=fixtures%2Fnope&path=src".to_string(),
    ];
    for r in [
        "hidden",
        "refs/heads/hidden",
        "hidden2",
        "forge-target",
        "HEAD",
        main,
    ] {
        v.push(h(&format!("ref={}&path=src", q(r))));
        v.push(bl(&format!("ref={}&path=src%2Fb.rs", q(r))));
    }
    // W1 (S5's pages): the commit list (default ref, refs bob cannot see,
    // a commit id, a filter; Next links followed), the commit page (main,
    // the root, the merge, the unreachable forge_target, a never-existing
    // id, patches on), commit search, and the tree with its Commits link.
    let (root, merge, forge) = commit_ids();
    let cs = |x: &str| format!("/commits?repo={REPO_Q}&{x}");
    let c = |x: &str| format!("/commit?repo={REPO_Q}&{x}");
    v.push(format!("/tree?repo={REPO_Q}"));
    v.push(format!("/commits?repo={REPO_Q}"));
    for r in [
        "hidden",
        "refs/heads/hidden",
        "forge-target",
        "nope",
        "refs/heads/nope",
        main,
    ] {
        v.push(cs(&format!("ref={}", q(r))));
    }
    v.push(cs("author=bob&path=src"));
    for id in [main, root.as_str(), merge.as_str(), forge.as_str(), ABSENT] {
        v.push(c(&format!("commit={id}")));
    }
    v.push(c(&format!("commit={main}&patch=true")));
    v.push(c(&format!("commit={merge}&patch=true")));
    v.push("/search?q=type%3Acommit".to_string());
    v.push("/search?q=type%3Acommit+author%3Abob".to_string());
    // R20's compare page, appended last so the cursor numbering of every
    // page above is unchanged: the empty form, visible pairs (by ref and by
    // id) with a pinned file patch, refs and ids bob cannot see or that do
    // not exist in either slot, with and without a file, an absent repo
    // and a bogus cursor. Next links are followed like every page's.
    let cmp = |x: &str| format!("/compare?repo={REPO_Q}&{x}");
    v.push(format!("/compare?repo={REPO_Q}"));
    v.push(cmp("base=v1&head=main"));
    v.push(cmp("base=v1&head=main&path=src%2Fb.rs"));
    v.push(cmp(&format!("base={root}&head={main}")));
    v.push(cmp(&format!("base={root}&head={main}&path=src%2Fb.rs")));
    for r in [
        "hidden",
        "refs/heads/hidden",
        "hidden2",
        "forge-target",
        "nope",
        forge.as_str(),
        ABSENT,
    ] {
        v.push(cmp(&format!("base={}&head=main", q(r))));
        v.push(cmp(&format!("base=v1&head={}", q(r))));
        v.push(cmp(&format!("base={}&head=main&path=src%2Fb.rs", q(r))));
    }
    v.push("/compare?repo=fixtures%2Fnope&base=v1&head=main".to_string());
    v.push(cmp("base=v1&head=main&cursor=lfc1.bogus"));
    v
}

/// A full commit id no fixture variant holds.
const ABSENT: &str = "0123456789abcdef0123456789abcdef01234567";

/// The root, the merge and the unreachable `forge_target` of the fixture
/// (the same ids in every variant: the visible history is built with
/// fixed dates, and `forge_target`'s id is written into `forge/log.txt`).
fn commit_ids() -> (String, String, String) {
    let fx = &built(Hidden::Base, false).fx;
    (
        fx.id("root").to_owned(),
        fx.id("merge").to_owned(),
        fx.id("forge_target").to_owned(),
    )
}

/// The `href` of the page's `rel="next"` link, decoded.
fn next_link(html: &str) -> Option<String> {
    let i = html.find("<a rel=\"next\" href=\"")?;
    let rest = &html[i + "<a rel=\"next\" href=\"".len()..];
    Some(unescape(&rest[..rest.find('"')?]))
}

/// Every page of the on-transcript for `who`, Next links followed. Each
/// page is fetched once, as a reader paging through would: a cursor is a
/// live lease entry (at most `CURSORS_PER_LEASE` per lease, LRU), so a
/// later re-fetch of an early link would pin eviction, not paging.
fn on_transcript(s: &Srv, who: &str, main: &str) -> String {
    let c = s.sign_in(who);
    let mut out = String::new();
    for u in on_urls(main) {
        let mut at = Some(u);
        let mut n = 0;
        while let Some(u) = at {
            n += 1;
            assert!(n < 200, "no progress at {u}");
            let r = s.get(&u, Some(&c), &[]);
            let t = r.text();
            out.push_str(&format!("==== GET {u}\nstatus {}\n", r.status));
            out.push_str(&mask_csrf(&t));
            out.push('\n');
            at = next_link(&t);
        }
    }
    // One numbering of the cursors across the whole transcript, headers
    // included.
    mask_cursors(&out)
}

/// History on: the pages, pinned (blessed deliberately; a new golden).
#[test]
fn history_on_pages_render() {
    let b = built(Hidden::Base, false);
    let s = serve(
        history_core_with(&b.snap, true, true, small()),
        tokens(),
        Some(PUBLIC),
        |_| {},
    );
    let t = on_transcript(&s, BOB, &b.fx.main);
    // Sanity: real rows, pages, refusals and reasons are in it.
    for want in [
        "rename a.rs to b.rs",
        "rel=\"next\"",
        "First page",
        "History of lines 1-3",
        "Not a text file",
        "Start again from the first page",
        "Commits on this page",
        "Previous lines",
        "status 400",
        "status 404",
        "merges: no diff",
    ] {
        assert!(t.contains(want), "{want}");
    }
    golden::check_golden("web_history_on.txt", &t);
}

/// The History pages, Next links followed, list exactly the rows the tool
/// lists to an agent, in its order; a link the tool refuses is the
/// refusal with a restart, never a short list.
#[test]
fn history_pages_follow_the_tools_cursor() {
    let b = built(Hidden::Base, false);
    let s = serve(
        history_core_with(&b.snap, true, true, small()),
        tokens(),
        Some(PUBLIC),
        |_| {},
    );
    let c = s.sign_in(BOB);
    let full = history_core(&b.snap, true, true);
    for (u, tool, args) in [
        (
            format!("/history?repo={REPO_Q}&path=src"),
            "file_history",
            json!({"repo": REPO, "path": "src", "k": 200}),
        ),
        (
            format!("/history?repo={REPO_Q}&ref=v1&path=src%2Fa.rs&lines=1-10"),
            "line_history",
            json!({"repo": REPO, "ref": "v1", "path": "src/a.rs", "start_line": 1,
                   "end_line": 10, "k": 200}),
        ),
    ] {
        let want: Vec<String> = tools::call(
            &full,
            &Principal::user("bob"),
            tool,
            &args,
            CancelToken::new(),
        )
        .unwrap()
        .structured["results"]["commits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["commit"].as_str().unwrap().to_string())
            .collect();
        assert!(want.len() > 3, "{u}");
        // One pass, as a reader pages: each page fetched once.
        let mut got = Vec::new();
        let mut pages = 0;
        let mut at = Some(u.clone());
        while let Some(p) = at {
            pages += 1;
            assert!(pages < 200, "no progress at {p}");
            let t = s.get(&p, Some(&c), &[]).text();
            let mut rest = t.as_str();
            // A row's commit links to its commit page (R89).
            while let Some(i) = rest.find(ROW) {
                let r = &rest[i + ROW.len()..];
                let j = r.find("<code title=\"").unwrap() + "<code title=\"".len();
                got.push(r[j..j + 40].to_string());
                rest = &r[j..];
            }
            at = next_link(&t);
        }
        assert!(pages > 2, "{u}: paged");
        assert_eq!(got, want, "{u}");
    }
    // A next-page link the tool refuses: the refusal, the restart link,
    // and no rows.
    for bad in ["lfc1.bogus", "x"] {
        let u = format!("/history?repo={REPO_Q}&path=src&cursor={bad}");
        let r = s.get(&u, Some(&c), &[]);
        let t = r.text();
        assert_ne!(r.status, 200, "{t}");
        assert!(t.contains("Start again from the first page"), "{t}");
        assert!(
            t.contains(&format!("href=\"/history?repo={REPO_Q}&amp;path=src\"")),
            "{t}"
        );
        assert!(!t.contains(ROW), "{t}");
    }
}

/// H8 through the UI: a ref revoked between pages makes the next page
/// `snapshot_expired` with a restart, never a short list.
#[test]
fn history_page_after_revoke_is_expired_with_restart() {
    use lanternfish_server::clock::{Clock, ManualClock};
    use lanternfish_server::core::{Core, CoreConfig};
    use lanternfish_server::history::HistoryConfig;
    use lanternfish_server::snapshot::StaticSource;
    use lanternfish_server::toolset::Toolset;
    use lanternfish_server::visibility::{RefSetVisibility, Visibility, VisibleView};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug)]
    struct Switch {
        before: RefSetVisibility,
        after: RefSetVisibility,
        flipped: AtomicBool,
    }
    impl Visibility for Switch {
        fn view(
            &self,
            p: &Principal,
            snap: &dyn lanternfish_server::snapshot::IndexSnapshot,
        ) -> anyhow::Result<VisibleView> {
            if self.flipped.load(Ordering::SeqCst) {
                self.after.view(p, snap)
            } else {
                self.before.view(p, snap)
            }
        }
    }
    let rules = |bob: &'static [&'static str]| {
        RefSetVisibility::from_rules([("bob", bob)], ManualClock::fixed().now()).unwrap()
    };
    let sw = Arc::new(Switch {
        before: rules(&[
            "fixtures/history@refs/heads/main",
            "fixtures/history@refs/tags/v1",
        ]),
        after: rules(&["fixtures/history@refs/heads/main"]),
        flipped: AtomicBool::new(false),
    });
    let b = built(Hidden::Base, false);
    let core = Core::with_config(
        Arc::new(StaticSource::new(b.snap.clone())),
        sw.clone(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::default().with_history(true).unwrap(),
            budgets: small(),
            history: HistoryConfig::default(),
            ..Default::default()
        },
    );
    let s = serve(core, tokens(), Some(PUBLIC), |_| {});
    let c = s.sign_in(BOB);
    let first = format!("/history?repo={REPO_Q}&path=src");
    let n = next_link(&s.get(&first, Some(&c), &[]).text()).expect("a next page");
    sw.flipped.store(true, Ordering::SeqCst);
    let r = s.get(&n, Some(&c), &[]);
    let t = r.text();
    assert_eq!(
        r.status,
        lanternfish_server::web::view::status_of(
            lanternfish_server::error::ErrorCode::SnapshotExpired
        ),
        "{t}"
    );
    assert!(t.contains("This next page cannot be shown"), "{t}");
    assert!(!t.contains("Reload it"), "{t}");
    assert!(t.contains("snapshot_expired"), "{t}");
    assert!(t.contains("Start again from the first page"), "{t}");
    assert!(!t.contains(ROW), "{t}");
    // No ref name in it but what bob asked for (none).
    assert!(!t.contains("refs/tags"), "{t}");
    assert!(!t.contains("refs/heads"), "{t}");
}

/// R44 through the UI: bob's history pages (every kind, cursors followed,
/// refusals, refs he cannot see) are the same bytes whatever is hidden, at
/// the mirror or in the served view; alice, who sees the hidden refs,
/// gets different pages (the comparison can tell).
#[test]
fn history_pages_do_not_disclose_hidden_refs() {
    let base = built(Hidden::None, false);
    let main = base.fx.main.clone();
    let srv = |b: &Built| {
        serve(
            history_core_with(&b.snap, true, true, small()),
            tokens(),
            Some(PUBLIC),
            |_| {},
        )
    };
    let want = on_transcript(&srv(base), BOB, &main);
    let alice_base = on_transcript(&srv(base), ALICE, &main);
    let variants = [
        (Hidden::Base, false),
        (Hidden::Moved, false),
        (Hidden::Added, false),
        (Hidden::Added, true),
        (Hidden::HiddenHead, false),
        (Hidden::Grafts, false),
        (Hidden::Replace, false),
        (Hidden::HiddenConfig, false),
    ];
    let mut alice_differs = false;
    for v in variants {
        let b = built(v.0, v.1);
        assert_eq!(b.fx.main, main, "{v:?}: the visible history is the same");
        let s = srv(b);
        let got = on_transcript(&s, BOB, &main);
        if got != want {
            let (a, g): (Vec<_>, Vec<_>) = (want.lines().collect(), got.lines().collect());
            let i = a.iter().zip(&g).position(|(x, y)| x != y).unwrap_or(0);
            panic!(
                "{v:?}: bob's pages differ at line {i}:\n{}\n---\n{}",
                a[i.min(a.len() - 1)],
                g[i.min(g.len() - 1)]
            );
        }
        // `refs/heads/hidden` is in it only as bob's own argument.
        for leak in ["Mallory", "hidden.example", "HIDDEN-ONLY"] {
            assert!(!got.contains(leak), "{v:?}: {leak}");
        }
        alice_differs |= on_transcript(&s, ALICE, &main) != alice_base;
    }
    assert!(
        alice_differs,
        "the transcript cannot tell hidden refs apart"
    );
}

/// H5 through the UI: with `show_emails = false` no email from the
/// history reaches a page (the fixture's are all `@example.com`; the
/// signed-in principal's `@example.test` is the frame's).
#[test]
fn redacted_emails_never_reach_a_page() {
    let b = built(Hidden::Base, false);
    let s = serve(
        history_core_with(&b.snap, true, false, small()),
        tokens(),
        Some(PUBLIC),
        |_| {},
    );
    let t = on_transcript(&s, BOB, &b.fx.main);
    assert!(t.contains("Alice Example"), "names are still shown");
    for leak in ["example.com", "&lt;alice", "mailto"] {
        assert!(!t.contains(leak), "{leak}");
    }
    // With emails on, the same pages show them (the check can tell).
    let s = serve(
        history_core_with(&b.snap, true, true, small()),
        tokens(),
        Some(PUBLIC),
        |_| {},
    );
    assert!(on_transcript(&s, BOB, &b.fx.main).contains("alice@example.com"));
}

// ------------------------------------------------------------- escaping

/// Hostile strings a commit, a name, an email or a path may hold.
const HOSTILE: [&str; 6] = [
    "</td></tr><script>alert(1)</script>",
    "\"><img src=x onerror=alert(2)>",
    "' onmouseover='alert(3)",
    "a\u{202E}gnp.exe\u{200B}b",
    "&lt;already&gt; & <b>bold</b>",
    "javascript:alert(4)",
];

/// No markup but the page's own: the tokenizer accepts it, exactly one
/// `<script>` (the page's own in the head), one `<img>` (the brand
/// mark), no `on*` attribute, and every `href` is a same-origin path or a
/// fragment.
fn assert_inert(html: &str, what: &str) {
    let toks = html_tokens(html);
    let mut scripts = 0;
    let mut imgs = 0;
    for t in &toks {
        if let Tok::Open(name, attrs) = t {
            if name == "script" {
                scripts += 1;
            }
            if name == "img" {
                imgs += 1;
            }
            for (k, v) in attrs {
                assert!(!k.starts_with("on"), "{what}: attribute {k}");
                if k == "href" {
                    assert!(v.starts_with('/') || v.starts_with('#'), "{what}: href {v}");
                }
            }
        }
    }
    assert_eq!(scripts, 1, "{what}");
    assert_eq!(imgs, 1, "{what}");
    assert!(!html.contains("<script>alert"), "{what}");
    assert!(!html.contains("<img src=x"), "{what}");
    assert!(!html.contains("<b>bold"), "{what}");
}

fn person(n: &str, e: &str) -> Value {
    json!({"name": n, "email": e, "time": 1_700_000_000, "tz": n})
}

fn env(results: Value) -> Value {
    json!({
        "complete": false,
        "truncation_reason": {"kind": "k_limit", "hint": HOSTILE[0]},
        "exact_topk": false, "order": "history",
        "generation": "g", "snapshot": "lfs1.x", "index_lag_s": null,
        "perm_as_of": "2026-01-01T00:00:00Z", "perm_staleness_s": 0, "perm_source": "static",
        "skipped": [{"reason": HOSTILE[1], "scope": {"repo": HOSTILE[2], "ref": HOSTILE[3]},
                     "count": 1, "walked_until": 1_700_000_000,
                     "suggested": {"param": HOSTILE[4], "hint": HOSTILE[5]}}],
        "skipped_hint": HOSTILE[0],
        "history": [{"repo": HOSTILE[1], "commits_walked": 1, "commits_in_scope": 2}],
        "meta": {"merges": "no diff"},
        "results": results,
    })
}

/// Every string field of a canned answer, and the request, hostile: the
/// pages add no markup, and the bidi control is a marked placeholder.
#[test]
fn hostile_strings_in_every_field_add_no_markup() {
    let a = asset_paths();
    for (i, x) in HOSTILE.iter().enumerate() {
        let y = HOSTILE[(i + 1) % HOSTILE.len()];
        let row = |c: &str| {
            json!({"commit": c, "author": person(x, y), "committer": person(y, x),
                   "subject": x, "subject_cut": true})
        };
        let hp = HistoryParams {
            repo: Some(x.to_string()),
            ref_name: Some(y.to_string()),
            path: Some(y.to_string()),
            at: None,
            lines: None,
            cursor: Some(x.to_string()),
        };
        let fh = env(json!({"repo": x, "ref": y, "path": y, "indexed_commit": x,
            "merges": "no diff", "commits": [row(x), row(y)], "before": 3, "cursor": y}));
        let (st, t) = render_history(&hp, Outcome::Ok(&fh), &a, Some((x, y)));
        assert_eq!(st, 200, "{x}\n{t}");
        assert_inert(&t, x);
        let mut lp = hp.clone();
        lp.lines = Some("2-9".into());
        let mut lrow = row(x);
        lrow["ranges"] = json!(null);
        lrow["reason"] = json!(y);
        let mut lrow2 = row(y);
        lrow2["ranges"] = json!([{"old_start": 1, "old_len": 2, "new_start": 3, "new_len": 4}]);
        let lh = env(json!({"repo": x, "ref": y, "path": y, "indexed_commit": x,
            "start_line": 2, "end_line": 9, "merges": "no diff",
            "commits": [lrow, lrow2], "before": 1, "cursor": y}));
        let (st, t) = render_history(&lp, Outcome::Ok(&lh), &a, Some((x, y)));
        assert_eq!(st, 200, "{x}\n{t}");
        assert_inert(&t, x);
        let bp = BlameParams {
            repo: Some(x.to_string()),
            ref_name: Some(y.to_string()),
            path: Some(y.to_string()),
            at: None,
            from: Some("2".into()),
        };
        let bl = env(json!({"repo": x, "ref": y, "path": y, "indexed_commit": x,
            "total_lines": 9, "start_line": 2, "end_line": 3,
            "lines": [{"line": 2, "commit": x, "orig_line": 1, "orig_path": y, "text": x, "cut": true},
                      {"line": 3, "commit": y, "orig_line": 2, "text": y}],
            "commits": {
                *x: {"author": person(x, y), "committer": person(y, x), "subject": y,
                     "boundary": true, "previous": {"commit": y, "path": x}},
                y: {"author": person(y, x), "committer": person(x, y), "subject": x}}}));
        let mut bl = bl;
        bl["truncation_reason"] = json!({"kind": "cap", "hint": x});
        let (st, t) = render_blame(&bp, Outcome::Ok(&bl), 500, &a, Some((x, y)));
        assert_eq!(st, 200, "{x}\n{t}");
        assert_inert(&t, x);
        // Errors carry the tool's words: escaped too.
        let err =
            json!({"error": {"code": "snapshot_expired", "detail": x, "hint": y, "reason": x}});
        let (_, t) = render_history(&hp, Outcome::Err(410, &err), &a, Some((x, y)));
        assert_inert(&t, x);
        let (_, t) = render_blame(&bp, Outcome::Err(410, &err), 500, &a, Some((x, y)));
        assert_inert(&t, x);
        // A hostile `at` (S4) goes into every link the pages make: inert.
        let lx = x.to_ascii_lowercase();
        let mut hp = hp.clone();
        hp.at = Some(x.to_string());
        let fh = env(json!({"repo": x, "ref": lx, "path": y, "indexed_commit": x,
            "merges": "no diff", "commits": [row(y)], "before": 3, "cursor": y}));
        let (st, t) = render_history(&hp, Outcome::Ok(&fh), &a, Some((y, y)));
        assert_eq!(st, 200, "{x}\n{t}");
        assert_inert(&t, x);
        let mut bp = bp.clone();
        bp.at = Some(x.to_string());
        let mut bl = bl.clone();
        bl["results"]["ref"] = json!(lx);
        let (st, t) = render_blame(&bp, Outcome::Ok(&bl), 500, &a, Some((y, y)));
        assert_eq!(st, 200, "{x}\n{t}");
        assert_inert(&t, x);
    }
    // The bidi control is a placeholder in text and in attributes.
    let x = HOSTILE[3];
    let hp = HistoryParams {
        repo: Some("r".into()),
        path: Some("p".into()),
        ..Default::default()
    };
    let row = json!({"commit": x, "author": person(x, x), "committer": person(x, x), "subject": x});
    let fh = env(
        json!({"repo": "r", "ref": "refs/heads/main", "path": "p", "indexed_commit": "c",
        "merges": "no diff", "commits": [row]}),
    );
    let (st, t) = render_history(&hp, Outcome::Ok(&fh), &a, None);
    assert_eq!(st, 200, "{t}");
    assert!(!t.contains('\u{202E}'), "a raw bidi control");
    assert!(t.contains("<span class=\"ph\">U+202E</span>"), "{t}");
}

/// A bare repository whose history carries hostile subjects, names,
/// emails and paths, indexed (git keeps what it keeps; the page escapes
/// whatever reaches it).
fn hostile_repo(dir: &std::path::Path) -> (lanternfish_core::Manifest, String) {
    use lanternfish_core::git::hardened_git;
    use std::io::Write;
    use std::process::Stdio;
    let g = dir.join("hostile.git");
    assert!(
        hardened_git()
            .args(["init", "--bare", "-q"])
            .arg(&g)
            .status()
            .unwrap()
            .success()
    );
    let run = |args: &[&str], stdin: &[u8], env: &[(&str, &str)]| -> String {
        let mut c = hardened_git();
        c.arg("--git-dir").arg(&g).args(args);
        for (k, v) in env {
            c.env(k, v);
        }
        let mut ch = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        ch.stdin.take().unwrap().write_all(stdin).unwrap();
        let o = ch.wait_with_output().unwrap();
        assert!(o.status.success(), "git {args:?}");
        String::from_utf8(o.stdout).unwrap().trim().to_string()
    };
    let paths = [
        "x/<img src=x onerror=alert(1)>.rs",
        "y/\" onmouseover=\"alert(2)'.rs",
        "z/a\u{202E}gnp.rs",
    ];
    let mut tip: Option<String> = None;
    let mut t = 1_700_000_000u64;
    for round in 0..3 {
        // One tree per round: each path's content grows by a line.
        let mut dirs: std::collections::BTreeMap<&str, Vec<(String, String)>> = Default::default();
        for p in paths {
            let (d, f) = p.split_once('/').unwrap();
            let body: String = (0..=round).map(|i| format!("line {i} of {f}\n")).collect();
            let blob = run(&["hash-object", "-w", "--stdin"], body.as_bytes(), &[]);
            dirs.entry(d).or_default().push((f.to_string(), blob));
        }
        let mut root = Vec::new();
        for (d, files) in &dirs {
            let mut input = Vec::new();
            for (f, blob) in files {
                input.extend_from_slice(format!("100644 blob {blob}\t{f}").as_bytes());
                input.push(0);
            }
            let tree = run(&["mktree", "-z"], &input, &[]);
            root.extend_from_slice(format!("040000 tree {tree}\t{d}").as_bytes());
            root.push(0);
        }
        let tree = run(&["mktree", "-z"], &root, &[]);
        let names = [
            "Eve\" onmouseover=\"alert(3)",
            "Zed \u{202E}desrever & Co",
            "Mal' onerror='x",
        ];
        let emails = [
            "eve\"onerror=\"x@evil.example",
            "zed@evil.example",
            "mal'@evil.example",
        ];
        let subjects = [
            "</td></tr><script>alert(1)</script> fix",
            "\"><img src=x onerror=alert(2)> & more",
            "\u{202E}evil\u{200B} subject <b>bold</b>",
        ];
        t += 600;
        let date = format!("{t} +0000");
        let mut args = vec!["commit-tree".to_string(), tree];
        if let Some(p) = &tip {
            args.push("-p".into());
            args.push(p.clone());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let msg = format!("{}\n\nbody {round}\n", subjects[round]);
        tip = Some(run(
            &args,
            msg.as_bytes(),
            &[
                ("GIT_AUTHOR_NAME", names[round]),
                ("GIT_AUTHOR_EMAIL", emails[round]),
                ("GIT_AUTHOR_DATE", &date),
                ("GIT_COMMITTER_NAME", names[(round + 1) % 3]),
                ("GIT_COMMITTER_EMAIL", emails[(round + 1) % 3]),
                ("GIT_COMMITTER_DATE", &date),
            ],
        ));
    }
    let tip = tip.unwrap();
    run(&["update-ref", "refs/heads/main", &tip], b"", &[]);
    run(&["symbolic-ref", "HEAD", "refs/heads/main"], b"", &[]);
    let root_tree = run(&["rev-parse", &format!("{tip}^{{tree}}")], b"", &[]);
    let m = lanternfish_core::Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "fixtures".into(),
        repos: vec![lanternfish_core::RepoEntry {
            repo_id: "fixtures/hostile".into(),
            host: "fixtures.local".into(),
            clone_url: String::new(),
            mirror_path: g.clone(),
            hash_algo: lanternfish_core::HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs: vec![lanternfish_core::RefEntry {
                name: "refs/heads/main".into(),
                commit: tip.clone(),
                root_tree,
            }],
        }],
    };
    m.validate().unwrap();
    (m, tip)
}

/// End to end: hostile subjects, author and committer names, emails and
/// paths in a real history render as text on every history page and on
/// the file view's links.
#[test]
fn hostile_history_renders_as_text() {
    use lanternfish_core::Engine;
    use lanternfish_index::SpikeEngine;
    use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot};
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (m, _) = hostile_repo(dir.path());
    let idx = dir.path().join("index");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
    let s = serve(
        history_core(&snap, true, true),
        tokens(),
        Some(PUBLIC),
        |_| {},
    );
    let c = s.sign_in(ALICE);
    let repo = "fixtures%2Fhostile";
    let mut pages = 0;
    for p in [
        "x/<img src=x onerror=alert(1)>.rs",
        "y/\" onmouseover=\"alert(2)'.rs",
        "z/a\u{202E}gnp.rs",
    ] {
        for u in [
            format!("/file?repo={repo}&path={}&lines=1-2", enc(p)),
            format!("/history?repo={repo}&path={}", enc(p)),
            format!("/history?repo={repo}&path={}&lines=1-2", enc(p)),
            format!("/blame?repo={repo}&path={}", enc(p)),
        ] {
            let r = s.get(&u, Some(&c), &[]);
            let t = r.text();
            assert_eq!(r.status, 200, "{u}\n{t}");
            assert_inert(&t, &u);
            pages += 1;
            if !u.starts_with("/file") {
                // The hostile subjects and names reached the page, as text.
                let rows = t.matches(ROW).count() + t.matches("<tr id=\"c-").count();
                assert!(rows >= 1, "{u}\n{t}");
                assert!(
                    t.contains("&lt;/td&gt;&lt;/tr&gt;&lt;script&gt;alert(1)&lt;/script&gt; fix")
                        || t.contains("&quot;&gt;&lt;img src=x onerror=alert(2)&gt; &amp; more")
                        || t.contains("<span class=\"ph\">U+202E</span>evil"),
                    "{u}\n{t}"
                );
            }
        }
        let t = s
            .get(
                &format!("/history?repo={repo}&path={}", enc(p)),
                Some(&c),
                &[],
            )
            .text();
        assert!(t.contains("Eve&quot; onmouseover=&quot;alert(3)"), "{t}");
        assert!(
            t.contains("Zed <span class=\"ph\">U+202E</span>desrever &amp; Co"),
            "{t}"
        );
        assert!(t.contains("Mal&#39; onerror=&#39;x"), "{t}");
    }
    assert_eq!(pages, 12);
}

/// U+200B and U+2060 in a path and in a line are marked on the file,
/// search, blame and tree pages, in text and in titles; links, form values
/// and the tool call keep the real name, and highlights stay on the same
/// characters. U+200C, U+200D and U+FEFF are written as they are.
#[test]
fn zero_width_space_and_word_joiner_are_marked_on_every_page() {
    const DIR: &str = "s\u{2060}rc";
    const PATH: &str = "s\u{2060}rc/lod\u{200B}ash.rs";
    const KEPT: &str = "// a\u{200C}b\u{200D}c";
    let marked = |s: &str| {
        s.replace('\u{200B}', "<span class=\"ph\">U+200B</span>")
            .replace('\u{2060}', "<span class=\"ph\">U+2060</span>")
    };
    let plain = |s: &str| {
        s.replace('\u{200B}', "U+200B")
            .replace('\u{2060}', "U+2060")
    };
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let body = format!("\u{FEFF}{KEPT}\nlet a\u{200B}b = \"x\u{2060}y\"; needle();\n");
    let m = corpus::make_corpus(
        dir.path(),
        "t",
        vec![("fixtures/zw", "main", vec![("main", vec![(PATH, body)])])],
    );
    let snap = corpus::build_index(&m, &dir.path().join("idx"));
    let s = serve(
        history_core(&snap, true, true),
        tokens(),
        Some(PUBLIC),
        |_| {},
    );
    let c = s.sign_in(ALICE);
    let page = |u: &str| {
        let r = s.get(u, Some(&c), &[]);
        let t = r.text();
        assert_eq!(r.status, 200, "{u}\n{t}");
        for ch in ['\u{200B}', '\u{2060}'] {
            assert!(!t.contains(ch), "{u}: a raw U+{:04X}\n{t}", ch as u32);
        }
        t
    };
    let q = format!("repo=fixtures%2Fzw&path={}", enc(PATH));
    let file = page(&format!("/file?{q}"));
    let blame = page(&format!("/blame?{q}"));
    let search = page(&format!(
        "/search?q={}",
        enc("\"b = \" or needle or x\u{2060}y")
    ));
    let root = page("/tree?repo=fixtures%2Fzw");
    let tree = page(&format!("/tree?repo=fixtures%2Fzw&path={}", enc(DIR)));

    // The name: marked in text, on a link that carries the real one.
    for (t, name) in [
        (&file, "lod\u{200B}ash.rs"),
        (&blame, "lod\u{200B}ash.rs"),
        (&search, "lod\u{200B}ash.rs"),
        (&root, DIR),
        (&tree, "lod\u{200B}ash.rs"),
    ] {
        assert!(t.contains(&marked(name)), "{t}");
        let real = urls(t).iter().any(|u| {
            u.split_once('?')
                .and_then(|(_, q)| decode_query(q).ok())
                .is_some_and(|ps| ps.iter().any(|(k, v)| k == "path" && v.contains(name)))
        });
        assert!(real, "no link with the real name {name:?}\n{t}");
    }
    // A title (an attribute) holds the mark as plain text.
    let scope = format!("title=\"fixtures/zw/{}/\"", plain(DIR));
    assert!(tree.contains(&scope), "{tree}");
    // A form submits the real name.
    assert!(tree.contains("value=\"s&#x2060;rc\""), "{tree}");

    // Highlighted code: the string's span holds the mark, and the line is
    // complete on both pages that highlight.
    let string = "<span class=\"t-s\">&quot;x<span class=\"ph\">U+2060</span>y&quot;</span>;";
    for t in [&file, &blame] {
        assert!(t.contains(string), "{t}");
        assert!(t.contains(&marked("a\u{200B}b = ")), "{t}");
        assert!(t.contains(KEPT) && t.contains('\u{FEFF}'), "{t}");
    }
    // Match spans before, on and after the characters.
    for m in ["b = ", "x\u{2060}y", "needle"] {
        assert!(
            search.contains(&format!("<mark>{}</mark>", marked(m))),
            "{m:?}\n{search}"
        );
    }

    // The copied tool call decodes to the real path; the citation is marked
    // and points to the permalink instead of a Copy button.
    assert!(file.contains("s\\u2060rc/lod\\u200bash.rs"), "{file}");
    assert!(file.contains("data-copy=\"call-json\""), "{file}");
    assert!(file.contains("copy the permalink instead"), "{file}");
    assert!(!file.contains("data-copy=\"cite\""), "{file}");
}

/// The page title is text only: a browser shows markup inside `<title>` as
/// it is written. A name with U+200B, U+202E, a control character and
/// `</title><script>` is marked there as plain `U+XXXX` and stays escaped.
/// The commit page's title is the id a request names, whatever it holds.
#[test]
fn page_titles_hold_marks_as_plain_text() {
    // A directory a tree page can show: no control character.
    const DIR: &str = "z\u{200B}w\u{202E}<b>d";
    const DIR_TITLE: &str = "zU+200BwU+202E&lt;b&gt;d";
    const PATH: &str = "z\u{200B}w\u{202E}r\u{1}c</title><script>x.rs";
    const TITLE: &str = "zU+200BwU+202ErU+0001c&lt;/title&gt;&lt;script&gt;x.rs";
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = corpus::make_corpus(
        dir.path(),
        "t",
        vec![(
            "fixtures/title",
            "main",
            vec![(
                "main",
                vec![
                    (PATH, "needle();\n".to_string()),
                    ("z\u{200B}w\u{202E}<b>d/x.rs", "x\n".to_string()),
                ],
            )],
        )],
    );
    let snap = corpus::build_index(&m, &dir.path().join("idx"));
    let s = serve(
        history_core(&snap, true, true),
        tokens(),
        Some(PUBLIC),
        |_| {},
    );
    let c = s.sign_in(ALICE);
    let q = format!("repo=fixtures%2Ftitle&path={}", enc(PATH));
    for u in [
        format!("/file?{q}"),
        format!("/blame?{q}"),
        format!("/history?{q}"),
        format!("/search?q={}", enc(PATH)),
        format!("/find?q={}", enc(PATH)),
        format!("/tree?repo=fixtures%2Ftitle&path={}", enc(DIR)),
        format!("/symbol?sym={}", enc(PATH)),
        format!("/explain?q={}", enc(PATH)),
        format!("/commit?repo=fixtures%2Ftitle&commit={}", enc(PATH)),
        format!("/commits?{q}"),
    ] {
        let r = s.get(&u, Some(&c), &[]);
        let t = r.text();
        let (_, rest) = t.split_once("<title>").expect("a title");
        let (title, _) = rest.split_once("</title>").expect("a closed title");
        let route = u.split_once('?').unwrap().0;
        match route {
            "/commit" => assert_eq!(title, "Commit · lanternfish", "{u}"),
            "/commits" => assert_eq!(title, "Commits · lanternfish", "{u}"),
            "/tree" => {
                assert_eq!(r.status, 200, "{u}: {t}");
                let want = format!("fixtures/title/{DIR_TITLE} · lanternfish");
                assert_eq!(title, want, "{u}");
            }
            _ => assert!(title.contains(TITLE), "{u}: {title}"),
        }
        assert!(!title.contains('<'), "{u}: {title}");
        assert_inert(&t, &u);
    }
}

/// Blame of a file whose path was not UTF-8 in an older commit: the line's
/// tooltip and the path before the commit each say so, and an altered path
/// names no file, so it gets no Compare link.
#[test]
fn blame_marks_each_altered_path_and_links_none() {
    let a = asset_paths();
    let p = BlameParams {
        repo: Some("h/r".into()),
        path: Some("new.txt".into()),
        ..Default::default()
    };
    let id = |c: &str| c.repeat(40);
    let page = |line_lossy: bool, previous_lossy: bool| {
        let mut c = json!({"subject": "s", "author": full_person("A"),
            "committer": full_person("C"), "boundary": false,
            "previous": {"commit": id("b"), "path": "old\u{FFFD}.txt"}});
        let mut line = json!({"line": 1, "commit": id("a"), "orig_line": 1,
            "orig_path": "was\u{FFFD}.txt", "text": "x"});
        if previous_lossy {
            c["previous"]["path_lossy"] = json!(true);
        }
        if line_lossy {
            line["orig_path_lossy"] = json!(true);
        }
        let mut v = full_env(json!({"repo": "h/r", "ref": "refs/heads/main",
            "path": "new.txt", "indexed_commit": id("a"), "total_lines": 1,
            "start_line": 1, "end_line": 1, "lines": [line], "commits": {}}));
        v["results"]["commits"][id("a")] = c;
        let (st, t) = render_blame(&p, Outcome::Ok(&v), 500, &a, None);
        assert_eq!(st, 200, "{t}");
        t
    };
    const SAYS: &str = "path not valid UTF-8";
    for (line_lossy, previous_lossy) in [(false, false), (true, false), (false, true), (true, true)]
    {
        let t = page(line_lossy, previous_lossy);
        let (_, rest) = t
            .split_once("title=\"line 1 in aaaaaaaaaaaa at was\u{FFFD}.txt")
            .unwrap_or_else(|| panic!("no tooltip: {t}"));
        let (tooltip, _) = rest.split_once('"').unwrap();
        assert_eq!(tooltip.contains(SAYS), line_lossy, "{tooltip}");
        let (_, rest) = t
            .split_once("<span class=\"path\">old\u{FFFD}.txt</span>")
            .unwrap_or_else(|| panic!("no path before: {t}"));
        let (cell, _) = rest.split_once("</td>").unwrap();
        assert_eq!(cell.contains(SAYS), previous_lossy, "{cell}");
        assert_eq!(cell.contains(">Compare</a>"), !line_lossy, "{cell}");
        let said = usize::from(line_lossy) + usize::from(previous_lossy);
        assert_eq!(t.matches(SAYS).count(), said, "{t}");
    }
}

// -------------------------------------------------------- honesty rule

fn full_person(tag: &str) -> Value {
    json!({"name": format!("name{tag}"), "email": format!("email{tag}"),
           "time": 1_700_000_100, "tz": format!("tz{tag}")})
}

fn full_env(results: Value) -> Value {
    json!({
        "complete": false,
        "truncation_reason": {"kind": "k_limit", "hint": "hintA"},
        "exact_topk": false,
        "order": "history",
        "budget_profile": "eval",
        "generation": "genA",
        "snapshot": "snapA",
        "index_lag_s": 101,
        "perm_as_of": "asofA",
        "perm_staleness_s": 102,
        "perm_source": "srcA",
        "skipped": [{"reason": "reasonA", "scope": {"repo": "srepoA", "ref": "srefA"},
                     "count": 103, "walked_until": 1_700_000_200,
                     "suggested": {"param": "paramA", "hint": "shintA"}}],
        "skipped_hint": "noteA",
        "history": [{"repo": "hrepoA", "commits_walked": 104, "commits_in_scope": 105}],
        "meta": {"merges": "no diff"},
        "results": results,
    })
}

/// The unreadable-answer page of `render`: an unknown envelope key.
fn refusal(render: &dyn Fn(&Value) -> (u16, String), ok: &Value) -> (u16, String) {
    let mut v = ok.clone();
    v["new_envelope_field"] = json!(1);
    let r = render(&v);
    assert_eq!(r.0, 500);
    r
}

/// The honesty rule (rank-ui step 2) on `/history` (both kinds) and
/// `/blame`: every field read is shown, or listed in `NOT_SHOWN`; fields
/// tied to the request have one legal value (their change is refused);
/// a real answer's keys are all in the full answer.
#[test]
fn every_read_field_is_shown_or_listed() {
    let a = asset_paths();
    let commit = |tag: &str| {
        json!({"commit": format!("commit{tag}"), "author": full_person(&format!("a{tag}")),
               "committer": full_person(&format!("c{tag}")), "subject": format!("subj{tag}"),
               "subject_cut": true})
    };
    // file_history.
    let hp = HistoryParams {
        repo: Some("repoA".into()),
        ref_name: None,
        path: Some("pathA".into()),
        at: None,
        lines: None,
        cursor: Some("curIn".into()),
    };
    let fh = full_env(
        json!({"repo": "repoA", "ref": "refs/heads/refA", "path": "pathA",
        "indexed_commit": "tipA", "merges": "no diff", "commits": [commit("A")],
        "before": 106, "cursor": "curA"}),
    );
    let render_fh = |v: &Value| render_history(&hp, Outcome::Ok(v), &a, None);
    let fixed = [
        "order",
        "meta.merges",
        "results.repo",
        "results.path",
        "results.merges",
    ];
    let budget_parity = |v: &mut Value| v["budget_profile"] = json!("parity");
    let changes: [Change<'_>; 1] = [("budget_profile", &budget_parity)];
    let mut bad = unshown_fields(
        "/history",
        &fh,
        &changes,
        &fixed,
        &refusal(&render_fh, &fh),
        &render_fh,
    );
    // line_history: a row with ranges and a row withheld.
    let mut lp = hp.clone();
    lp.lines = Some("7-9".into());
    let mut withheld = commit("W");
    withheld["ranges"] = json!(null);
    withheld["reason"] = json!("merge");
    let mut ranged = commit("R");
    ranged["ranges"] =
        json!([{"old_start": 107, "old_len": 108, "new_start": 109, "new_len": 110}]);
    let lh = full_env(
        json!({"repo": "repoA", "ref": "refs/heads/refA", "path": "pathA",
        "indexed_commit": "tipA", "start_line": 7, "end_line": 8, "merges": "no diff",
        "commits": [ranged, withheld], "before": 106, "cursor": "curA"}),
    );
    let render_lh = |v: &Value| render_history(&lp, Outcome::Ok(v), &a, None);
    let reason_binary = |v: &mut Value| v["results"]["commits"][1]["reason"] = json!("binary");
    let end_seven = |v: &mut Value| v["results"]["end_line"] = json!(7);
    // The withheld row's ranges are null: given, they replace the reason.
    let ranges_given = |v: &mut Value| {
        let r = &mut v["results"]["commits"][1];
        r["ranges"] = json!([{"old_start": 1, "old_len": 1, "new_start": 1, "new_len": 1}]);
        r.as_object_mut().unwrap().remove("reason");
    };
    let lchanges: [Change<'_>; 4] = [
        ("budget_profile", &budget_parity),
        ("results.commits[].reason", &reason_binary),
        ("results.end_line", &end_seven),
        ("results.commits[].ranges", &ranges_given),
    ];
    let mut lfixed = fixed.to_vec();
    lfixed.push("results.start_line");
    for b in unshown_fields(
        "/history",
        &lh,
        &lchanges,
        &lfixed,
        &refusal(&render_lh, &lh),
        &render_lh,
    ) {
        if !bad.contains(&b) {
            bad.push(b);
        }
    }
    // blame.
    let bp = BlameParams {
        repo: Some("repoA".into()),
        ref_name: None,
        path: Some("pathA".into()),
        at: None,
        from: Some("3".into()),
    };
    let mut bc = commit("B");
    bc.as_object_mut().unwrap().remove("commit");
    bc.as_object_mut().unwrap().remove("subject_cut");
    bc["boundary"] = json!(true);
    bc["previous"] = json!({"commit": "prevA", "path": "ppathA", "path_cut": true});
    let bl = full_env(
        json!({"repo": "repoA", "ref": "refs/heads/refA", "path": "pathA",
        "indexed_commit": "tipA", "total_lines": 111, "start_line": 3, "end_line": 3,
        "lines": [{"line": 3, "commit": "commitB", "orig_line": 112, "orig_path": "opathA",
                   "orig_path_cut": true,
                   "text": "textA", "cut": true, "text_lossy": true}],
        "commits": {"commitB": bc}}),
    );
    let render_bl = |v: &Value| render_blame(&bp, Outcome::Ok(v), 500, &a, None);
    // A line's commit is tied to the commits map: rename both.
    let rename = |v: &mut Value| {
        let c = v["results"]["commits"]
            .as_object_mut()
            .unwrap()
            .remove("commitB")
            .unwrap();
        v["results"]["commits"]["commitBQ"] = c;
        v["results"]["lines"][0]["commit"] = json!("commitBQ");
    };
    let bchanges: [Change<'_>; 2] = [
        ("budget_profile", &budget_parity),
        ("results.lines[].commit", &rename),
    ];
    let bfixed = [
        "order",
        "meta.merges",
        "results.repo",
        "results.path",
        "results.start_line",
        "results.end_line",
        "results.lines[].line",
    ];
    for b in unshown_fields(
        "/blame",
        &bl,
        &bchanges,
        &bfixed,
        &refusal(&render_bl, &bl),
        &render_bl,
    ) {
        if !bad.contains(&b) {
            bad.push(b);
        }
    }
    assert!(bad.is_empty(), "the honesty rule:\n{}", bad.join("\n"));

    // Every key of a real answer is in the full answers, at every level.
    let b = built(Hidden::Base, false);
    let core = history_core_with(&b.snap, true, true, small());
    let call = |t: &str, args: Value| {
        tools::call_as(
            &core,
            &Principal::user("bob"),
            t,
            &args,
            CancelToken::new(),
            true,
        )
        .unwrap()
        .structured
    };
    let mut real = call("file_history", json!({"repo": REPO, "path": "src", "k": 2}));
    let c = real["results"]["cursor"].as_str().unwrap().to_string();
    keys_within(&real, &fh, "");
    real = call(
        "file_history",
        json!({"repo": REPO, "path": "src", "k": 2, "cursor": c}),
    );
    keys_within(&real, &fh, "");
    let real = call(
        "line_history",
        json!({"repo": REPO, "path": "src/b.rs", "start_line": 1, "end_line": 3, "k": 2}),
    );
    keys_within(&real, &lh, "");
    // The commits map is keyed by commit id: each value under the full
    // answer's one key.
    let mut real = call(
        "blame",
        json!({"repo": REPO, "ref": "v1", "path": "src/a.rs"}),
    );
    let commits = real["results"]["commits"].as_object().unwrap().clone();
    assert!(commits.len() > 1);
    for (_, c) in commits {
        real["results"]["commits"] = json!({"commitB": c});
        keys_within(&real, &bl, "");
    }
}

/// The `REFUSED` fields of `/history` and `/blame` (the envelope's
/// `rank`, `before`, `cursor`), and an `order` but `history`, make each
/// page the unreadable-answer page, byte for byte.
#[test]
fn every_refused_field_fails_the_page_closed() {
    use lanternfish_server::web::view::REFUSED;
    let a = asset_paths();
    let hp = HistoryParams {
        repo: Some("r".into()),
        path: Some("p".into()),
        ..Default::default()
    };
    let bp = BlameParams {
        repo: Some("r".into()),
        path: Some("p".into()),
        ..Default::default()
    };
    let fh = full_env(json!({"repo": "r", "ref": "refs/heads/main", "path": "p",
        "indexed_commit": "c", "merges": "no diff", "commits": []}));
    let bl = full_env(json!({"repo": "r", "ref": "refs/heads/main", "path": "p",
        "indexed_commit": "c", "total_lines": 0, "start_line": 1, "end_line": 0,
        "lines": [], "commits": {}}));
    type Render<'a> = Box<dyn Fn(&Value) -> (u16, String) + 'a>;
    let pages: [(&str, Value, Render<'_>); 2] = [
        (
            "/history",
            fh,
            Box::new(|v: &Value| render_history(&hp, Outcome::Ok(v), &a, None)),
        ),
        (
            "/blame",
            bl,
            Box::new(|v: &Value| render_blame(&bp, Outcome::Ok(v), 500, &a, None)),
        ),
    ];
    for (page, ok, render) in &pages {
        assert_eq!(render(ok).0, 200, "{page}");
        let unreadable = refusal(render.as_ref(), ok);
        let mut n = 0;
        for (_, f, _) in REFUSED.iter().filter(|(p, _, _)| p == page) {
            let mut v = ok.clone();
            v[*f] = match *f {
                "rank" => json!({"profile": "strict", "version": "r2"}),
                "before" => json!(1),
                _ => json!("lfc1.x"),
            };
            assert_eq!(render(&v), unreadable, "{page} {f}");
            n += 1;
        }
        assert_eq!(n, 3, "{page}");
        for o in ["canonical", "rank", "nav_role", "bogus"] {
            let mut v = ok.clone();
            v["order"] = json!(o);
            if o == "rank" {
                v["rank"] = json!({"profile": "strict", "version": "r2"});
            }
            assert_eq!(render(&v), unreadable, "{page} {o}");
        }
        let mut v = ok.clone();
        v["meta"]["merges"] = json!("diffed");
        assert_eq!(render(&v), unreadable, "{page} meta");
    }
}

/// An answer that is not about what the page asked (another path, repo,
/// line window, a `before` on a first page, a blamed line out of order or
/// naming an unlisted commit, a row with both ranges and a reason) is the
/// unreadable-answer page.
#[test]
fn an_answer_that_does_not_fit_the_request_is_refused() {
    let a = asset_paths();
    let hp = HistoryParams {
        repo: Some("r".into()),
        path: Some("p".into()),
        ..Default::default()
    };
    let fh = full_env(json!({"repo": "r", "ref": "refs/heads/main", "path": "p",
        "indexed_commit": "c", "merges": "no diff", "commits": []}));
    let rh = |v: &Value| render_history(&hp, Outcome::Ok(v), &a, None);
    assert_eq!(rh(&fh).0, 200);
    let unreadable = refusal(&rh, &fh);
    for (k, val) in [
        ("path", json!("q")),
        ("repo", json!("s")),
        ("before", json!(0)),
        ("merges", json!("x")),
    ] {
        let mut v = fh.clone();
        v["results"][k] = val;
        assert_eq!(rh(&v), unreadable, "{k}");
    }
    let mut lp = hp.clone();
    lp.lines = Some("2-4".into());
    let row = json!({"commit": "c", "author": full_person("a"), "committer": full_person("b"),
        "subject": "s", "ranges": [{"old_start": 1, "old_len": 1, "new_start": 1, "new_len": 1}]});
    let lh = full_env(json!({"repo": "r", "ref": "refs/heads/main", "path": "p",
        "indexed_commit": "c", "start_line": 2, "end_line": 4, "merges": "no diff",
        "commits": [row]}));
    let rl = |v: &Value| render_history(&lp, Outcome::Ok(v), &a, None);
    assert_eq!(rl(&lh).0, 200);
    let unreadable = refusal(&rl, &lh);
    for f in [
        &(|v: &mut Value| v["results"]["start_line"] = json!(1)) as &dyn Fn(&mut Value),
        &|v: &mut Value| v["results"]["end_line"] = json!(5),
        &|v: &mut Value| v["results"]["commits"][0]["reason"] = json!("merge"),
        &|v: &mut Value| v["results"]["commits"][0]["ranges"] = json!(null),
    ] {
        let mut v = lh.clone();
        f(&mut v);
        assert_eq!(rl(&v), unreadable, "{v}");
    }
    let bp = BlameParams {
        repo: Some("r".into()),
        ref_name: None,
        path: Some("p".into()),
        at: None,
        from: Some("2".into()),
    };
    let bc = json!({"author": full_person("a"), "committer": full_person("b"), "subject": "s"});
    let bl = full_env(json!({"repo": "r", "ref": "refs/heads/main", "path": "p",
        "indexed_commit": "c", "total_lines": 5, "start_line": 2, "end_line": 3,
        "lines": [{"line": 2, "commit": "x", "orig_line": 1, "text": "t"},
                  {"line": 3, "commit": "x", "orig_line": 2, "text": "u"}],
        "commits": {"x": bc}}));
    let rb = |v: &Value| render_blame(&bp, Outcome::Ok(v), 500, &a, None);
    assert_eq!(rb(&bl).0, 200);
    let unreadable = refusal(&rb, &bl);
    for f in [
        &(|v: &mut Value| v["results"]["start_line"] = json!(1)) as &dyn Fn(&mut Value),
        &|v: &mut Value| v["results"]["lines"][1]["line"] = json!(4),
        &|v: &mut Value| v["results"]["end_line"] = json!(4),
        &|v: &mut Value| v["results"]["total_lines"] = json!(2),
        &|v: &mut Value| v["results"]["lines"][1]["commit"] = json!("y"),
        &|v: &mut Value| v["results"]["commits"]["z"] = v["results"]["commits"]["x"].clone(),
        &|v: &mut Value| v["results"]["path"] = json!("q"),
    ] {
        let mut v = bl.clone();
        f(&mut v);
        assert_eq!(rb(&v), unreadable, "{v}");
    }
}

/// `/metrics` counts the UI's history calls exactly when history is
/// served: the table is the served tools plus `UI_TOOLS` (unchanged), and
/// a served history tool is among the served tools.
#[test]
fn ui_history_calls_are_counted_only_when_served() {
    use lanternfish_server::tool_metrics::ToolMetrics;
    use lanternfish_server::toolset::Toolset;
    let on = ToolMetrics::for_toolset(&Toolset::default().with_history(true).unwrap());
    let off = ToolMetrics::for_toolset(&Toolset::default().with_history(false).unwrap());
    for t in tools::UI_HISTORY_TOOLS {
        assert!(on.start("ui", t).is_some(), "{t}");
        assert!(off.start("ui", t).is_none(), "{t}");
        assert!(!tools::UI_TOOLS.contains(&t), "{t}");
    }
    assert_eq!(
        off.render(),
        ToolMetrics::for_toolset(&Toolset::default()).render(),
        "history off: the metrics of today"
    );
}

/// An answer about another ref than the one asked for is the
/// unreadable-answer page (the page's links name the asked ref): with a
/// `ref`, the answer's full name equals it or ends in `/` and it; without
/// one, or with `HEAD`, it is a `refs/` name.
#[test]
fn an_answer_about_another_ref_is_refused() {
    let a = asset_paths();
    let fh = |r: &str| {
        full_env(
            json!({"repo": "r", "ref": r, "path": "p", "indexed_commit": "c",
            "merges": "no diff", "commits": []}),
        )
    };
    let lh = |r: &str| {
        full_env(
            json!({"repo": "r", "ref": r, "path": "p", "indexed_commit": "c",
            "start_line": 2, "end_line": 4, "merges": "no diff", "commits": []}),
        )
    };
    let bl = |r: &str| {
        full_env(
            json!({"repo": "r", "ref": r, "path": "p", "indexed_commit": "c",
            "total_lines": 0, "start_line": 1, "end_line": 0, "lines": [], "commits": {}}),
        )
    };
    let cases: [(Option<&str>, &[&str], &[&str]); 4] = [
        (
            Some("v1"),
            &["refs/tags/v1", "v1"],
            &[
                "refs/heads/main",
                "refs/tags/xv1",
                "refs/tags/v1x",
                "refs/tags/v1/",
            ],
        ),
        (
            Some("refs/tags/v1"),
            &["refs/tags/v1"],
            &["refs/heads/main", "refs/tags/v10"],
        ),
        (
            None,
            &["refs/heads/main", "refs/tags/v1"],
            &["main", "v1", "", "HEAD"],
        ),
        (Some("HEAD"), &["refs/heads/main"], &["main", "HEAD"]),
    ];
    for (asked, ok, bad) in cases {
        let hp = HistoryParams {
            repo: Some("r".into()),
            ref_name: asked.map(str::to_string),
            path: Some("p".into()),
            ..Default::default()
        };
        let mut lp = hp.clone();
        lp.lines = Some("2-4".into());
        let bp = BlameParams {
            repo: Some("r".into()),
            ref_name: asked.map(str::to_string),
            path: Some("p".into()),
            at: None,
            from: None,
        };
        type R<'x> = Box<dyn Fn(&str) -> (u16, String) + 'x>;
        let pages: [(&str, R<'_>); 3] = [
            (
                "file",
                Box::new(|r| render_history(&hp, Outcome::Ok(&fh(r)), &a, None)),
            ),
            (
                "lines",
                Box::new(|r| render_history(&lp, Outcome::Ok(&lh(r)), &a, None)),
            ),
            (
                "blame",
                Box::new(|r| render_blame(&bp, Outcome::Ok(&bl(r)), 500, &a, None)),
            ),
        ];
        for (kind, render) in &pages {
            for r in ok {
                assert_eq!(render(r).0, 200, "{kind} {asked:?} {r}");
            }
            for r in bad {
                let (st, t) = render(r);
                assert_eq!(st, 500, "{kind} {asked:?} {r}");
                assert!(!t.contains(ROW), "{kind} {r}");
            }
        }
    }
}

/// The `href` of the link with `id`, decoded.
fn link(html: &str, id: &str) -> Option<String> {
    let k = format!("<a id=\"{id}\" href=\"");
    let rest = &html[html.find(&k)? + k.len()..];
    Some(unescape(&rest[..rest.find('"')?]))
}

/// On a permalink (`at`) the file shows a pinned commit's lines while the
/// history tools read the ref's tip: the History and Blame links stay
/// (the blame page names its commit), but no line numbers are carried
/// (no `from`, no line-history link) until the tools take `at` (S4).
#[test]
fn a_permalink_carries_its_commit_to_history() {
    let b = built(Hidden::Base, false);
    let s = serve(
        history_core(&b.snap, true, true),
        tokens(),
        Some(PUBLIC),
        |_| {},
    );
    let c = s.sign_in(BOB);
    let base = format!("/file?repo={REPO_Q}&ref=v1&path=src%2Fa.rs&lines=3-5");
    let t = s.get(&base, Some(&c), &[]).text();
    assert_eq!(
        link(&t, "blame").as_deref(),
        Some("/blame?repo=fixtures%2Fhistory&ref=v1&path=src%2Fa.rs&from=3")
    );
    assert!(link(&t, "linehistory").is_some(), "{t}");
    // S4: on a permalink the links carry the commit shown as `at`, with the
    // line numbers of that commit's file.
    let pinned = format!("{base}&at={}", b.fx.v1);
    let r = s.get(&pinned, Some(&c), &[]);
    let t = r.text();
    assert_eq!(r.status, 200, "{t}");
    assert!(t.contains(&b.fx.v1[..12]), "the pinned commit is shown");
    let at = format!("at={}", b.fx.v1);
    let h = link(&t, "history").expect("History link");
    let bl = link(&t, "blame").expect("Blame link");
    let lh = link(&t, "linehistory").expect("History of lines link");
    for l in [&h, &bl, &lh] {
        assert!(l.contains(&at), "{l}");
    }
    assert_eq!(
        bl,
        format!("/blame?repo=fixtures%2Fhistory&ref=refs%2Ftags%2Fv1&path=src%2Fa.rs&{at}&from=3")
    );
    assert!(lh.contains("lines=3-5"), "{lh}");
    // Each page reads the history from that commit and links back to it.
    for l in [&h, &bl, &lh] {
        let r = s.get(l, Some(&c), &[]);
        let t = r.text();
        assert_eq!(r.status, 200, "{l}: {t}");
        assert!(t.contains(&b.fx.v1[..12]), "{l}");
        assert!(!t.contains("The response could not be shown"), "{l}: {t}");
    }
    // The blame page's lines are the pinned commit's: line 3 links to the
    // permalink's line 3.
    let t = s.get(&bl, Some(&c), &[]).text();
    assert!(
        t.contains(&format!("{at}&amp;lines=3#L3")) || t.contains(&format!("{at}&lines=3#L3")),
        "{t}"
    );
    // The pinned commit's lines, not the ref's tip's: at c5 `src/a.rs` has
    // ten lines and line 3 is c3's.
    let main_at =
        |at: &str| format!("/blame?repo={REPO_Q}&ref=main&path=src%2Fa.rs&at={at}&from=3");
    let old = s.get(&main_at(b.fx.id("c5")), Some(&c), &[]);
    let old_t = old.text();
    assert_eq!(old.status, 200, "{old_t}");
    // main's tip has no src/a.rs (renamed to src/b.rs): the same page at
    // the tip answers unknown_path, so the page above read c5.
    let tip = s.get(&main_at(&b.fx.main), Some(&c), &[]).text();
    assert!(old_t.contains(" of 10"), "{old_t}");
    assert!(tip.contains("unknown_path"), "{tip}");
    let c3 = &b.fx.id("c3")[..12];
    assert!(old_t.contains(c3), "line 3 is c3's at c5: {old_t}");
    assert!(
        old_t.contains(&format!("at={}&amp;lines=3#L3", b.fx.id("c5")))
            || old_t.contains(&format!("at={}&lines=3#L3", b.fx.id("c5"))),
        "{old_t}"
    );
    // A bad `at` is refused by the request alone.
    let r = s.get(
        &format!("/blame?repo={REPO_Q}&ref=v1&path=src%2Fa.rs&at=zz"),
        Some(&c),
        &[],
    );
    assert_eq!(r.status, 400, "{}", r.text());
    // A hidden commit as `at`: the tool's one unusable refusal.
    let r = s.get(
        &format!(
            "/history?repo={REPO_Q}&ref=v1&path=src%2Fa.rs&at={}",
            b.fx.id("forge_target")
        ),
        Some(&c),
        &[],
    );
    assert!(
        r.text().contains(lanternfish_server::history::UNUSABLE),
        "{}",
        r.text()
    );
}

#[test]
fn repository_commits_link_from_the_tree_to_the_pinned_commit() {
    let b = built(Hidden::Base, false);
    let s = serve(
        history_core(&b.snap, true, false),
        tokens(),
        Some(PUBLIC),
        |_| {},
    );
    let cookie = s.sign_in(BOB);
    let get = |url: &str| s.get(url, Some(&cookie), &[]);
    let tree = get(&format!("/tree?repo={REPO_Q}"));
    assert!(tree.text().contains(">Commits</a>"));
    let list = get(&format!("/commits?repo={REPO_Q}"));
    assert_eq!(list.status, 200, "{}", list.text());
    let next = next_link(&list.text()).expect("the fixture has more than fifty commits");
    let following = get(&next);
    assert_eq!(following.status, 200, "{}", following.text());
    assert!(next_link(&following.text()).is_none());
    assert!(following.text().contains(b.fx.id("skew")));
    let detail = format!("/commit?repo={REPO_Q}&commit={}", b.fx.main);
    assert!(
        list.text().contains(&detail.replace('&', "&amp;")),
        "{}",
        list.text()
    );
    let d = get(&detail);
    assert_eq!(d.status, 200, "{}", d.text());
    assert!(d.text().contains("Changed files"));
    assert!(d.text().contains(">Show patches</a>"));
    let patch = get(&format!("{detail}&patch=true"));
    assert_eq!(patch.status, 200, "{}", patch.text());
    assert!(patch.text().contains(">Hide patches</a>"));
    assert!(
        d.text().contains("remove the needle\n\nSigned-off-by:"),
        "{}",
        d.text()
    );
    assert!(
        patch.text().contains("\n-let needle = 1;"),
        "{}",
        patch.text()
    );
    for (name, against) in [("root", "empty tree"), ("merge", "first parent")] {
        let commit = get(&format!("/commit?repo={REPO_Q}&commit={}", b.fx.id(name)));
        assert_eq!(commit.status, 200, "{}", commit.text());
        assert!(commit.text().contains(&format!("Compared with {against}")));
    }
    let hidden = get(&format!(
        "/commit?repo={REPO_Q}&commit={}",
        b.fx.id("forge_target")
    ));
    assert_eq!(hidden.status, 404, "{}", hidden.text());
    let filtered = get(&format!(
        "/commits?repo={REPO_Q}&author=nobody-matches-this"
    ));
    assert_eq!(filtered.status, 200, "{}", filtered.text());
    assert!(filtered.text().contains("0 commits on this page"));
    assert_eq!(get(&format!("{detail}&patch=unknown")).status, 400);
}

#[test]
fn commit_search_rows_link_to_details_and_follow_the_history_cursor() {
    let b = built(Hidden::Base, false);
    let server = serve(
        history_core(&b.snap, true, false),
        tokens(),
        Some(PUBLIC),
        |_| {},
    );
    let cookie = server.sign_in(BOB);
    let first = server.get("/search?q=type%3Acommit&k=1", Some(&cookie), &[]);
    assert_eq!(first.status, 200, "{}", first.text());
    let text = first.text();
    assert!(
        text.contains("1 commit on this page") && text.contains("history: walked"),
        "{text}"
    );
    assert!(text.contains("/commit?repo="));
    assert!(!text.contains(b.fx.id("hidden")) && !text.contains("@example.com"));
    let next = next_link(&text).expect("another page of visible commits");
    let second = server.get(&next, Some(&cookie), &[]);
    assert_eq!(second.status, 200, "{}", second.text());
    assert!(second.text().contains("This page shows results 2 to 2."));
    let empty = server.get(
        "/search?q=type%3Acommit%20author%3Ano-such-author",
        Some(&cookie),
        &[],
    );
    assert_eq!(empty.status, 200, "{}", empty.text());
    assert!(empty.text().contains("No matching commits."));
}

// ------------------------------------------- commit pages and commit search

fn pairs(q: &str) -> Vec<(String, String)> {
    lanternfish_server::web::url::decode_query(q).unwrap()
}

/// A full commit id made of one repeated hex digit.
fn hex(d: char) -> String {
    d.to_string().repeat(40)
}

/// The canned `/commits` answer with every field the page reads: a later
/// page (`before`, `cursor`) of a filtered list.
fn full_commits() -> Value {
    let row = |c: char, p: char, tag: &str| {
        json!({"commit": hex(c), "parents": [hex(p)], "author": full_person(&format!("a{tag}")),
               "committer": full_person(&format!("c{tag}")), "subject": format!("subj{tag}"),
               "subject_cut": true, "parent_count": 103, "parents_cut": true})
    };
    full_env(
        json!({"repo": "repoA", "ref": "refs/heads/refA", "path": "pathA",
        "indexed_commit": hex('1'), "merges": "no diff", "commits": [row('2', '3', "A")],
        "before": 106, "cursor": "curA"}),
    )
}

/// The canned `/commit` answer (patches on): one change with a patch, one
/// withheld with a reason. `read_commit` answers in compare's order, with
/// no history fields.
fn full_commit() -> Value {
    let mut e = full_env(
        json!({"repo": "repoA", "commit": hex('1'), "parents": [hex('2')],
        "parent_count": 102, "parents_cut": true, "author": full_person("a"), "committer": full_person("c"), "message": "msgA\nbodyA",
        "message_cut": true, "diff_against": "parent", "base": hex('2'), "change_count": 107,
        "changes": [
            {"path": "pathA", "status": "modified", "kind": "file", "old_mode": "100644",
             "new_mode": "100755", "old_blob": hex('4'), "new_blob": hex('5'),
             "patch": "@@ -1 +1 @@\n-a\n+b", "cut_lines": 108, "cut_line_bytes": 109, "text_lossy": true},
            {"path": "pathB", "status": "added", "kind": "file", "new_mode": "100644",
             "new_blob": hex('6'), "reason": "binary"}],
        "cursor": "curA"}),
    );
    let o = e.as_object_mut().unwrap();
    o.remove("history");
    o.remove("meta");
    e["order"] = json!("canonical");
    e["skipped"][0]
        .as_object_mut()
        .unwrap()
        .remove("walked_until");
    e
}

/// The canned commit search answer (`/search` with `type:commit`), a later
/// page.
fn full_commit_search() -> Value {
    let mut e = full_env(json!([
        {"repo": "r/a", "commit": hex('2'), "author": full_person("a"),
         "committer": full_person("c"), "subject": "subjA", "subject_cut": true}]));
    e["history"] = json!([{"repo": "r/a", "commits_walked": 104, "commits_in_scope": 105}]);
    e["before"] = json!(106);
    e["cursor"] = json!("curA");
    e
}

const COMMITS_Q: &str = "repo=repoA&path=pathA&cursor=curIn";
const COMMIT_Q: &str = "commit=1111111111111111111111111111111111111111&repo=repoA&patch=true";
const SEARCH_Q: &str = "q=type%3Acommit&cursor=curIn";

fn render_commits_page(kind: Kind, q: &str, v: &Value) -> (u16, String) {
    render_commits(kind, &pairs(q), Outcome::Ok(v), &asset_paths(), None)
}

fn render_search_page(q: &str, o: SearchOutcome<'_>) -> (u16, String) {
    lanternfish_server::web::search::render(
        &lanternfish_server::web::url::SearchParams::from_pairs(&pairs(q)),
        o,
        &asset_paths(),
        Some(("u", "c")),
        true,
    )
}

fn merge_bad(into: &mut Vec<String>, more: Vec<String>) {
    for b in more {
        if !into.contains(&b) {
            into.push(b);
        }
    }
}

/// W2: the honesty rule on `/commits`, `/commit` and commit search (its own
/// page key, `/search type:commit`): every field read is shown, or listed
/// in `NOT_SHOWN`; fields tied to the request have one legal value; a real
/// answer's keys are all in the full answers.
#[test]
fn commit_pages_read_fields_are_shown_or_listed() {
    let budget_parity = |v: &mut Value| v["budget_profile"] = json!("parity");
    let mut bad = Vec::new();

    // /commits.
    let list = full_commits();
    let render_list = |v: &Value| render_commits_page(Kind::List, COMMITS_Q, v);
    let tip = |v: &mut Value| v["results"]["indexed_commit"] = json!(hex('7'));
    let row = |v: &mut Value| v["results"]["commits"][0]["commit"] = json!(hex('8'));
    let parent = |v: &mut Value| v["results"]["commits"][0]["parents"][0] = json!(hex('9'));
    // The mark and the full number come together.
    let whole = |v: &mut Value| {
        let row = v["results"]["commits"][0].as_object_mut().unwrap();
        row.remove("parent_count");
        row.remove("parents_cut");
    };
    let changes: [Change<'_>; 5] = [
        ("budget_profile", &budget_parity),
        ("results.commits[].parents_cut", &whole),
        ("results.indexed_commit", &tip),
        ("results.commits[].commit", &row),
        ("results.commits[].parents[]", &parent),
    ];
    let fixed = [
        "order",
        "meta.merges",
        "results.repo",
        "results.path",
        "results.merges",
    ];
    merge_bad(
        &mut bad,
        unshown_fields(
            "/commits",
            &list,
            &changes,
            &fixed,
            &refusal(&render_list, &list),
            &render_list,
        ),
    );

    // /commit.
    let detail = full_commit();
    let render_detail = |v: &Value| render_commits_page(Kind::Detail, COMMIT_Q, v);
    let base = |v: &mut Value| {
        v["results"]["parents"][0] = json!(hex('7'));
        v["results"]["base"] = json!(hex('7'));
    };
    let old_blob = |v: &mut Value| v["results"]["changes"][0]["old_blob"] = json!(hex('8'));
    let new_blob = |v: &mut Value| v["results"]["changes"][0]["new_blob"] = json!(hex('9'));
    let reason = |v: &mut Value| v["results"]["changes"][1]["reason"] = json!("file_too_large");
    let dwhole = |v: &mut Value| {
        let r = v["results"].as_object_mut().unwrap();
        r.remove("parent_count");
        r.remove("parents_cut");
    };
    let dchanges: [Change<'_>; 7] = [
        ("budget_profile", &budget_parity),
        ("results.parents_cut", &dwhole),
        ("results.parents[]", &base),
        ("results.base", &base),
        ("results.changes[].old_blob", &old_blob),
        ("results.changes[].new_blob", &new_blob),
        ("results.changes[].reason", &reason),
    ];
    let dfixed = [
        "order",
        "results.repo",
        "results.commit",
        "results.diff_against",
    ];
    merge_bad(
        &mut bad,
        unshown_fields(
            "/commit",
            &detail,
            &dchanges,
            &dfixed,
            &refusal(&render_detail, &detail),
            &render_detail,
        ),
    );

    // Commit search.
    let search = full_commit_search();
    let render_search = |v: &Value| render_search_page(SEARCH_Q, SearchOutcome::CommitHistory(v));
    let srow = |v: &mut Value| v["results"][0]["commit"] = json!(hex('8'));
    let srepo = |v: &mut Value| {
        v["results"][0]["repo"] = json!("r/b");
        v["history"][0]["repo"] = json!("r/b");
    };
    // A complete commit search has no cursor or truncation, and covers
    // every commit in scope.
    let scomplete = |v: &mut Value| {
        v["complete"] = json!(true);
        let o = v.as_object_mut().unwrap();
        o.remove("truncation_reason");
        o.remove("cursor");
        v["history"][0]["commits_in_scope"] = json!(104);
    };
    let schanges: [Change<'_>; 5] = [
        ("budget_profile", &budget_parity),
        ("complete", &scomplete),
        ("results[].commit", &srow),
        ("results[].repo", &srepo),
        ("history[].repo", &srepo),
    ];
    let sfixed = ["order", "meta.merges"];
    merge_bad(
        &mut bad,
        unshown_fields(
            "/search type:commit",
            &search,
            &schanges,
            &sfixed,
            &refusal(&render_search, &search),
            &render_search,
        ),
    );
    assert!(bad.is_empty(), "the honesty rule:\n{}", bad.join("\n"));

    // Every key of a real answer is in the full answers, at every level.
    let b = built(Hidden::Base, false);
    let core = history_core_with(&b.snap, true, true, small());
    let call = |t: &str, args: Value| {
        tools::call_as(
            &core,
            &Principal::user("bob"),
            t,
            &args,
            CancelToken::new(),
            true,
        )
        .unwrap()
        .structured
    };
    let first = call("list_commits", json!({"repo": REPO, "path": "src", "k": 2}));
    keys_within(&first, &list, "");
    let c = first["results"]["cursor"].as_str().unwrap().to_string();
    let later = call(
        "list_commits",
        json!({"repo": REPO, "path": "src", "k": 2, "cursor": c}),
    );
    keys_within(&later, &list, "");
    for name in ["root", "c18", "merge", "signed"] {
        let real = call(
            "read_commit",
            json!({"repo": REPO, "commit": b.fx.id(name), "patch": true, "k": 3}),
        );
        keys_within(&real, &detail, "");
    }
    let first = call(
        "search_code",
        json!({"query": "type:commit", "syntax": "zoekt", "k": 2}),
    );
    keys_within(&first, &search, "");
    let c = first["cursor"].as_str().unwrap().to_string();
    let later = call(
        "search_code",
        json!({"query": "type:commit", "syntax": "zoekt", "k": 2, "cursor": c}),
    );
    keys_within(&later, &search, "");
}

/// W2: the `REFUSED` fields of `/commits`, `/commit` and commit search make
/// each page the unreadable-answer page, byte for byte.
#[test]
fn commit_pages_refused_fields_fail_closed() {
    use lanternfish_server::web::view::REFUSED;
    type Render<'a> = Box<dyn Fn(&Value) -> (u16, String) + 'a>;
    let pages: [(&str, Value, Render<'_>); 3] = [
        (
            "/commits",
            full_commits(),
            Box::new(|v: &Value| render_commits_page(Kind::List, COMMITS_Q, v)),
        ),
        (
            "/commit",
            full_commit(),
            Box::new(|v: &Value| render_commits_page(Kind::Detail, COMMIT_Q, v)),
        ),
        (
            "/search type:commit",
            full_commit_search(),
            Box::new(|v: &Value| render_search_page(SEARCH_Q, SearchOutcome::CommitHistory(v))),
        ),
    ];
    for (page, ok, render) in &pages {
        assert_eq!(render(ok).0, 200, "{page}");
        let unreadable = refusal(render.as_ref(), ok);
        let mut n = 0;
        for (_, f, _) in REFUSED.iter().filter(|(p, _, _)| p == page) {
            let mut v = ok.clone();
            let value = match *f {
                "rank" => json!({"profile": "strict", "version": "r2"}),
                "before" => json!(1),
                "history" => json!([{"repo": "r/a", "commits_walked": 1, "commits_in_scope": 2}]),
                "meta" => json!({"merges": "no diff"}),
                "skipped[].walked_until" => json!(1),
                _ => json!("lfc1.x"),
            };
            match f.split_once("[].") {
                Some((list, key)) => v[list][0][key] = value,
                None => v[*f] = value,
            }
            assert_eq!(render(&v), unreadable, "{page} {f}");
            n += 1;
        }
        assert!(n > 0, "{page}: nothing refused");
    }
}

/// W-L1: hostile strings in every free-text field of the commit pages
/// (message, paths, identities, ref, repo, patch, reason) add no markup.
#[test]
fn commit_pages_render_hostile_strings_as_text() {
    let a = asset_paths();
    for (i, x) in HOSTILE.iter().enumerate() {
        let y = HOSTILE[(i + 1) % HOSTILE.len()];
        let q = |rest: &str| format!("repo={}&{rest}", enc(x));
        let row = json!({"commit": hex('2'), "parents": [hex('3')], "author": person(x, y),
            "committer": person(y, x), "subject": x, "subject_cut": true});
        let list = env(
            json!({"repo": x, "ref": format!("refs/heads/{y}"), "path": y,
            "indexed_commit": hex('1'), "merges": "no diff", "commits": [row],
            "before": 3, "cursor": y}),
        );
        let lq = q(&format!(
            "ref={}&author={}&path={}&cursor={}",
            enc(y),
            enc(x),
            enc(y),
            enc(x)
        ));
        let (st, t) = render_commits(
            Kind::List,
            &pairs(&lq),
            Outcome::Ok(&list),
            &a,
            Some((x, y)),
        );
        assert_eq!(st, 200, "{x}\n{t}");
        assert_inert(&t, x);
        let mut detail = env(json!({"repo": x, "commit": hex('1'), "parents": [hex('2')],
            "author": person(x, y), "committer": person(y, x),
            "message": format!("{x}\n{y}\n<script>\n\"x\""), "diff_against": "parent",
            "base": hex('2'), "change_count": 2,
            "changes": [
                {"path": x, "status": y, "kind": x, "old_mode": y, "new_mode": x,
                 "old_blob": hex('4'), "new_blob": hex('5'), "patch": format!("-{x}\n+{y}")},
                {"path": y, "status": x, "kind": y, "new_mode": y, "reason": x}],
            "cursor": y}));
        let o = detail.as_object_mut().unwrap();
        o.remove("history");
        o.remove("meta");
        detail["order"] = json!("canonical");
        detail["skipped"][0]
            .as_object_mut()
            .unwrap()
            .remove("walked_until");
        let dq = q(&format!("commit={}&patch=true&cursor={}", hex('1'), enc(y)));
        let (st, t) = render_commits(
            Kind::Detail,
            &pairs(&dq),
            Outcome::Ok(&detail),
            &a,
            Some((x, y)),
        );
        assert_eq!(st, 200, "{x}\n{t}");
        assert_inert(&t, x);
        assert!(!t.contains("<script>\n"), "{t}");
        let err =
            json!({"error": {"code": "snapshot_expired", "detail": x, "hint": y, "reason": x}});
        for (kind, rq) in [(Kind::List, &lq), (Kind::Detail, &dq)] {
            let (_, t) =
                render_commits(kind, &pairs(rq), Outcome::Err(410, &err), &a, Some((x, y)));
            assert_inert(&t, x);
        }
    }
}

/// W1 (H3 through the UI): the unreachable `forge_target` commit page is the
/// same bytes as a never-existing id's, and the commit list at a ref bob
/// cannot see is the same bytes as at a ref that does not exist, for every
/// hidden variant. Only the caller's own input may differ, and it is
/// replaced before comparing.
#[test]
fn commit_pages_answer_hidden_as_absent() {
    let (_, _, forge) = commit_ids();
    for v in [
        Hidden::None,
        Hidden::Base,
        Hidden::Added,
        Hidden::HiddenHead,
    ] {
        let b = built(v, false);
        let s = serve(
            history_core_with(&b.snap, true, true, small()),
            tokens(),
            Some(PUBLIC),
            |_| {},
        );
        let c = s.sign_in(BOB);
        let get = |u: &str| {
            let r = s.get(u, Some(&c), &[]);
            (r.status, mask_csrf(&r.text()))
        };
        let hidden = get(&format!("/commit?repo={REPO_Q}&commit={forge}"));
        let absent = get(&format!("/commit?repo={REPO_Q}&commit={ABSENT}"));
        assert_eq!(hidden.0, 404, "{v:?}: {}", hidden.1);
        assert_eq!(
            (hidden.0, hidden.1.replace(&forge, ABSENT)),
            absent,
            "{v:?}: forge_target"
        );
        for (shown, nope) in [("hidden", "nope"), ("refs/heads/hidden", "refs/heads/nope")] {
            let hidden = get(&format!("/commits?repo={REPO_Q}&ref={}", q(shown)));
            let absent = get(&format!("/commits?repo={REPO_Q}&ref={}", q(nope)));
            assert_ne!(hidden.0, 200, "{v:?}: {shown}");
            let quoted = |r: &str| format!("&quot;{r}&quot;");
            assert_eq!(
                (hidden.0, hidden.1.replace(&quoted(shown), &quoted(nope))),
                absent,
                "{v:?}: {shown}"
            );
        }
    }
}

/// R89 (design decision on R20 L3): a commit page whose answer is complete
/// but whose patch the tool shortened does not say "Complete": the panel
/// says the patch was shortened and names the file, as the note under the
/// patch does. An unshortened page still says "Complete".
#[test]
fn a_shortened_patch_is_not_complete_on_the_commit_page() {
    let mut v = full_commit();
    v["complete"] = json!(true);
    v["truncation_reason"] = json!(null);
    v["skipped"] = json!([]);
    v["results"]["change_count"] = json!(2);
    let q = format!("repo=repoA&commit={}&patch=true", hex('1'));
    let (st, t) = render_commits_page(Kind::Detail, &q, &v);
    assert_eq!(st, 200, "{t}");
    assert!(!t.contains("<strong>Complete</strong>"), "{t}");
    assert!(
        t.contains("<strong>Incomplete: patch shortened</strong>"),
        "{t}"
    );
    assert!(
        t.contains("<li>pathA: patch shortened (108 lines omitted, 109 lines cut at the line length budget)</li>"),
        "{t}"
    );
    assert!(
        t.contains("Patch shortened: 108 lines omitted, 109 lines cut at the line length budget."),
        "{t}"
    );
    for key in ["cut_lines", "cut_line_bytes"] {
        v["results"]["changes"][0][key] = json!(0);
    }
    let (_, t) = render_commits_page(Kind::Detail, &q, &v);
    assert!(t.contains("<strong>Complete</strong>"), "{t}");
    assert!(!t.contains("shortened"), "{t}");
}

/// The JSON of a page's Tool call block, unescaped.
fn call_block_json(t: &str) -> Option<Value> {
    let i = t.find("<pre class=\"calljson\" id=\"call-json\">")?;
    let rest = &t[i + "<pre class=\"calljson\" id=\"call-json\">".len()..];
    serde_json::from_str(&unescape(&rest[..rest.find("</pre>")?])).ok()
}

/// R89 (U21): `/commit` and `/commits` show the call they sent, exactly
/// the request's arguments with the page size, the cursor left out (as on
/// every page); on an answer, an error, or a page that cannot be shown.
/// A request the page refuses before any call has no block.
#[test]
fn commit_pages_show_the_call_they_sent() {
    let k = lanternfish_server::web::history::HISTORY_K;
    let err = json!({"error": {"code": "unknown_commit", "detail": "d"}});
    let cases = [
        (
            Kind::Detail,
            COMMIT_Q,
            full_commit(),
            json!({"name": "read_commit", "arguments":
                {"k": k, "repo": "repoA", "commit": hex('1'), "patch": true}}),
        ),
        (
            Kind::List,
            COMMITS_Q,
            full_commits(),
            json!({"name": "list_commits", "arguments":
                {"k": k, "repo": "repoA", "path": "pathA"}}),
        ),
    ];
    for (kind, q, ok, want) in cases {
        let mut unreadable = ok.clone();
        unreadable["new_envelope_field"] = json!(1);
        for o in [
            Outcome::Ok(&ok),
            Outcome::Err(404, &err),
            Outcome::Ok(&unreadable),
        ] {
            let (_, t) = render_commits(kind, &pairs(q), o, &asset_paths(), None);
            assert_eq!(t.matches("<details class=\"call\"").count(), 1, "{q}\n{t}");
            assert_eq!(call_block_json(&t).as_ref(), Some(&want), "{q}\n{t}");
        }
    }
    let (st, t) = render_commits(
        Kind::Detail,
        &pairs("repo=repoA&commit=short"),
        Outcome::Asked,
        &asset_paths(),
        None,
    );
    assert_eq!(st, 400);
    assert!(!t.contains("<details class=\"call\""), "{t}");
}

/// A row whose ranges the tool withheld for size says so in words, and an
/// earlier path it cut is marked and links to no comparison: the path
/// names another file, or none.
#[test]
fn what_the_tool_cut_is_said_in_words_and_not_linked() {
    let a = asset_paths();
    let commit = |c: &str| {
        json!({"commit": c, "subject": "s", "author": full_person("a"),
               "committer": full_person("c")})
    };
    let env = full_env;
    let mut row = commit(&hex('1'));
    row["ranges"] = json!(null);
    row["reason"] = json!("budget");
    let v = env(
        json!({"repo": "repoA", "ref": "refs/heads/refA", "path": "pathA",
        "indexed_commit": hex('1'), "start_line": 7, "end_line": 8, "merges": "no diff",
        "commits": [row]}),
    );
    let p = HistoryParams {
        repo: Some("repoA".into()),
        path: Some("pathA".into()),
        lines: Some("7-8".into()),
        ..Default::default()
    };
    let (st, t) = render_history(&p, Outcome::Ok(&v), &a, None);
    assert_eq!(st, 200, "{t}");
    assert!(
        t.contains("not shown: more line ranges than one answer holds"),
        "{t}"
    );

    let blame = |cut: bool, altered: bool| {
        let (new, old) = (hex('1'), hex('2'));
        let mut c = commit(&new);
        c.as_object_mut().unwrap().remove("commit");
        c["boundary"] = json!(false);
        c["previous"] = json!({"commit": old, "path": "older"});
        let mut l = json!({"line": 1, "commit": new, "orig_line": 1, "orig_path": "old",
                           "text": "t"});
        if cut {
            l["orig_path_cut"] = json!(true);
            c["previous"]["path_cut"] = json!(true);
        }
        if altered {
            l["orig_path_lossy"] = json!(true);
            c["previous"]["path_lossy"] = json!(true);
        }
        let v = env(
            json!({"repo": "repoA", "ref": "refs/heads/refA", "path": "pathA",
            "indexed_commit": new, "total_lines": 1, "start_line": 1, "end_line": 1,
            "lines": [l], "commits": {new.clone(): c}}),
        );
        let p = BlameParams {
            repo: Some("repoA".into()),
            path: Some("pathA".into()),
            ..Default::default()
        };
        let (st, t) = render_blame(&p, Outcome::Ok(&v), 500, &a, None);
        assert_eq!(st, 200, "{t}");
        t
    };
    // A path that is cut, altered or both is marked for each, and names no
    // file: no link.
    for (cut, altered) in [(false, false), (true, false), (false, true), (true, true)] {
        let t = blame(cut, altered);
        assert_eq!(t.contains(">Compare</a>"), !cut && !altered, "{t}");
        assert_eq!(t.contains("(path cut)"), cut, "{t}");
        assert_eq!(t.contains("path not valid UTF-8"), altered, "{t}");
        // The title of the line's first cell, too.
        let at = t.find("title=\"line 1 in ").unwrap() + 7;
        let title = &t[at..at + t[at..].find('"').unwrap()];
        assert!(title.contains(" at old"), "{title}");
        assert_eq!(title.contains("(path cut)"), cut, "{title}");
        assert_eq!(title.contains("not valid UTF-8"), altered, "{title}");
    }
}
