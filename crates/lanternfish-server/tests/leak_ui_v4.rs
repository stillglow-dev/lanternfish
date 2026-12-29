//! A-versus-R page differential for the web UI v4 pages (design
//! `web-ui.md` §17.7, §17.8): `/find`, `/explain`, and the pages v4 links
//! from (`/search`'s "How was this read?", the "Find a file" links on
//! `/tree` and `/file`).
//!
//! The method of `leak_nav.rs`'s UI cases: the target's pages on **A**
//! (the full index, `RefSetVisibility`) must equal the same pages on **R**
//! (an index of the target's visible `(repo, ref)` pairs only, everything
//! visible): the same status, `Location`, body after the CSRF mask, and the
//! same tool calls in the same order (the query log); and the decoded page
//! text may hold no string only hidden content holds, unless the request
//! held it.
//!
//! - **Corpus:** a hidden branch of a visible repo with a path only it
//!   holds; a hidden repo; a blob shared by a visible path and hidden paths
//!   (another branch, another repo); a visible repo id and a visible path
//!   holding U+202E.
//! - **Battery:** `/find` in the name and glob forms over hidden-only,
//!   shared and visible names, scoped to visible, hidden and nonexistent
//!   repos and refs, `k=1` (`k_limit`), a refused glob with a suggestion
//!   and `ref=@`; `/explain` over the same strings, `refs=refs/**`,
//!   `select:repo`, a scoped search of a hidden repo, a refused query and a
//!   refused ref; and the linking pages.
//! - **Under:** two budget configurations (one small enough to cut `glob`
//!   at `cap`), each with a private-only publish live on A from a third to
//!   five sixths of the pass, while someone who reads everything warms A
//!   before each page.
//!
//! **Not covered here** (recorded in `docs/status/web-ui-v4.md`): a
//! non-UTF-8 path on a hidden ref (the shared corpus builder takes `&str`
//! paths; `glob`'s own non-UTF-8 skip is covered by `leak.rs`), and the
//! D37 states of `leak_synced.rs`.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/web.rs"]
mod web;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use corpus::{RepoSpec, make_corpus};
use lanternfish_core::Manifest;
use lanternfish_server::admission::Budgets;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::snapshot::{IndexSnapshot, SnapshotSource, StaticSource, SwappableSource};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility};
use serde_json::Value;

const TARGET: &str = "target";

const SHARED: &str = "SharedBlobLine common to visible and hidden paths\n";
const VISIBLE_GO: &str = "package v\n\nfunc VisibleFn() int { return 1 }\n";
const HIDDEN_GO: &str = "package hid\n\nfunc HiddenOnlyZq() string { return \"secret\" }\n";
const NEXT_GO: &str = "package hid\n\nfunc HiddenOnlyZq() string { return \"NextOnlyZr\" }\n";

fn specs() -> Vec<RepoSpec> {
    vec![
        (
            "h/acme/api",
            "main",
            vec![
                (
                    "main",
                    vec![
                        ("src/visible.go", VISIBLE_GO.into()),
                        ("shared/common.txt", SHARED.into()),
                        ("docs/readme.md", "Visible docs mention VisibleFn.\n".into()),
                        ("a\u{202E}b.txt", "a path with a bidi control\n".into()),
                    ],
                ),
                (
                    "secret",
                    vec![
                        ("src/visible.go", VISIBLE_GO.into()),
                        ("hid/secret_only.go", HIDDEN_GO.into()),
                        ("shared/common.txt", SHARED.into()),
                    ],
                ),
                (
                    "secret-next",
                    vec![
                        ("src/visible.go", VISIBLE_GO.into()),
                        ("hid/secret_only.go", NEXT_GO.into()),
                        ("hid/next_only.go", "package hid // NextOnlyZr\n".into()),
                        ("shared/common.txt", SHARED.into()),
                    ],
                ),
            ],
        ),
        (
            "h/acme/vault",
            "main",
            vec![(
                "main",
                vec![
                    ("vault/keys.go", "package vault // VaultOnlyZq\n".into()),
                    ("copy/common.txt", SHARED.into()),
                ],
            )],
        ),
        (
            "h/acme/lib",
            "main",
            vec![("main", vec![("lib/lib.rs", "pub fn lib_fn() {}\n".into())])],
        ),
        (
            "h/acme/r\u{202E}tl",
            "main",
            vec![("main", vec![("x.txt", "SharedBlobLine elsewhere\n".into())])],
        ),
    ]
}

