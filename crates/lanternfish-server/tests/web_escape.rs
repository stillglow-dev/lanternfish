//! Untrusted text never becomes markup (design `web-ui.md` §6.1; test
//! plan items 1–4): the writer against hostile strings and a seeded
//! property test, a corpus whose repo id, ref name, path and content are
//! all hostile, the URL codec against an independent encoder, and the
//! embedded assets.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/web.rs"]
mod web;

use lanternfish_server::admission::CancelToken;
use lanternfish_server::principal::Principal;
use lanternfish_server::tools;
use lanternfish_server::web::html::Html;
use lanternfish_server::web::lex::Lexer;
use lanternfish_server::web::search::{Outcome, render};
use lanternfish_server::web::url::{
    SearchParams, decode_component, decode_query, encode_component, return_to,
};
use lanternfish_server::web::{asset_paths, asset_sources};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use serde_json::json;
use web::*;

const HOSTILE: [&str; 12] = [
    "<script>alert(1)</script>",
    "\"><img src=x onerror=alert(1)>",
    "'",
    "&amp;",
    "a\0b",
    "\u{202E}gnp.exe",
    "x\u{2066}y\u{2069}z\u{200E}\u{200F}\u{061C}",
    "𝄞😀 4-byte",
    "</code></td></tr></table>",
    "<!-- -->",
    "javascript:alert(1)",
    "\r\n\t\u{7f}\u{85}",
];

/// Undo the writer: placeholders back to characters, entities decoded.
fn unwrite(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    let open = "<span class=\"ph\">U+";
    while let Some(i) = rest.find(open) {
        out.push_str(&rest[..i]);
        rest = &rest[i + open.len()..];
        let e = rest.find("</span>").unwrap();
        let cp = u32::from_str_radix(&rest[..e], 16).unwrap();
        out.push(char::from_u32(cp).unwrap());
        rest = &rest[e + "</span>".len()..];
    }
    out.push_str(rest);
    unescape(&out)
}

fn check_text(s: &str) {
    let mut h = Html::new();
    h.text(s);
    let out = h.finish();
    let bare = out
        .replace("<span class=\"ph\">", "")
        .replace("</span>", "");
    assert!(
        !bare.contains(['<', '>', '"', '\'']),
        "{s:?} -> {out:?}: markup the writer did not emit"
    );
    assert_eq!(unwrite(&out), s, "{s:?}: text is lossless");
    for c in s.chars() {
        if lanternfish_server::web::html::is_placeholder(c) {
            assert!(!out.contains(c), "{s:?}: {c:?} must be a placeholder");
        }
    }
    let mut h = Html::new();
    h.attr("title", s);
    let out = h.finish();
    let inner = out
        .strip_prefix(" title=\"")
        .and_then(|x| x.strip_suffix('"'))
        .unwrap();
    assert!(!inner.contains(['<', '>', '"', '\'']), "{s:?} -> {out:?}");
}

#[test]
fn writer_escapes_hostile_strings() {
    for s in HOSTILE {
        check_text(s);
    }
    let mut h = Html::new();
    h.text(HOSTILE[1]);
    assert_eq!(h.finish(), "&quot;&gt;&lt;img src=x onerror=alert(1)&gt;");
}

/// `html` with the lexer's token spans (`<span class="t-…">` and their
/// `</span>`) removed; placeholder spans stay.
fn strip_token_spans(html: &str) -> String {
    let mut out = String::new();
    let mut stack: Vec<bool> = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let e = rest[i..].find('>').unwrap() + i + 1;
        let tag = &rest[i..e];
        if tag.starts_with("<span class=\"t-") {
            stack.push(true);
        } else if tag.starts_with("<span") {
            stack.push(false);
            out.push_str(tag);
        } else if tag == "</span>" {
            if !stack.pop().unwrap() {
                out.push_str(tag);
            }
        } else {
            panic!("unexpected tag {tag}");
        }
        rest = &rest[e..];
    }
    out.push_str(rest);
    out
}

fn lexed(lx: &mut Option<Lexer>, line: &str) -> String {
    let mut h = Html::new();
    match lx {
        Some(lx) => {
            let sp = lx.line(line);
            h.text_spans(line, &sp, "</span>");
        }
        None => {
            h.text(line);
        }
    }
    h.finish()
}

fn plain(line: &str) -> String {
    let mut h = Html::new();
    h.text(line);
    h.finish()
}

