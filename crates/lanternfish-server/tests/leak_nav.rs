//! Leak suite for the `lf_nav_*` tools (docs/design/nav.md §8, §9.4;
//! fixture-verified only).
//!
//! The `leak.rs` method on a corpus built for nav: every call of the nav
//! battery by the target on **A** (the full index, `RefSetVisibility`)
//! must equal, byte for byte after numbering snapshot tokens by first
//! appearance, the same call on **R** (an index of the target's visible
//! `(repo, ref)` pairs only, everything visible), and no string that only
//! hidden refs hold may appear in an A answer unless the request held it.
//!
//! The corpus holds what nav adds to the leak surface:
//! - **mixed-language shared blobs** (§8.1): the same bytes at hidden
//!   `pkg/x.go` and visible `notes/x.txt`, at hidden `inc/y.hpp` and
//!   visible `inc/y.h`, at hidden `hid/a.ts` and visible `web/a.tsx`, so A
//!   holds records for grammars the visible paths never ask;
//! - hidden-only symbols, a hidden repo, a hidden branch of a visible repo;
//! - a Rust and a Java definition of the same name as the Go one.
//!
//! Every nav call is also made with the classification deadline taken
//! (`nav::call_with_stop`) at the first and the third check, on A and on
//! R: the deadline exit, like the occurrence budget's cut, must stop at
//! the same visible file on both sides.
//!
//! Cases (all with the in-process backend, so records are deterministic):
//! - the battery under five budget configurations (one with a small
//!   occurrence budget, so calls take its cut);
//! - **segment history**: A starts as an index of the hidden branch alone
//!   and gains the visible refs as an overlay, so the shared blobs sit in
//!   A's base only because of the hidden branch; R is one base;
//! - **private-only publishes** with nav on: A is updated twice by a
//!   change to hidden refs only while the target calls; `nav`,
//!   `tiers_ran`, every row and the target's token stay equal to R;
//! - **nav unavailable** on both sides (indexes built without nav, served
//!   with nav).

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/web.rs"]
mod web;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use corpus::{RepoSpec, make_corpus};
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::{Budgets, CancelToken, Stop};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::nav::OCCURRENCES_HINT;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{
    CurrentSource, IndexSnapshot, Refresh, SnapshotSource, SpikeSnapshot, StaticSource,
};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility};
use lanternfish_server::{nav, nav_text};
use serde_json::{Value, json};

/// The outline called on the agents' transport (`lf_nav_outline` with
/// `ui: false`; D47 item 1), as a battery entry.
const AGENT_OUTLINE: &str = "lf_nav_outline@agent";
const TARGET: &str = "target";
const GARBAGE_TOKEN: &str = "lfs1.AAAAAAAAAAAAAAAAAAAAAA";
const GARBAGE_CURSOR: &str = "lfc1.AAAAAAAAAAAAAAAAAAAAAA";

const X_GO: &str =
    "package x\n\n// SharedFn is shared.\nfunc SharedFn() int { return parseConfig() }\n";
const Y_HPP: &str =
    "#pragma once\nclass SharedCls {\n  int sharedMethod();\n};\nint parseConfig(int SharedCls);\n";
const A_TS: &str = "export function sharedTs(): number {\n  return parseConfig(\"sharedTs\");\n}\n";
const CONFIG_GO: &str = "package config

// parseConfig reads the file.
func parseConfig(path string) error {
\tmsg := \"parseConfig failed\"
\treturn SharedFn(path, msg)
}
";
const LIB_RS: &str = "/// parseConfig, the Rust one.\npub fn parseConfig() -> u32 {\n    let s = \"SharedFn\";\n    s.len() as u32\n}\n";
const HIDDEN_GO: &str = "package hid\n\nfunc hiddenOnlySym() string { return \"secretLineZq\" }\n\nfunc parseConfig() {}\n";
/// A file with enough definitions that its outline pages under the small
/// response caps of [`budget_configs`], so outline cursors are followed on
/// both sides (D47 item 3). `hidden` adds a definition only the hidden
/// copies hold.
fn many_go(hidden: bool) -> String {
    let mut s = String::from("package many\n");
    for i in 0..24 {
        s.push_str(&format!("\nfunc pageFn{i:02}() int {{ return {i} }}\n"));
    }
    if hidden {
        s.push_str("\nfunc hiddenOnlySymPaged() int { return 0 }\n");
    }
    s
}
const HIDDEN_JAVA: &str = "class HiddenRepoCls {\n  void parseConfig() { hiddenRepoSym(); }\n  void hiddenRepoSym() {}\n}\n";

fn specs() -> Vec<RepoSpec> {
    vec![
        (
            "h/acme/api",
            "main",
            vec![
                (
                    "main",
                    vec![
                        ("src/config.go", CONFIG_GO.into()),
                        ("src/many.go", many_go(false)),
                        ("notes/x.txt", X_GO.into()),
                        ("inc/y.h", Y_HPP.into()),
                        ("web/a.tsx", A_TS.into()),
                        ("docs/setup.md", "Call parseConfig, then SharedFn.\n".into()),
                        // Used here, defined only in the hidden vault
                        // (web-ui.md §16.3).
                        ("docs/vault.md", "Ask vaultOnlyDef first.\n".into()),
                        (
                            "broken/b.go",
                            "package b\nfunc ( { parseConfig ]]] {{\n".into(),
                        ),
                        ("imp/vis.go", IMP_VIS_GO.into()),
                        // The same bytes as hidden `imp/s.go`: A holds a Go
                        // record with an import table for a blob the
                        // target sees only as text.
                        ("imp/s.txt", IMP_SHARED_GO.into()),
                    ],
                ),
                (
                    "secret",
                    vec![
                        ("src/config.go", CONFIG_GO.into()),
                        ("src/many.go", many_go(true)),
                        ("pkg/x.go", X_GO.into()),
                        ("inc/y.hpp", Y_HPP.into()),
                        ("hid/a.ts", A_TS.into()),
                        ("hid/hidden.go", HIDDEN_GO.into()),
                        ("imp/s.go", IMP_SHARED_GO.into()),
                        ("imp/hid.go", IMP_HID_GO.into()),
                    ],
                ),
                (
                    "secret-next",
                    vec![
                        ("src/config.go", CONFIG_GO.into()),
                        ("pkg/x.go", X_GO.into()),
                        (
                            "hid/hidden.go",
                            HIDDEN_GO.replace("secretLineZq", "secretLineZr"),
                        ),
                        ("hid/more.go", "package hid\nfunc parseConfig() {}\n".into()),
                    ],
                ),
            ],
        ),
        (
            "h/acme/lib",
            "main",
            vec![("main", vec![("src/lib.rs", LIB_RS.into())])],
        ),
        (
            "h/acme/vault",
            "main",
            vec![(
                "main",
                vec![
                    ("src/Hidden.java", HIDDEN_JAVA.into()),
                    ("src/many.go", many_go(true)),
                    ("notes/x.txt", X_GO.into()),
                    ("imp/v.go", IMP_VIS_GO.into()),
                    (
                        "src/Vault.java",
                        "class Vault {\n  void vaultOnlyDef() {}\n}\n".into(),
                    ),
                ],
            )],
        ),
    ]
}