fn target_sees(repo: &str, rf: &str) -> bool {
    rf == "refs/heads/main" && repo != "h/acme/vault"
}

const TARGET_RULES: &[&str] = &[
    "h/acme/api@refs/heads/main",
    "h/acme/lib@refs/heads/main",
    "h/acme/r\u{202E}tl@refs/heads/main",
];

/// Strings only hidden content holds.
const TAINT: &[&str] = &[
    "HiddenOnlyZq",
    "NextOnlyZr",
    "VaultOnlyZq",
    "h/acme/vault",
    "refs/heads/secret",
    "hid/secret_only.go",
    "hid/next_only.go",
    "vault/keys.go",
    "copy/common.txt",
];

struct Fx {
    _dir: tempfile::TempDir,
    root: PathBuf,
    full: Manifest,
    private: Manifest,
    visible: Manifest,
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = crate::web::dirs::static_tempdir();
        let all = crate::web::cached::manifest("mirrors", |d| make_corpus(d, "uiv4leak", specs()));
        let mut full = all.clone();
        for repo in &mut full.repos {
            repo.refs.retain(|x| x.name != "refs/heads/secret-next");
        }
        let next = all
            .repo("h/acme/api")
            .unwrap()
            .refs
            .iter()
            .find(|r| r.name == "refs/heads/secret-next")
            .unwrap()
            .clone();
        let mut private = full.clone();
        for repo in &mut private.repos {
            for r in &mut repo.refs {
                if repo.repo_id == "h/acme/api" && r.name == "refs/heads/secret" {
                    r.commit = next.commit.clone();
                    r.root_tree = next.root_tree.clone();
                }
            }
        }
        private.validate().unwrap();
        let visible = corpus::restrict(&full, target_sees);
        Fx {
            root: dir.path().to_path_buf(),
            _dir: dir,
            full,
            private,
            visible,
        }
    })
}

fn fresh(name: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = fx().root.join(format!("{name}-{n}"));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn snapshot(m: &Manifest, name: &str) -> Arc<dyn IndexSnapshot> {
    corpus::build_index(m, &fresh(name))
}

fn core_on(src: Arc<dyn SnapshotSource>, a_side: bool, budgets: Budgets) -> Core {
    let now = ManualClock::fixed().now();
    let vis: Arc<dyn lanternfish_server::visibility::Visibility> = if a_side {
        let alice: &[&str] = &["h/acme/*"];
        Arc::new(
            RefSetVisibility::from_rules([(TARGET, TARGET_RULES), ("alice", alice)], now).unwrap(),
        )
    } else {
        Arc::new(AllVisible::new(now))
    };
    Core::with_config(
        src,
        vis,
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            budgets,
            ..Default::default()
        },
    )
}

fn budget_configs() -> [Budgets; 2] {
    [
        Budgets::default(),
        // Small enough that `glob` over every visible path stops at `cap`.
        Budgets {
            response_bytes: 600,
            ..Budgets::default()
        },
    ]
}