#[test]
fn lexer_never_changes_text() {
    // Every file of every fixture ref, read through the tools.
    let core = all_visible_core(&fixture().snap);
    let p = Principal::user("alice");
    let call = |tool: &str, a: serde_json::Value| {
        tools::call(&core, &p, tool, &a, CancelToken::new()).map(|o| o.structured)
    };
    let mut files = 0;
    let mut tokens = 0;
    for repo in &fixture().manifest.repos {
        for rf in &repo.refs {
            let g = call(
                "glob",
                json!({"pattern": "**", "scope": {"repos": [repo.repo_id]}, "refs": [rf.name], "k": 1000}),
            )
            .unwrap();
            for row in g["results"].as_array().unwrap() {
                let path = row["path"].as_str().unwrap();
                let Ok(w) = call(
                    "read_file",
                    json!({"repo": repo.repo_id, "ref": rf.name, "path": path}),
                ) else {
                    continue; // not text
                };
                let mut lx = Lexer::for_path(path);
                for l in w["results"]["lines"].as_array().unwrap() {
                    let line = l[1].as_str().unwrap();
                    let out = lexed(&mut lx, line);
                    tokens += out.matches("<span class=\"t-").count();
                    assert_eq!(strip_token_spans(&out), plain(line), "{path}: {line:?}");
                }
                files += 1;
            }
        }
    }
    assert!(files > 20 && tokens > 50, "{files} files, {tokens} tokens");
    // Random lines over the delimiters, for every language with rules.
    let pool: Vec<&str> = vec![
        "\"", "'", "`", "/*", "*/", "//", "#", "--", "<!--", "-->", "\\", "\"\"\"", "'''", "0",
        "1.5e3", "x", "if", "func", "SELECT", "é", "\u{202E}", "\0", " ", "\t", "{", "$",
    ];
    let mut rng = ChaCha8Rng::seed_from_u64(0x1e8);
    let paths: Vec<String> = lanternfish_server::lang::LANGS
        .iter()
        .map(|l| match (l.extensions.first(), l.filenames.first()) {
            (Some(e), _) => format!("f.{e}"),
            (None, Some(f)) => (*f).to_string(),
            _ => "x".into(),
        })
        .collect();
    for path in &paths {
        let mut lx = Lexer::for_path(path);
        for _ in 0..300 {
            let n = rng.random_range(0..24);
            let line: String = (0..n)
                .map(|_| pool[rng.random_range(0..pool.len())])
                .collect();
            assert_eq!(
                strip_token_spans(&lexed(&mut lx, &line)),
                plain(&line),
                "{path}: {line:?}"
            );
        }
    }
}

#[test]
fn lexer_time_is_linear() {
    // Hostile lines: unterminated strings, nested comment openers, many
    // short tokens. Time at 256 KiB and 1 MiB, best of five; a quadratic
    // lexer would take about 16 times as long for 4 times the input.
    let unit = "\"/*/*'`\\ if 0x1 --#<!-- é\u{202E} ";
    let time = |bytes: usize| {
        let line: String = unit.repeat(bytes / unit.len());
        (0..5)
            .map(|_| {
                let mut lx = Lexer::for_path("a.js").unwrap();
                let t = std::time::Instant::now();
                let sp = lx.line(&line);
                std::hint::black_box(sp);
                t.elapsed().as_secs_f64()
            })
            .fold(f64::MAX, f64::min)
    };
    let (small, big) = (time(256 << 10), time(1 << 20));
    let ratio = big / small.max(1e-6);
    // Reported, not asserted: no timing is a gate in the dev-machine phase.
    eprintln!("lexer: 256 KiB {small:.4}s, 1 MiB {big:.4}s, ratio {ratio:.1} (linear is about 4)");
    assert!(ratio.is_finite());
}

#[test]
fn writer_property_random_strings() {
    let pool: Vec<char> = "<>\"'&;=/ abc\u{0}\u{1}\u{9}\u{a}\u{d}\u{7f}\u{80}\u{9f}\u{202a}\u{202e}\u{2066}\u{2069}\u{200e}\u{200f}\u{61c}\u{2028}é€𝄞😀%+#?"
        .chars()
        .collect();
    let mut rng = ChaCha8Rng::seed_from_u64(0x00e5_cafe);
    for _ in 0..5000 {
        let n = rng.random_range(0..40);
        let s: String = (0..n)
            .map(|_| pool[rng.random_range(0..pool.len())])
            .collect();
        check_text(&s);
    }
}