/// Imports for the `from` labels: a visible file, a blob shared between a
/// hidden Go path and a visible text path, and a hidden file whose module
/// no visible content names.
const IMP_VIS_GO: &str = "package imp

import (
\t\"fmt\"
\t\"vis/mod\"
)

func importedSym() { fmt.Println(mod.X, parseConfig) }

func again() { importedSym(); importedSym() }
";
const IMP_SHARED_GO: &str = "package imp

import \"shared/mod\"

func g() { importedSym(); parseConfig() }
";
const IMP_HID_GO: &str = "package imp

import \"hidden/only/zq\"

func h() { importedSym(); parseConfig() }
";

/// The target sees `api@main` and `lib@main`.
fn target_sees(repo: &str, rf: &str) -> bool {
    rf == "refs/heads/main" && (repo == "h/acme/api" || repo == "h/acme/lib")
}

const TARGET_RULES: &[&str] = &["h/acme/api@refs/heads/main", "h/acme/lib@refs/heads/main"];

/// Strings only hidden refs hold.
const TAINT: &[&str] = &[
    "hiddenOnlySym",
    "hiddenRepoSym",
    "HiddenRepoCls",
    "secretLineZq",
    "secretLineZr",
    "h/acme/vault",
    "refs/heads/secret",
    "pkg/x.go",
    "inc/y.hpp",
    "hid/a.ts",
    "hid/hidden.go",
    "hid/more.go",
    "imp/s.go",
    "imp/hid.go",
    "imp/v.go",
    "hidden/only/zq",
    "src/Hidden.java",
    "src/Vault.java",
    "class Vault",
];

struct Fx {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    /// The served manifest: every repo, `secret-next` left out.
    full: Manifest,
    /// `full` with `secret` moved to `secret-next`'s commit (a private-only
    /// change).
    private: Manifest,
    /// Only the target's pairs.
    visible: Manifest,
}