fn pages() -> Vec<String> {
    let e = web::enc;
    let mut out = Vec::new();
    for q in [
        "visible",
        "secret_only",
        "next_only",
        "common",
        "keys",
        "a\u{202E}b",
        "**",
        "**/*.go",
        "hid/**",
        "zzNoSuchName",
    ] {
        for scope in [
            "",
            "&repo=h%2Facme%2Fapi",
            "&repo=h%2Facme%2Fvault",
            "&repo=h%2Facme%2Fnothere",
            "&repo=h%2Facme%2Fapi&ref=secret",
            "&repo=h%2Facme%2Fapi&ref=nothere",
            "&ref=secret",
            "&ref=main",
            "&k=1",
            "&ref=%40",
        ] {
            out.push(format!("/find?q={}{scope}", e(q)));
        }
    }
    out.push("/find".into());
    out.push("/find?repo=h%2Facme%2Fvault".into());
    out.push("/find?q=%2Fhid%2F*.go".into());
    out.push("/find?q=%2Fhid%2F*.go&repo=h%2Facme%2Fvault".into());
    for q in [
        "VisibleFn",
        "HiddenOnlyZq",
        "NextOnlyZr",
        "SharedBlobLine",
        "VaultOnlyZq",
        "SharedBlobLine select:repo",
        "SharedBlobLine select:file",
        "\"unclosed",
    ] {
        for scope in [
            "",
            "&refs=refs%2F**",
            "&refs=secret",
            "&refs=nothere",
            "&refs=%40",
            "&repo=h%2Facme%2Fvault",
            "&repo=h%2Facme%2Fapi&dir=hid",
            "&repo=h%2Facme%2Fapi&dir=shared",
        ] {
            out.push(format!("/explain?q={}{scope}", e(q)));
        }
    }
    out.push("/explain".into());
    out.push("/explain?q=x&ctx=bad".into());
    // The pages v4 changed.
    for q in ["SharedBlobLine", "HiddenOnlyZq", "VaultOnlyZq"] {
        out.push(format!("/search?q={}", e(q)));
        out.push(format!("/search?q={}&refs=%40", e(q)));
    }
    for u in [
        "/tree?repo=h%2Facme%2Fapi",
        "/tree?repo=h%2Facme%2Fapi&ref=secret",
        "/tree?repo=h%2Facme%2Fvault",
        "/file?repo=h%2Facme%2Fapi&path=shared%2Fcommon.txt",
        "/file?repo=h%2Facme%2Fapi&ref=secret&path=shared%2Fcommon.txt",
        "/file?repo=h%2Facme%2Fvault&path=copy%2Fcommon.txt",
    ] {
        out.push(u.into());
    }
    out
}

fn query_log(name: &str) -> (Arc<lanternfish_server::query_log::QueryLog>, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let d = fresh(name);
    let k = d.join("key");
    std::fs::write(&k, [7u8; 32]).unwrap();
    std::fs::set_permissions(&k, std::fs::Permissions::from_mode(0o600)).unwrap();
    let p = d.join("q.log");
    let log = lanternfish_server::query_log::QueryLog::open(
        &p,
        &k,
        64 << 20,
        Arc::new(ManualClock::fixed()),
    )
    .unwrap();
    (Arc::new(log), p)
}

/// `tool class complete truncation rows error` of each log line after the
/// first `from`.
fn logged(p: &Path, from: usize) -> Vec<String> {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .skip(from)
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            format!(
                "{} {} {} {} {} {} {}",
                v["transport"],
                v["tool"],
                v["class"],
                v["complete"],
                v["truncation"],
                v["rows"],
                v["error"]
            )
        })
        .collect()
}