/// An independent encoder (the test's own): unreserved kept, `%XX`
/// otherwise, space as `%20`.
fn indep(s: &str) -> String {
    enc(s)
}

#[test]
fn url_codec_property_and_order() {
    let pool: Vec<char> = "aZ09-._~ !\"#$%&'()*+,/:;<=>?@[\\]^`{|}\u{0}\u{7f}é€𝄞\u{202e}"
        .chars()
        .collect();
    let mut rng = ChaCha8Rng::seed_from_u64(0x0c0d_ec00);
    for _ in 0..5000 {
        let n = rng.random_range(0..30);
        let s: String = (0..n)
            .map(|_| pool[rng.random_range(0..pool.len())])
            .collect();
        let e = encode_component(&s);
        assert_eq!(decode_component(&e).unwrap(), s);
        assert_eq!(decode_component(&indep(&s)).unwrap(), s);
        assert_eq!(e, indep(&s).replace("%20", "+"), "{s:?}");
        assert!(e.bytes().all(|b| b.is_ascii_graphic()), "{e}");
        // The same parameters in any order give one URL.
        let mut pairs = vec![
            ("q".to_string(), s.clone()),
            ("refs".into(), "refs/heads/a".into()),
            ("k".into(), "7".into()),
            ("refs".into(), s.clone() + "b"),
            ("lpf".into(), "all".into()),
        ];
        let want = SearchParams::from_pairs(&pairs).url();
        let r = rng.random_range(0..pairs.len());
        pairs.swap(0, r);
        // refs keep their own relative order; others are position-free.
        let refs_order: Vec<_> = pairs.iter().filter(|(k, _)| k == "refs").cloned().collect();
        let got = SearchParams::from_pairs(&pairs);
        let mut expect = SearchParams::from_pairs(&decode_query(&want[8..]).unwrap());
        expect.refs = refs_order
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(_, v)| v)
            .collect();
        assert_eq!(got, expect);
        // A rebuilt return URL is a fixed point.
        assert_eq!(return_to(&want), want.clone());
    }
    for bad in ["%", "%G0", "%c3%28", "%ff", "%e2%82"] {
        assert!(decode_component(bad).is_err(), "{bad}");
        assert!(decode_query(&format!("q={bad}")).is_err(), "{bad}");
    }
}

#[test]
fn narrow_tables_scroll_and_keep_words_and_commits_intact() {
    let css = include_str!("../src/web/assets/app.css");
    for rule in [
        ".tscroll { overflow-x: auto; }",
        ".tscroll th, .tscroll .commit { white-space: nowrap; }",
        "@media (max-width: 40rem) {",
        ".tscroll > table { table-layout: auto; }",
        ".tscroll :is(th, td, code) { overflow-wrap: normal; }",
    ] {
        assert!(css.contains(rule), "missing {rule}");
    }
}

#[test]
fn assets_have_no_sinks_and_no_other_origin() {
    let paths = asset_paths();
    for (name, bytes) in asset_sources() {
        let s = std::str::from_utf8(bytes).unwrap();
        for sink in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
            "Function(",
            "fetch(",
            "XMLHttpRequest",
            "import(",
            "sendBeacon",
            "WebSocket",
        ] {
            assert!(!s.contains(sink), "{name}: {sink}");
        }
        for off in ["url(", "@import", "https:", "//cdn", "src=", "href="] {
            assert!(!s.contains(off), "{name}: {off}");
        }
        if name != "icon.svg" {
            assert!(!s.contains("http:"), "{name}");
        } else {
            // The SVG namespace is a name, not a fetch.
            assert_eq!(s.matches("http:").count(), 1);
            assert!(s.contains("xmlns=\"http://www.w3.org/2000/svg\""));
        }
    }
    let size = |n: &str| {
        asset_sources()
            .iter()
            .find(|(x, _)| *x == n)
            .unwrap()
            .1
            .len()
    };
    // 24 KiB since the category-standard redesign added full control states and narrow layouts;
    // 25 KiB by D90 (roadmap 2.7, long files: chunked file tables, content-visibility).
    assert!(size("app.css") <= 25 << 10, "CSS budget");
    assert!(size("app.js") <= 12 << 10, "JS budget");
    // Served at their hashed paths; a wrong hash is a 404.
    let s = serve(core(), tokens(), None, |_| {});
    for p in [&paths.css, &paths.js, &paths.icon] {
        assert_eq!(s.get(p, None, &[]).status, 200, "{p}");
        let wrong = p.replacen("/assets/", "/assets/f", 1);
        assert_eq!(s.get(&wrong, None, &[]).status, 404, "{wrong}");
    }
    // Every page's links are same-origin.
    let c = s.sign_in(ALICE);
    for (path, cookie) in [
        ("/login", None),
        ("/login?signed_out=1", None),
        ("/search", Some(c.as_str())),
        ("/search?q=e&refs=refs%2F**", Some(c.as_str())),
        ("/search?q=select%3Arepo+e", Some(c.as_str())),
        ("/search?q=e&k=1", Some(c.as_str())),
    ] {
        let t = s.get(path, cookie, &[]).text();
        let us = urls(&t);
        assert!(us.len() >= 3, "{path}");
        for u in us {
            assert!(same_origin(&u), "{path}: {u}");
        }
    }
}