fn without_next(m: &Manifest) -> Manifest {
    let mut r = m.clone();
    for repo in &mut r.repos {
        repo.refs.retain(|x| x.name != "refs/heads/secret-next");
    }
    r
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = crate::web::dirs::static_tempdir();
        let all = crate::web::cached::manifest("mirrors", |d| make_corpus(d, "navleak", specs()));
        let full = without_next(&all);
        let mut private = full.clone();
        let next = all
            .repo("h/acme/api")
            .unwrap()
            .refs
            .iter()
            .find(|r| r.name == "refs/heads/secret-next")
            .unwrap()
            .clone();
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

fn scheme() -> [u8; 32] {
    NavBuild::in_process().scheme()
}

fn engine(nav: bool) -> SpikeEngine {
    if nav {
        SpikeEngine::legacy_d2().with_nav(NavBuild::in_process())
    } else {
        SpikeEngine::legacy_d2()
    }
}

/// A fresh directory under the fixture root.
fn fresh(name: &str) -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = fx().root.join(format!("{name}-{n}"));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Build `m` into a fresh dir (with or without nav) and open it, served
/// with nav.
fn snapshot(m: &Manifest, nav: bool, name: &str) -> Arc<dyn IndexSnapshot> {
    let d = fresh(name);
    engine(nav).index(m, &d).unwrap();
    let s = SpikeSnapshot::open(m, &d, 1)
        .unwrap()
        .with_nav(scheme())
        .unwrap();
    assert_eq!(s.nav_available(), nav, "{name}");
    Arc::new(s)
}

fn toolset() -> Toolset {
    Toolset::new(Arm::Default, None)
        .unwrap()
        .with_nav(true)
        .unwrap()
}

fn core_on(src: Arc<dyn SnapshotSource>, a_side: bool, budgets: Budgets) -> Core {
    let now = ManualClock::fixed().now();
    let vis: Arc<dyn lanternfish_server::visibility::Visibility> = if a_side {
        let alice: &[&str] = &["h/acme/*"];
        let eve: &[&str] = &[
            "h/acme/vault@refs/heads/main",
            "h/acme/api@refs/heads/secret",
        ];
        Arc::new(
            RefSetVisibility::from_rules(
                [(TARGET, TARGET_RULES), ("alice", alice), ("eve", eve)],
                now,
            )
            .unwrap(),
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
            toolset: toolset(),
            ..Default::default()
        },
    )
}

fn call(core: &Core, who: &str, tool: &str, args: &Value) -> Value {
    // The outline on the UI's transport (web-ui.md §16.3), and on the
    // agents' as [`AGENT_OUTLINE`] (D47 item 1: the default arm lists it).
    let (tool, ui) = match tool {
        AGENT_OUTLINE => (nav::OUTLINE, false),
        t => (t, t == nav::OUTLINE),
    };
    match tools::call_as(
        core,
        &Principal::user(who),
        tool,
        args,
        CancelToken::new(),
        ui,
    ) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

fn budget_configs() -> [Budgets; 5] {
    [
        Budgets::default(),
        // The occurrence budget (§18.5): its cut is a function of the
        // visible groups, so A and R cut at the same file.
        Budgets {
            nav_occurrences: 3,
            ..Budgets::default()
        },
        Budgets {
            verify_bytes_batch: 300,
            ..Budgets::default()
        },
        Budgets {
            response_bytes: 1 << 10,
            listing_entries: 3,
            ..Budgets::default()
        },
        Budgets {
            line_bytes: 12,
            response_bytes: 3 << 10,
            ..Budgets::default()
        },
    ]
}

/// The nav battery: symbols × scopes × options, for both tools.
fn battery() -> Vec<(&'static str, Value)> {
    let symbols = [
        "parseConfig",
        "SharedFn",
        "SharedCls",
        "sharedMethod",
        "sharedTs",
        "hiddenOnlySym",
        "hiddenRepoSym",
        "HiddenRepoCls",
        "secretLineZq",
        "zzNoSuchSymbol",
        "s",
        "x",
    ];
    let scopes = [
        json!({}),
        json!({"scope": "scope"}),
        json!({"repo": "h/acme/api"}),
        json!({"repo": "h/acme/api", "ref": "main"}),
        json!({"repo": "h/acme/api", "ref": "refs/heads/main"}),
        json!({"repo": "h/acme/api", "ref": "heads/main"}),
        json!({"repo": "h/acme/api", "ref": "secret"}),
        json!({"repo": "h/acme/api", "ref": "refs/heads/secret"}),
        json!({"repo": "h/acme/api", "ref": "nonexistent"}),
        json!({"repo": "H/Acme/API"}),
        json!({"repo": "h/acme/api/"}),
        json!({"repo": "h/acme/vault"}),
        json!({"repo": "h/acme/nothere"}),
        json!({"scope": "repo", "repo": "h/acme/lib"}),
        json!({"refs": ["refs/heads/*"]}),
        json!({"refs": ["secret"]}),
        json!({"refs": ["main", "secret"]}),
        json!({"repos": ["h/acme/vault"]}),
        json!({"repos": ["h/acme/api", "h/acme/vault"], "refs": ["**"]}),
        json!({"repos": ["h/acme/*"]}),
        json!({"path": "**/*.go"}),
        json!({"path": "inc/**"}),
        json!({"path": "pkg/**"}),
        json!({"path": "hid/*"}),
        json!({"path": "**/x.*", "refs": ["refs/heads/*"]}),
        json!({"scope": "deps_of_repo", "repo": "h/acme/api"}),
        json!({"scope": "dependents", "repo": "h/acme/vault"}),
        json!({"scope": "dependents", "repo": "h/acme/api", "ref": "secret"}),
    ];
    let options = [
        json!({}),
        json!({"roles": ["definition"]}),
        json!({"roles": ["unparsed", "string"], "limit": 2}),
        json!({"limit": 1}),
        json!({"response_format": "detailed"}),
    ];
    let mut out = Vec::new();
    for (i, sym) in symbols.iter().enumerate() {
        for (j, sc) in scopes.iter().enumerate() {
            // Every scope for the main symbols; a stride for the others.
            if i > 4 && (i + j) % 3 != 0 {
                continue;
            }
            for (k, op) in options.iter().enumerate() {
                if k > 0 && (i + j + k) % 4 != 0 {
                    continue;
                }
                let mut a = json!({"symbol": sym});
                let o = a.as_object_mut().unwrap();
                o.extend(sc.as_object().unwrap().clone());
                o.extend(op.as_object().unwrap().clone());
                let tool = if (i + j + k) % 2 == 0 {
                    "lf_nav_definitions"
                } else {
                    "lf_nav_references"
                };
                out.push((tool, a));
            }
        }
    }
    // Import labels (`from`, `imports`): modules that visible files, the
    // shared blob, only a hidden file, and no file import; then the
    // packages that a visible and a hidden directory are, whose files are
    // `in_module`.
    let mut n = 0usize;
    for sym in ["importedSym", "parseConfig"] {
        for from in [
            "fmt",
            "vis/mod",
            "shared/mod",
            "hidden/only/zq",
            "no/such/mod",
            "example.com/api/imp",
            "example.com/vault/imp",
        ] {
            for sc in [
                json!({}),
                json!({"refs": ["refs/heads/*"]}),
                json!({"repo": "h/acme/api", "ref": "secret"}),
                json!({"repos": ["h/acme/vault"]}),
                json!({"path": "imp/**"}),
            ] {
                for op in [
                    json!({}),
                    json!({"imports": ["imported"]}),
                    json!({"imports": ["not_imported", "unknown"], "limit": 1}),
                    json!({"imports": ["in_module"], "limit": 1}),
                    json!({"response_format": "detailed", "roles": ["code", "unparsed"]}),
                ] {
                    let mut a = json!({"symbol": sym, "from": from});
                    let o = a.as_object_mut().unwrap();
                    o.extend(sc.as_object().unwrap().clone());
                    o.extend(op.as_object().unwrap().clone());
                    n += 1;
                    let tool = if n % 2 == 0 {
                        "lf_nav_definitions"
                    } else {
                        "lf_nav_references"
                    };
                    out.push((tool, a));
                }
            }
        }
    }
    // The outline (web-ui.md §16.3) of every path on every ref, visible
    // or not, and of paths that exist nowhere.
    for (repo, rf) in [
        ("h/acme/api", None),
        ("h/acme/api", Some("main")),
        ("h/acme/api", Some("secret")),
        ("h/acme/api", Some("nonexistent")),
        ("h/acme/lib", None),
        ("h/acme/vault", None),
        ("h/acme/nothere", None),
    ] {
        for path in [
            "src/config.go",
            "src/many.go",
            "notes/x.txt",
            "inc/y.h",
            "inc/y.hpp",
            "web/a.tsx",
            "hid/a.ts",
            "pkg/x.go",
            "hid/hidden.go",
            "docs/setup.md",
            "broken/b.go",
            "src/lib.rs",
            "src/Hidden.java",
            "src/Vault.java",
            "src",
            "no/such.go",
        ] {
            let mut a = json!({"repo": repo, "path": path});
            if let Some(r) = rf {
                a["ref"] = json!(r);
            }
            out.push((nav::OUTLINE, a.clone()));
            // The same call on the agents' transport (D47 item 1).
            out.push((AGENT_OUTLINE, a));
        }
    }
    out.push((nav::OUTLINE, json!({"repo": "h/acme/api", "path": "../x"})));
    out.push((
        nav::OUTLINE,
        json!({"repo": "h/acme/api", "path": "x", "who": 1}),
    ));
    for sym in ["vaultOnlyDef", "zzNoSuchSymbol"] {
        for (k, tool) in ["lf_nav_definitions", "lf_nav_references"]
            .iter()
            .enumerate()
        {
            out.push((*tool, json!({"symbol": sym})));
            out.push((
                *tool,
                json!({"symbol": sym, "repo": "h/acme/api", "limit": 1 + k}),
            ));
        }
    }
    // Argument errors echo only the caller's own strings.
    out.push(("lf_nav_definitions", json!({"symbol": "a b"})));
    out.push((
        "lf_nav_references",
        json!({"symbol": "x", "path": "[unclosed"}),
    ));
    out.push(("lf_nav_references", json!({"symbol": "x", "who": "eve"})));
    out
}

/// Replace snapshot tokens and cursors by first-appearance index
/// (envelope and text).
fn normalize(seq: &mut [Value]) {
    let mut curs: Vec<String> = Vec::new();
    for v in seq.iter_mut() {
        let Some(c) = v["ok"]["results"]
            .get("cursor")
            .and_then(Value::as_str)
            .map(String::from)
        else {
            continue;
        };
        curs.push(c.clone());
        let name = format!("C{}", curs.len() - 1);
        v["ok"]["results"]["cursor"] = json!(name);
        let text = v["text"].as_str().unwrap().replace(&c, &name);
        v["text"] = json!(text);
    }
    let mut seen: Vec<String> = Vec::new();
    for v in seq {
        let Some(t) = v["ok"]
            .get("snapshot")
            .and_then(Value::as_str)
            .map(String::from)
        else {
            continue;
        };
        let i = seen.iter().position(|x| *x == t).unwrap_or_else(|| {
            seen.push(t.clone());
            seen.len() - 1
        });
        let name = format!("T{i}");
        v["ok"]["snapshot"] = json!(name);
        let text = v["text"].as_str().unwrap().replace(&t, &name);
        v["text"] = json!(text);
    }
}

fn taint(args: &Value, resp: &Value, ctx: &str) {
    let asked = args.to_string();
    let body = resp.to_string();
    for t in TAINT {
        if !asked.contains(t) {
            assert!(!body.contains(t), "{ctx}: leaks {t:?}:\n{body}");
        }
    }
    // Every row names a visible pair.
    if let Some(rows) = resp["ok"]["results"]["results"].as_array() {
        for r in rows {
            assert!(
                target_sees(r["repo"].as_str().unwrap(), r["ref"].as_str().unwrap()),
                "{ctx}: a hidden row {r}"
            );
        }
    }
}

#[derive(Debug, Default)]
struct Stats {
    calls: usize,
    rows: usize,
    syntactic: usize,
    unparsed_lang: usize,
    cuts: usize,
    errors: usize,
    tokens: BTreeSet<String>,
    /// Calls that left classification at the deadline (§18.5).
    deadline_exits: usize,
    /// Calls cut by the occurrence budget (§18.5).
    occurrence_cuts: usize,
    /// Next pages followed on both sides (D47 item 3).
    pages: usize,
    /// Of `pages`, those of the outline, on either transport (D47 item
    /// 3).
    outline_pages: usize,
    /// Alice's cursor tried by the target (D47 item 3).
    foreign_cursors: usize,
    /// The import labels of the rows compared.
    imports: BTreeSet<String>,
    /// Of `pages`, those of a call that keeps `in_module` rows alone.
    in_module_pages: usize,
}

/// A step on A between calls, at `at` (a fraction of the calls); R is
/// unchanged.
struct Publish<'a> {
    at: (usize, usize),
    step: Step<'a>,
}

enum Step<'a> {
    /// A's live index is updated to the manifest and A refreshes.
    Publish(&'a Manifest),
    /// As `Publish`, but the new overlay's `nav.lfnav` is unreadable (an
    /// I/O error, not a missing file) when A refreshes: the refresh must
    /// fail and A keep serving the old generation (LOW finding 6).
    PublishUnreadable(&'a Manifest),
    /// The unreadable file is readable again and A refreshes.
    Heal,
}

enum A {
    Static(Arc<dyn IndexSnapshot>),
    /// A live `CURRENT` index directory (built with nav when `.1`).
    Live(std::path::PathBuf, bool),
}

/// Run the battery under every budget configuration and compare A and R.
fn run(name: &str, a: &A, r: &Arc<dyn IndexSnapshot>, plan: &[Publish<'_>]) -> Stats {
    let calls = battery();
    let mut st = Stats::default();
    for (bi, b) in budget_configs().into_iter().enumerate() {
        let (asrc, live): (Arc<dyn SnapshotSource>, Option<(Arc<CurrentSource>, _)>) = match a {
            A::Static(s) => (Arc::new(StaticSource::new(s.clone())), None),
            A::Live(template, nav) => {
                let d = fresh("live");
                copy_dir(template, &d);
                let cur = Arc::new(CurrentSource::open_with_nav(&d, None, Some(scheme())).unwrap());
                (cur.clone(), Some((cur, (d, *nav))))
            }
        };
        let ac = core_on(asrc, true, b);
        let rc = core_on(Arc::new(StaticSource::new(r.clone())), false, b);
        let mut sa = Vec::new();
        let mut sr = Vec::new();
        let mut alice_tok: Option<String> = None;
        let mut alice_cur: Option<String> = None;
        let mut heal: Option<Box<dyn FnOnce()>> = None;
        for (i, (tool, args)) in calls.iter().enumerate() {
            for p in plan.iter().filter(|p| calls.len() * p.at.0 / p.at.1 == i) {
                let (cur, (d, nav)) = live.as_ref().expect("publishes need a live A");
                let served = cur.generation();
                match p.step {
                    Step::Publish(m) => {
                        engine(*nav).update(m, d).unwrap();
                    }
                    Step::PublishUnreadable(m) => {
                        engine(*nav).update(m, d).unwrap();
                        let rec = lanternfish_index::snapshot::read_record(d)
                            .unwrap()
                            .unwrap();
                        heal = Some(Box::new(unreadable(&d.join(rec.overlay.unwrap().dir))));
                        let err = ac
                            .refresh(cur.as_ref())
                            .expect_err("a refresh served a generation whose nav was unreadable");
                        assert!(format!("{err:#}").contains("nav.lfnav"), "{err:#}");
                        assert_eq!(cur.generation(), served, "{name}: the old generation went");
                        continue;
                    }
                    Step::Heal => heal.take().expect("a heal after an unreadable publish")(),
                };
                let got = ac.refresh(cur.as_ref()).unwrap();
                assert!(
                    matches!(
                        got,
                        Refresh::Published {
                            provenance_changed: false,
                            ..
                        }
                    ),
                    "{name}: a private-only publish changed provenance: {got:?}"
                );
                assert!(cur.nav_available(), "{name}: nav went unavailable");
            }
            // Others ask first, so shared caches (memo, leases) are warm.
            let w = call(&ac, "alice", tool, args);
            if let Some(t) = w["ok"]["snapshot"].as_str() {
                alice_tok = Some(t.to_string());
            }
            if let Some(c) = w["ok"]["results"]["cursor"].as_str() {
                alice_cur = Some(c.to_string());
            }
            call(&ac, "eve", tool, args);
            let x = call(&ac, TARGET, tool, args);
            taint(args, &x, &format!("{name} b{bi} {tool} {args}"));
            let y = call(&rc, TARGET, tool, args);
            // The next pages (D47 item 3), followed on both sides while
            // both answers have a cursor: a page's rows, counts and its
            // having a next page are a function of the visible set.
            let (mut px, mut py) = (x.clone(), y.clone());
            sa.push(x);
            sr.push(y);
            for page in 2..=4 {
                let (Some(cx), Some(cy)) = (
                    px["ok"]["results"]["cursor"].as_str(),
                    py["ok"]["results"]["cursor"].as_str(),
                ) else {
                    break;
                };
                let (mut ax, mut ay) = (args.clone(), args.clone());
                ax["cursor"] = json!(cx);
                ay["cursor"] = json!(cy);
                px = call(&ac, TARGET, tool, &ax);
                taint(
                    args,
                    &px,
                    &format!("{name} b{bi} page {page} {tool} {args}"),
                );
                py = call(&rc, TARGET, tool, &ay);
                st.pages += 1;
                st.outline_pages += usize::from(*tool == nav::OUTLINE || *tool == AGENT_OUTLINE);
                st.in_module_pages += usize::from(args["imports"] == json!(["in_module"]));
                sa.push(px.clone());
                sr.push(py.clone());
            }
            // The classification-deadline exit (§18.5): the deadline seen
            // at the first check (as when the search run itself hit it)
            // and at the third, on both sides. A and R classify the same
            // visible groups, so they stop at the same one.
            for from in [0, 2] {
                let (x, ax) = stop_call(&ac, tool, args, from);
                taint(
                    args,
                    &x,
                    &format!("{name} b{bi} deadline@{from} {tool} {args}"),
                );
                let (y, rx) = stop_call(&rc, tool, args, from);
                assert_eq!(
                    ax, rx,
                    "{name} b{bi} deadline@{from} {tool} {args}: exit differs"
                );
                st.deadline_exits += usize::from(ax);
                sa.push(x);
                sr.push(y);
            }
            // Every seventh call: alice's token on A, garbage on R.
            if i % 7 == 3
                && let Some(t) = &alice_tok
            {
                let mut x = args.clone();
                x["snapshot"] = json!(t);
                let ans = call(&ac, TARGET, tool, &x);
                taint(&x, &ans, &format!("{name} b{bi} alice-token {tool}"));
                sa.push(ans);
                let mut y = args.clone();
                y["snapshot"] = json!(GARBAGE_TOKEN);
                sr.push(call(&rc, TARGET, tool, &y));
            }
            // Every fifth call: alice's latest cursor on A, garbage on R
            // (a cursor is its owner's: anyone else's is garbage).
            if i % 5 == 1
                && let Some(c) = &alice_cur
            {
                let mut x = args.clone();
                x["cursor"] = json!(c);
                let ans = call(&ac, TARGET, tool, &x);
                taint(&x, &ans, &format!("{name} b{bi} alice-cursor {tool}"));
                st.foreign_cursors += 1;
                sa.push(ans);
                let mut y = args.clone();
                y["cursor"] = json!(GARBAGE_CURSOR);
                sr.push(call(&rc, TARGET, tool, &y));
            }
        }
        normalize(&mut sa);
        normalize(&mut sr);
        assert_eq!(sa.len(), sr.len());
        for (k, (x, y)) in sa.iter().zip(&sr).enumerate() {
            assert_eq!(
                x.to_string(),
                y.to_string(),
                "{name} b{bi}: call {k} differs between A and R"
            );
            st.calls += 1;
            if let Some(t) = x["ok"]["snapshot"].as_str() {
                st.tokens.insert(t.to_string());
            }
            if x.get("err").is_some() {
                st.errors += 1;
            }
            if x["ok"]["complete"] == json!(false) {
                st.cuts += 1;
            }
            st.occurrence_cuts += usize::from(
                x["ok"]["skipped"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|e| e["suggested"]["hint"] == OCCURRENCES_HINT),
            );
            for row in x["ok"]["results"]["results"]
                .as_array()
                .into_iter()
                .flatten()
            {
                st.rows += 1;
                st.syntactic += usize::from(row["tier"] == "syntactic");
                st.imports
                    .extend(row["import"].as_str().map(str::to_string));
                st.unparsed_lang += usize::from(row["reason"] == "unsupported_language");
            }
        }
    }
    eprintln!("{name}: {st:?}");
    assert!(
        st.calls > 500
            && st.errors > 0
            && st.cuts > 0
            && st.deadline_exits > 0
            && st.occurrence_cuts > 0
            && st.pages > 0
            && st.foreign_cursors > 0,
        "{name}: {st:?}"
    );
    // Every import label was compared, and a filter on the one that a
    // file's place gives was paged; without nav records all are unknown.
    let all = ["imported", "in_module", "not_imported", "unknown"];
    let want: &[&str] = if st.syntactic > 0 { &all } else { &all[3..] };
    assert!(st.imports.iter().eq(want), "{name}: {st:?}");
    assert_eq!(st.in_module_pages > 0, st.syntactic > 0, "{name}: {st:?}");
    st
}

/// The target's nav call with the classification check stopped at the
/// deadline from check `from + 1` on (`nav::call_with_stop`; the first
/// group is always classified). Returns the answer and whether the call
/// left classification there.
fn stop_call(core: &Core, tool: &str, args: &Value, from: u32) -> (Value, bool) {
    let mut n = 0u32;
    let r = nav::call_with_stop(
        core,
        None,
        &Principal::user(TARGET),
        tool,
        args,
        CancelToken::new(),
        // The default arm pages (D47 item 3).
        true,
        &mut || {
            n += 1;
            (n > from).then_some(Stop::Deadline)
        },
    );
    let v = match r {
        Ok(v) => json!({"ok": v, "text": nav_text::concise(tool, &v)}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    };
    (v, n > from.max(1))
}

/// Make `<seg>/nav.lfnav` unreadable with an error other than "not found"
/// (a directory in its place: EISDIR, for root too). Returns the restore.
fn unreadable(seg: &Path) -> impl FnOnce() + use<> {
    let f = seg.join("nav.lfnav");
    let aside = seg.join("nav.lfnav.aside");
    std::fs::rename(&f, &aside).unwrap();
    std::fs::create_dir(&f).unwrap();
    move || {
        std::fs::remove_dir(&f).unwrap();
        std::fs::rename(&aside, &f).unwrap();
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let p = e.path();
        let q = to.join(e.file_name());
        if p.is_dir() {
            copy_dir(&p, &q);
        } else {
            std::fs::copy(&p, &q).unwrap();
        }
    }
}

// -------------------------------------------------------------------- cases

#[test]
fn nav_battery_a_equals_r() {
    let f = fx();
    let a = snapshot(&f.full, true, "a");
    let r = snapshot(&f.visible, true, "r");
    let st = run("battery", &A::Static(a), &r, &[]);
    assert!(st.syntactic > 0 && st.unparsed_lang > 0, "{st:?}");
    // The outline's pages are compared A against R (src/many.go pages
    // under the small response caps).
    assert!(st.outline_pages > 0, "{st:?}");
}

#[test]
fn mixed_language_shared_blobs_label_by_the_visible_path() {
    // Positive checks behind the battery's equality: the visible .txt
    // copy of a Go blob is unparsed, the visible .h copy of a C++ blob is
    // parsed as C, the .tsx copy as TSX, while alice (who sees the hidden
    // paths) gets the other grammars' labels for the same bytes.
    let f = fx();
    let a = snapshot(&f.full, true, "mixed");
    let c = core_on(Arc::new(StaticSource::new(a)), true, Budgets::default());
    let rows = |who: &str, sym: &str| -> Vec<(String, String, String)> {
        let v = call(
            &c,
            who,
            "lf_nav_definitions",
            &json!({"symbol": sym, "refs": ["refs/heads/*"], "response_format": "detailed"}),
        );
        v["ok"]["results"]["results"]
            .as_array()
            .unwrap_or_else(|| panic!("{v}"))
            .iter()
            .map(|r| {
                (
                    r["path"].as_str().unwrap().to_string(),
                    r["role"].as_str().unwrap().to_string(),
                    r.get("grammar")
                        .and_then(Value::as_str)
                        .unwrap_or("-")
                        .to_string(),
                )
            })
            .collect()
    };
    let t = rows(TARGET, "SharedFn");
    assert!(
        t.contains(&("notes/x.txt".into(), "unparsed".into(), "-".into())),
        "{t:?}"
    );
    assert!(!t.iter().any(|r| r.0 == "pkg/x.go"), "{t:?}");
    let al = rows("alice", "SharedFn");
    assert!(
        al.contains(&("pkg/x.go".into(), "definition".into(), "go".into())),
        "{al:?}"
    );
    let t = rows(TARGET, "SharedCls");
    assert!(t.iter().any(|r| r.0 == "inc/y.h" && r.2 == "c"), "{t:?}");
    let al = rows("alice", "SharedCls");
    assert!(
        al.contains(&("inc/y.hpp".into(), "definition".into(), "cpp".into())),
        "{al:?}"
    );
    let t = rows(TARGET, "sharedTs");
    assert!(
        t.contains(&("web/a.tsx".into(), "definition".into(), "tsx".into())),
        "{t:?}"
    );
}

#[test]
fn segment_history_labels_like_a_single_base() {
    // A's base is the hidden branch alone (with every shared blob); the
    // visible refs arrive as an overlay. R is one base of the visible
    // pairs.
    let f = fx();
    let hidden_first = {
        let mut m = f.full.clone();
        for repo in &mut m.repos {
            repo.refs.retain(|r| r.name == "refs/heads/secret");
        }
        m.repos.retain(|r| !r.refs.is_empty());
        m
    };
    let d = fresh("history");
    let mut e = engine(true);
    e.index(&hidden_first, &d).unwrap();
    e.update(&f.full, &d).unwrap();
    let cur = CurrentSource::open_with_nav(&d, None, Some(scheme())).unwrap();
    assert!(cur.nav_available(), "base and overlay both carry nav");
    let a = cur.current();
    let r = snapshot(&f.visible, true, "history-r");
    run("segment-history", &A::Static(a), &r, &[]);
}

#[test]
fn private_only_publishes_with_nav_move_nothing() {
    let f = fx();
    let template = fresh("private-template");
    engine(true).index(&f.full, &template).unwrap();
    let r = snapshot(&f.visible, true, "private-r");
    let plan = [
        Publish {
            at: (1, 3),
            step: Step::Publish(&f.private),
        },
        Publish {
            at: (2, 3),
            step: Step::Publish(&f.full),
        },
    ];
    let st = run("private-only", &A::Live(template, true), &r, &plan);
    assert!(
        st.tokens.iter().all(|t| t == "T0"),
        "a private-only publish minted the target a new token: {:?}",
        st.tokens
    );
}

/// LOW finding 6 (design §18.5): a private-only publish whose new nav file
/// cannot be read (an I/O error) when A refreshes. The refresh fails and A
/// keeps serving the old generation, so nothing the target sees moves:
/// not `nav`, not a tier, not its token; once the file reads again, the
/// next refresh serves the new generation, still with nothing moved. When
/// the error was read as "absent", that publish served a nav-unavailable
/// generation and changed provenance (every lease dropped, every row at
/// the search tier) at a private-only publish.
#[test]
fn a_nav_read_error_at_a_private_only_publish_moves_nothing() {
    let f = fx();
    let template = fresh("unreadable-template");
    engine(true).index(&f.full, &template).unwrap();
    let r = snapshot(&f.visible, true, "unreadable-r");
    let plan = [
        Publish {
            at: (1, 4),
            step: Step::PublishUnreadable(&f.private),
        },
        Publish {
            at: (2, 4),
            step: Step::Heal,
        },
        Publish {
            at: (3, 4),
            step: Step::Publish(&f.full),
        },
    ];
    let st = run("unreadable", &A::Live(template, true), &r, &plan);
    assert!(
        st.tokens.iter().all(|t| t == "T0"),
        "the target got a new token: {:?}",
        st.tokens
    );
}

#[test]
fn nav_unavailable_on_both_sides() {
    let f = fx();
    let a = snapshot(&f.full, false, "plain-a");
    let r = snapshot(&f.visible, false, "plain-r");
    let st = run("unavailable", &A::Static(a), &r, &[]);
    assert_eq!(st.syntactic, 0, "{st:?}");
}

// ------------------------------------------------------------ UI pages

/// The UI's nav pages (web-ui.md §16.3): `/symbol` for symbols defined
/// where the target reads, only where it cannot (`vaultOnlyDef`,
/// `hiddenOnlySym`, `HiddenRepoCls`), in both, and nowhere, in every
/// scope form, and `/file` with its outline for visible files whose blobs
/// also sit at hidden paths of other languages, and for hidden ones. Per
/// page, A and R must give the same status, `Location`, body after the
/// CSRF mask, and the same tool calls in the same order (the query log);
/// the page text is taint-scanned. Run with nav built and with nav
/// unavailable.
fn ui_pages() -> Vec<String> {
    let e = web::enc;
    let mut out = Vec::new();
    for sym in [
        "parseConfig",
        "SharedFn",
        "SharedCls",
        "sharedTs",
        "vaultOnlyDef",
        "hiddenOnlySym",
        "HiddenRepoCls",
        "zzNoSuchSymbol",
        "<b>x",
    ] {
        for kind in ["", "&kind=references"] {
            for scope in [
                "",
                "&repo=h%2Facme%2Fapi",
                "&repo=h%2Facme%2Fapi&ref=main",
                "&repo=h%2Facme%2Fapi&ref=secret",
                "&repo=h%2Facme%2Fvault",
                "&repo=h%2Facme%2Fnothere",
                "&repo=h%2Facme%2Flib&in=all",
                "&in=repo",
                "&kind=x",
            ] {
                out.push(format!("/symbol?sym={}{kind}{scope}", e(sym)));
            }
        }
    }
    out.push("/symbol".into());
    for (repo, rf) in [
        ("h/acme/api", ""),
        ("h/acme/api", "&ref=secret"),
        ("h/acme/lib", ""),
        ("h/acme/vault", ""),
    ] {
        for path in [
            "src/config.go",
            "notes/x.txt",
            "inc/y.h",
            "web/a.tsx",
            "docs/vault.md",
            "broken/b.go",
            "src/lib.rs",
            "src/Vault.java",
            "pkg/x.go",
        ] {
            out.push(format!("/file?repo={}{rf}&path={}", e(repo), e(path)));
        }
    }
    out
}

/// A query log in a fresh directory; its file.
fn query_log(
    name: &str,
) -> (
    Arc<lanternfish_server::query_log::QueryLog>,
    std::path::PathBuf,
) {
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

/// The tools of the log lines after the first `from`.
fn logged_tools(p: &Path, from: usize) -> Vec<String> {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .skip(from)
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            format!(
                "{} {} {} {} {} {}",
                v["tool"], v["class"], v["complete"], v["truncation"], v["rows"], v["error"]
            )
        })
        .collect()
}

fn calls_of(tools: &[&str], name: &str) -> usize {
    tools.iter().filter(|t| **t == name).count()
}

fn ui_differential(nav: bool) -> usize {
    let f = fx();
    let a = snapshot(&f.full, nav, "ui-a");
    let r = snapshot(&f.visible, nav, "ui-r");
    // A private-only change (the hidden `secret` branch moves), live on A
    // from a third to five sixths of each pass, as in leak.rs's UI cases.
    let private = snapshot(&f.private, nav, "ui-p");
    let who = [
        ("tok-target-0000", TARGET, "target@example.test"),
        ("tok-alice-0000", "alice", "alice@example.test"),
    ];
    let public = "http://127.0.0.1:7";
    let mut pages = 0;
    let mut known = 0;
    let mut next_pages = 0;
    for (bi, b) in budget_configs().into_iter().enumerate() {
        let (la, pa_log) = query_log("ui-log-a");
        let (lr, pr_log) = query_log("ui-log-r");
        let asrc = Arc::new(lanternfish_server::snapshot::SwappableSource::new(
            a.clone(),
        ));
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
        let urls = ui_pages();
        for (i, u) in urls.iter().cloned().enumerate() {
            if i == urls.len() / 3 {
                asrc.publish(private.clone());
            }
            if i == urls.len() * 5 / 6 {
                asrc.publish(a.clone());
            }
            let ctx = format!("nav={nav} budget {bi} {u}");
            // Someone who reads everything warms A first.
            sa.get(&u, Some(&alice), &[]);
            let na = logged_tools(&pa_log, 0).len();
            let nr = logged_tools(&pr_log, 0).len();
            let pa = sa.get(&u, Some(&ca), &[]);
            let pr = sr.get(&u, Some(&cr), &[]);
            assert_eq!(pa.status, pr.status, "{ctx}");
            assert_eq!(pa.header("location"), pr.header("location"), "{ctx}");
            let (ta, tr) = (
                mask_cursors(&web::mask_csrf(&pa.text())),
                mask_cursors(&web::mask_csrf(&pr.text())),
            );
            assert!(ta == tr, "{ctx}: A and R pages differ\nA: {ta}\nR: {tr}");
            // No raw markup from repository content on either side.
            web::html_tokens(&pa.text());
            let calls = logged_tools(&pa_log, na);
            assert_eq!(calls, logged_tools(&pr_log, nr), "{ctx}: the calls differ");
            // The log is read after the response: the comparison is not
            // vacuous (known pages make known calls).
            let tools: Vec<&str> = calls
                .iter()
                .map(|l| l.split(' ').next().unwrap().trim_matches('"'))
                .collect();
            known += match u.as_str() {
                "/symbol?sym=parseConfig" => {
                    assert_eq!(tools, ["lf_nav_definitions"], "{ctx}");
                    1
                }
                "/symbol?sym=parseConfig&kind=references&repo=h%2Facme%2Fapi" => {
                    assert_eq!(tools, ["lf_nav_references"], "{ctx}");
                    1
                }
                "/symbol?sym=parseConfig&kind=x"
                | "/symbol"
                | "/symbol?sym=parseConfig&in=repo" => {
                    assert!(tools.is_empty(), "{ctx}: {tools:?}");
                    1
                }
                "/file?repo=h%2Facme%2Fapi&path=src%2Fconfig.go" => {
                    assert_eq!(tools.last(), Some(&"lf_nav_outline"), "{ctx}: {tools:?}");
                    assert_eq!(calls_of(&tools, "lf_nav_outline"), 1, "{ctx}");
                    1
                }
                _ => 0,
            };
            // The request's own strings are exempt.
            let asked: String =
                lanternfish_server::web::url::decode_query(u.split_once('?').map_or("", |x| x.1))
                    .unwrap()
                    .into_iter()
                    .map(|(k, v)| format!("{k}={v}\n"))
                    .collect();
            let text = web::page_text(&pa.text());
            for t in TAINT {
                if !asked.contains(t) {
                    assert!(!text.contains(t), "{ctx}: leaks {t:?}:\n{text}");
                }
            }
            // The next pages (D47 item 3), followed on both sides by the
            // links each side's page gives: plain links, no JavaScript.
            let (mut xa, mut xr) = (pa.text(), pr.text());
            // After the call-log checks above, which read the first page's.
            for page in 2..=4 {
                let (Some(na), Some(nr)) = (next_link(&xa), next_link(&xr)) else {
                    break;
                };
                let (la0, lr0) = (
                    logged_tools(&pa_log, 0).len(),
                    logged_tools(&pr_log, 0).len(),
                );
                let (qa, qr) = (sa.get(&na, Some(&ca), &[]), sr.get(&nr, Some(&cr), &[]));
                let calls = logged_tools(&pa_log, la0);
                assert_eq!(calls, logged_tools(&pr_log, lr0), "{ctx} page {page}");
                assert_eq!(calls.len(), 1, "{ctx} page {page}: {calls:?}");
                assert_eq!(qa.status, 200, "{ctx} page {page}");
                assert_eq!(qr.status, 200, "{ctx} page {page}");
                let (ta, tr) = (
                    mask_cursors(&web::mask_csrf(&qa.text())),
                    mask_cursors(&web::mask_csrf(&qr.text())),
                );
                assert!(
                    ta == tr,
                    "{ctx} page {page}: A and R pages differ\nA: {ta}\nR: {tr}"
                );
                let text = web::page_text(&qa.text());
                for t in TAINT {
                    assert!(!text.contains(t), "{ctx} page {page}: leaks {t:?}");
                }
                (xa, xr) = (qa.text(), qr.text());
                next_pages += 1;
            }
            pages += 1;
        }
    }
    assert_eq!(
        known,
        6 * budget_configs().len(),
        "every known page was checked"
    );
    assert!(next_pages > 0, "no next page was followed");
    pages
}

/// Replace every `cursor=lfc1.…` in a page by `cursor=C` (cursors are
/// random per lease, like snapshot tokens).
fn mask_cursors(html: &str) -> String {
    let pat = "cursor=lfc1.";
    let mut out = String::new();
    let mut rest = html;
    while let Some(i) = rest.find(pat) {
        out.push_str(&rest[..i]);
        out.push_str("cursor=C");
        rest = &rest[i + pat.len() + 22..];
    }
    out.push_str(rest);
    out
}

/// The `rel="next"` link of a page, unescaped.
fn next_link(html: &str) -> Option<String> {
    let pat = "<a rel=\"next\" href=\"";
    let i = html.find(pat)? + pat.len();
    let e = html[i..].find('"')?;
    Some(html[i..i + e].replace("&amp;", "&"))
}

#[test]
fn ui_nav_pages_a_equal_r() {
    assert!(ui_differential(true) > 0);
}

#[test]
fn ui_nav_pages_a_equal_r_when_nav_is_unavailable() {
    assert!(ui_differential(false) > 0);
}