#[test]
fn v4_pages_a_equal_r() {
    let f = fx();
    let a = snapshot(&f.full, "a");
    let r = snapshot(&f.visible, "r");
    let private = snapshot(&f.private, "p");
    let who = [
        ("tok-target-0000", TARGET, "target@example.test"),
        ("tok-alice-0000", "alice", "alice@example.test"),
    ];
    let public = "http://127.0.0.1:7";
    let urls = pages();
    let mut known = 0;
    let mut capped = 0;
    let mut rewrites = 0;
    let mut controls = 0;
    for (bi, b) in budget_configs().into_iter().enumerate() {
        let (la, pa_log) = query_log("log-a");
        let (lr, pr_log) = query_log("log-r");
        let asrc = Arc::new(SwappableSource::new(a.clone()));
        let sa = web::serve(
            core_on(asrc.clone(), true, b),
            web::tokens_for(&who),
            Some(public),
            |c| c.query_log = Some(la),
        );
        let sr = web::serve(
            core_on(Arc::new(StaticSource::new(r.clone())), false, b),
            web::tokens_for(&who[..1]),
            Some(public),
            |c| c.query_log = Some(lr),
        );
        let ca = sa.sign_in(who[0].0);
        let cr = sr.sign_in(who[0].0);
        let alice = sa.sign_in(who[1].0);
        for (i, u) in urls.iter().enumerate() {
            if i == urls.len() / 3 {
                asrc.publish(private.clone());
            }
            if i == urls.len() * 5 / 6 {
                asrc.publish(a.clone());
            }
            let ctx = format!("budget {bi} {u}");
            // Someone who reads everything warms A first; on known pages
            // they see what the target must not (the scan is not vacuous).
            let warm = web::page_text(&sa.get(u, Some(&alice), &[]).text());
            for (page, hidden) in [
                ("/find?q=secret_only&ref=secret", "hid/secret_only.go"),
                ("/find?q=keys&repo=h%2Facme%2Fvault", "vault/keys.go"),
                ("/explain?q=SharedBlobLine&refs=refs%2F**", "h/acme/vault"),
            ] {
                if u == page {
                    assert!(warm.contains(hidden), "{u}: control");
                    controls += 1;
                }
            }
            let na = logged(&pa_log, 0).len();
            let nr = logged(&pr_log, 0).len();
            let pa = sa.get(u, Some(&ca), &[]);
            let pr = sr.get(u, Some(&cr), &[]);
            assert_eq!(pa.status, pr.status, "{ctx}");
            assert_eq!(pa.header("location"), pr.header("location"), "{ctx}");
            let (ta, tr) = (web::mask_csrf(&pa.text()), web::mask_csrf(&pr.text()));
            assert!(ta == tr, "{ctx}: A and R pages differ\nA: {ta}\nR: {tr}");
            web::html_tokens(&pa.text());
            let calls = logged(&pa_log, na);
            assert_eq!(calls, logged(&pr_log, nr), "{ctx}: the calls differ");
            // Known pages make known calls (the comparison is not vacuous).
            let tools: Vec<&str> = calls
                .iter()
                .map(|l| l.split(' ').nth(1).unwrap().trim_matches('"'))
                .collect();
            known += match u.as_str() {
                "/find?q=visible" | "/find?q=secret_only&repo=h%2Facme%2Fvault" => {
                    assert_eq!(tools, ["glob"], "{ctx}");
                    1
                }
                "/find" | "/find?repo=h%2Facme%2Fvault" | "/explain" | "/explain?q=x&ctx=bad" => {
                    assert!(tools.is_empty(), "{ctx}: {tools:?}");
                    1
                }
                "/explain?q=HiddenOnlyZq" | "/explain?q=VisibleFn&repo=h%2Facme%2Fvault" => {
                    assert_eq!(tools, ["explain_query"], "{ctx}");
                    1
                }
                _ => 0,
            };
            assert!(calls.iter().all(|l| l.starts_with("\"ui\" ")), "{ctx}");
            let ta = pa.text();
            capped += usize::from(u.starts_with("/find") && ta.contains("Incomplete: cap"));
            rewrites += usize::from(ta.contains("class=\"rewrite\""));
            // The request's own strings are exempt from the taint scan.
            let asked: String =
                lanternfish_server::web::url::decode_query(u.split_once('?').map_or("", |x| x.1))
                    .unwrap()
                    .into_iter()
                    .map(|(k, v)| format!("{k}={v}\n"))
                    .collect();
            let text = web::page_text(&ta);
            for t in TAINT {
                if !asked.contains(t) {
                    assert!(!text.contains(t), "{ctx}: leaks {t:?}:\n{text}");
                }
            }
        }
    }
    assert_eq!(
        known,
        8 * budget_configs().len(),
        "every known page was checked"
    );
    assert!(capped > 0, "the small budget cut some glob at cap");
    assert!(rewrites > 0, "some page offered a rewrite");
    assert_eq!(controls, 3 * budget_configs().len(), "every control ran");
}