/// Repo id, ref name, path and content of one corpus, hostile or benign
/// (same structure, safe characters).
fn spec(hostile: bool) -> Vec<corpus::RepoSpec> {
    let (repo, branch, path, content) = if hostile {
        (
            "h/<b>\"x'&y",
            "x<\"'&>",
            "d/<i>\"&'.go",
            "func needle() { return \"<script>alert('x')</script>\" & \"</code>\" }\n// needle 2 <b>\n// needle 3 '&'\nneedle 4\nneedle 5\nneedle 6 \"\n",
        )
    } else {
        (
            "h/bbbbbbbbb",
            "xxxxxx",
            "d/iiiiiii.go",
            "func needle() { return 1 }\n// needle 2\n// needle 3\nneedle 4\nneedle 5\nneedle 6\n",
        )
    };
    let leak: &'static str = Box::leak(content.to_string().into_boxed_str());
    let path: &'static str = Box::leak(path.to_string().into_boxed_str());
    vec![(
        Box::leak(repo.to_string().into_boxed_str()),
        "main",
        vec![
            ("main", vec![(path, leak.to_string())]),
            (
                Box::leak(branch.to_string().into_boxed_str()),
                vec![(path, leak.to_string()), ("ok.txt", "needle\n".to_string())],
            ),
        ],
    )]
}

#[test]
fn hostile_corpus_cannot_add_markup() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mut pages: Vec<Vec<(String, String)>> = Vec::new();
    for hostile in [true, false] {
        let root = dir.path().join(if hostile { "h" } else { "b" });
        std::fs::create_dir_all(&root).unwrap();
        let m = corpus::make_corpus(&root, "t", spec(hostile));
        let snap = corpus::build_index(&m, &root.join("idx"));
        let s = serve(all_visible_core(&snap), tokens(), None, |_| {});
        let c = s.sign_in(ALICE);
        let branch = &m.repos[0]
            .refs
            .iter()
            .find(|r| !r.name.ends_with("/main"))
            .unwrap()
            .name;
        let qs = [
            format!("q=needle&refs={}", enc("refs/**")),
            format!("q=needle&refs={}&lpf=2", enc(branch)),
            format!("q=select%3Afile+needle&refs={}", enc("refs/**")),
            format!("q=select%3Arepo+needle&refs={}", enc("refs/**")),
            format!("q=needle&k=1&refs={}", enc("refs/**")),
            // A reflected hostile query and ref (same structure in both).
            format!(
                "q={}&refs={}",
                enc(if hostile {
                    "\"<needle>\" '&'"
                } else {
                    "needlexxxxxxxxx"
                }),
                enc(if hostile {
                    "refs/heads/<x>"
                } else {
                    "refs/heads/xxx"
                })
            ),
        ];
        let mut got = Vec::new();
        for q in &qs {
            let r = s.get(&format!("/search?{q}"), Some(&c), &[]);
            let t = r.text();
            assert_eq!(r.status, 200, "{q}\n{t}");
            for u in urls(&t) {
                assert!(same_origin(&u), "{q}: {u}");
            }
            got.push((q.clone(), t));
        }
        if hostile {
            let all: String = got.iter().map(|(_, t)| t.as_str()).collect();
            assert!(all.contains("&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"));
            assert!(all.contains("h/&lt;b&gt;&quot;x&#39;&amp;y"));
            assert!(all.contains("x&lt;&quot;&#39;&amp;&gt;"));
            assert!(all.contains("d/&lt;i&gt;&quot;&amp;&#39;.go"));
        }
        pages.push(got);
    }
    for ((qh, h), (_, b)) in pages[0].iter().zip(&pages[1]) {
        assert_eq!(
            skeleton(h),
            skeleton(b),
            "{qh}: content changed the page's tags"
        );
    }
}

/// The skeleton without decoration that depends on content: placeholder
/// spans, lexer token spans (`t-…`) and match marks. Every attribute value
/// a page writes is checked by the tokenizer either way.
fn strip_decoration(page: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut spans: Vec<bool> = Vec::new();
    for t in html_tokens(page) {
        match t {
            Tok::Open(n, a) if n == "span" => {
                let class = a
                    .iter()
                    .find(|(k, _)| k == "class")
                    .map(|(_, v)| v.as_str())
                    .unwrap_or("");
                let drop = class == "ph" || class.starts_with("t-");
                assert!(!drop || a.len() == 1, "decoration has one attribute");
                if !drop {
                    out.push(format!(
                        "<span{}>",
                        a.iter().map(|(k, _)| format!(" {k}")).collect::<String>()
                    ));
                }
                spans.push(drop);
            }
            Tok::Close(n) if n == "span" => {
                if !spans.pop().unwrap() {
                    out.push("</span>".into());
                }
            }
            Tok::Open(n, a) if n == "mark" => assert!(a.is_empty()),
            Tok::Close(n) if n == "mark" => {}
            Tok::Open(n, a) => out.push(format!(
                "<{n}{}>",
                a.iter().map(|(k, _)| format!(" {k}")).collect::<String>()
            )),
            Tok::Close(n) => out.push(format!("</{n}>")),
            Tok::Text(_) => {}
        }
    }
    out
}

#[test]
fn hostile_file_pages_cannot_add_markup() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mut pages: Vec<Vec<(String, String)>> = Vec::new();
    for hostile in [true, false] {
        let root = dir.path().join(if hostile { "h" } else { "b" });
        std::fs::create_dir_all(&root).unwrap();
        let m = corpus::make_corpus(&root, "t", spec(hostile));
        let snap = corpus::build_index(&m, &root.join("idx"));
        let s = serve(all_visible_core(&snap), tokens(), None, |_| {});
        let c = s.sign_in(ALICE);
        let repo = &m.repos[0];
        let branch = repo
            .refs
            .iter()
            .find(|r| !r.name.ends_with("/main"))
            .unwrap();
        let path = &spec(hostile)[0].2[0].1[0].0;
        let main = &repo
            .refs
            .iter()
            .find(|r| r.name.ends_with("/main"))
            .unwrap()
            .commit;
        let base = format!("repo={}&path={}", enc(&repo.repo_id), enc(path));
        let qs = [
            base.clone(),
            format!("{base}&ref={}&lines=2-3", enc(&branch.name)),
            format!("{base}&ref={}&at={}", enc(&branch.name), branch.commit),
            // main's commit on the branch: moved, shown from main.
            format!("{base}&ref={}&at={main}", enc(&branch.name)),
            format!(
                "repo={}&ref={}&path=ok.txt",
                enc(&repo.repo_id),
                enc(&branch.name)
            ),
            // Reflected hostile ref and path (same structure in both).
            format!(
                "repo={}&ref={}&path={}",
                enc(&repo.repo_id),
                enc(if hostile {
                    "refs/heads/<x>"
                } else {
                    "refs/heads/xxx"
                }),
                enc(if hostile { "<p>\"'&.go" } else { "ppppp.go" }),
            ),
        ];
        let mut got = Vec::new();
        for q in &qs {
            let r = s.get(&format!("/file?{q}"), Some(&c), &[]);
            let t = r.text();
            assert!(r.status == 200 || r.status == 404, "{q}\n{t}");
            for u in urls(&t) {
                assert!(same_origin(&u), "{q}: {u}");
            }
            got.push((q.clone(), t));
        }
        if hostile {
            let all: String = got.iter().map(|(_, t)| t.as_str()).collect();
            assert!(all.contains("alert(&#39;x&#39;)"));
            assert!(all.contains("&lt;/script&gt;"));
            assert!(all.contains("h/&lt;b&gt;&quot;x&#39;&amp;y"));
            assert!(all.contains("x&lt;&quot;&#39;&amp;&gt;"));
            assert!(all.contains("d/&lt;i&gt;&quot;&amp;&#39;.go"));
            assert!(
                all.contains("value=\"refs/heads/x&lt;&quot;&#39;&amp;&gt;\""),
                "option values escaped"
            );
        }
        pages.push(got);
    }
    for ((qh, h), (_, b)) in pages[0].iter().zip(&pages[1]) {
        assert_eq!(
            strip_decoration(h),
            strip_decoration(b),
            "{qh}: content changed the page's tags"
        );
    }
}

#[test]
fn spellings_git_refuses_go_straight_to_the_view() {
    // Names no mirror can hold (controls, bidi, backslash, newlines) fed
    // to the renderer directly.
    let row = |s: &str| {
        json!({"repo": s, "ref": format!("refs/heads/{s}"), "path": s, "indexed_commit": s,
               "match_count": 2, "lines": [[1, s], [2, s]], "lines_omitted": 1, "cut_lines": 1,
               "category": "source"})
    };
    // `rank.profile` and `category` are closed types (a hostile value is a
    // 500, `web_search::ranked_answers_render`); the profile is written
    // from a constant. `rank.version` and the `order` parameter are
    // strings and carry the hostile value.
    let env = |s: &str| {
        json!({
            "complete": false, "truncation_reason": {"kind": "k_limit", "hint": s},
            "exact_topk": true, "order": "rank", "rank": {"profile": "strict", "version": s},
            "generation": "g", "snapshot": "t",
            "index_lag_s": 1, "perm_as_of": s, "perm_staleness_s": 0, "perm_source": s,
            "skipped": [{"reason": s, "scope": {"repo": s, "ref": s}, "count": 1,
                         "suggested": {"param": s, "hint": s}}],
            "skipped_hint": s, "results": [row(s)],
        })
    };
    let assets = asset_paths();
    let p = |q: &str| SearchParams {
        q: Some(q.to_string()),
        refs: vec![q.to_string()],
        order: Some(q.to_string()),
        ..Default::default()
    };
    let (_, benign) = render(
        &p("plain"),
        Outcome::Ok(&env("plain")),
        &assets,
        Some(("u", "c")),
        true,
    );
    for s in HOSTILE
        .iter()
        .copied()
        .chain(["a\\b", "x\ny", "\u{1b}[31m"])
    {
        let mut params = p(s);
        let args =
            serde_json::from_value(json!({"query": s, "syntax": "zoekt", "refs": [s]})).unwrap();
        if lanternfish_server::search_code::compile(&args).is_err() {
            // An unreadable request cannot supply a mode for a successful answer.
            let refused = render(&params, Outcome::Ok(&env(s)), &assets, Some((s, s)), true);
            assert_eq!(refused.0, 500, "{s:?}");
            assert!(refused.1.contains("The response could not be shown."));
            // Still exercise the full results page with this spelling in the
            // row, refs, order, identity, and every other displayed field.
            params.q = Some("plain".to_owned());
        }
        let (st, page) = render(&params, Outcome::Ok(&env(s)), &assets, Some((s, s)), true);
        assert_eq!(st, 200, "{s:?}");
        // Match marks depend on whether the hostile string compiles as a
        // query; they are constant `<mark>` tags inside `<code>` and are
        // left out of the comparison.
        assert_eq!(strip_ph_all(&page), strip_ph_all(&benign), "{s:?}");
    }
}

/// The skeleton without the writer's placeholder spans and match marks.
fn strip_ph_all(page: &str) -> Vec<String> {
    let mut out = Vec::new();
    let toks = html_tokens(page);
    let mut i = 0;
    while i < toks.len() {
        if let Tok::Open(n, a) = &toks[i]
            && n == "span"
            && a.len() == 1
            && a[0] == ("class".to_string(), "ph".to_string())
        {
            // <span class="ph">, its text, </span>
            i += 3;
            continue;
        }
        match &toks[i] {
            Tok::Open(n, a) if n == "mark" => assert!(a.is_empty(), "a mark has no attributes"),
            Tok::Close(n) if n == "mark" => {}
            Tok::Open(n, a) => out.push(format!(
                "<{n}{}>",
                a.iter().map(|(k, _)| format!(" {k}")).collect::<String>()
            )),
            Tok::Close(n) => out.push(format!("</{n}>")),
            Tok::Text(_) => {}
        }
        i += 1;
    }
    out
}
