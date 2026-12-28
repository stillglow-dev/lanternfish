//! Golden extraction tests (docs/design/nav.md §9.1).
//!
//! Each file under `tests/golden/<grammar>/` is extracted and rendered
//! (status, defs with kind and position, comment and string spans, error
//! regions, the import table); the rendering must equal `<file>.expected`. Set
//! `LANTERNFISH_NAV_BLESS=1` to rewrite the expected files, then review the
//! diff by hand.
//!
//! `supplement_closes_every_probe_gap` pairs each supplement form with the
//! stock query alone, which must miss it: that shows every supplement
//! pattern is load-bearing (design §2 F13).

use std::path::{Path, PathBuf};

use lanternfish_nav::extract::extract_with_query;
use lanternfish_nav::queries::compile;
use lanternfish_nav::{Grammar, NavLimits, NavRecord, Status, extract, grammar_of};

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn pos(content: &[u8], at: u32) -> String {
    let at = at as usize;
    let line = content[..at].iter().filter(|&&b| b == b'\n').count() + 1;
    let col = at
        - content[..at]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1)
        + 1;
    format!("{line}:{col}")
}

fn snippet(content: &[u8], start: u32, len: u32) -> String {
    let s = &content[start as usize..(start + len) as usize];
    let text = String::from_utf8_lossy(s);
    let mut out: String = text.chars().take(40).collect();
    if text.chars().count() > 40 {
        out.push('…');
    }
    format!("{out:?}")
}

fn render(r: &NavRecord, content: &[u8]) -> String {
    let mut s = format!(
        "status {} has_errors {}\n",
        r.status.reason().unwrap_or("ok"),
        r.has_errors
    );
    for d in &r.defs {
        s += &format!(
            "def {} {} {}\n",
            d.kind.name(),
            String::from_utf8_lossy(&content[d.start as usize..(d.start + d.len) as usize]),
            pos(content, d.start)
        );
    }
    for n in &r.noncode {
        s += &format!(
            "{} {}-{} {}\n",
            n.class.name(),
            pos(content, n.start),
            pos(content, n.start + n.len),
            snippet(content, n.start, n.len)
        );
    }
    for e in &r.errors {
        s += &format!(
            "error {}-{}\n",
            pos(content, e.start),
            pos(content, e.start + e.len)
        );
    }
    let text =
        |sp: &lanternfish_nav::imports::Span| String::from_utf8_lossy(sp.of(content)).into_owned();
    s += &format!("imports {:?}\n", r.imports.status);
    for i in &r.imports.items {
        let member = i
            .member
            .as_ref()
            .map_or(String::new(), |m| format!(" {}", text(m)));
        let local = match &i.local {
            lanternfish_nav::Local::Named(sp) => text(sp),
            lanternfish_nav::Local::Implicit => "<implicit>".into(),
            lanternfish_nav::Local::Wildcard => "<*>".into(),
            lanternfish_nav::Local::Unbound => "<none>".into(),
        };
        s += &format!(
            "import {}{member} -> {local} {}\n",
            text(&i.module),
            pos(content, i.module.start)
        );
    }
    s
}

fn golden_files() -> Vec<(Grammar, PathBuf)> {
    let mut v = Vec::new();
    for g in Grammar::ALL {
        let dir = golden_dir().join(g.name());
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x != "expected"))
            .collect();
        files.sort();
        assert!(!files.is_empty(), "no golden files for {g}");
        for f in files {
            assert_eq!(grammar_of(&f.to_string_lossy()), Some(g), "{}", f.display());
            v.push((g, f));
        }
    }
    v
}

#[test]
fn golden_extraction() {
    let bless = std::env::var_os("LANTERNFISH_NAV_BLESS").is_some();
    let mut failures = Vec::new();
    for (g, f) in golden_files() {
        let content = std::fs::read(&f).unwrap();
        let r = extract(g, &content, &NavLimits::default()).record;
        r.validate(content.len() as u64).unwrap();
        let got = render(&r, &content);
        let exp_path = PathBuf::from(format!("{}.expected", f.display()));
        if bless {
            std::fs::write(&exp_path, &got).unwrap();
            continue;
        }
        let want = std::fs::read_to_string(&exp_path).unwrap_or_else(|e| {
            panic!(
                "{}: {e} (bless with LANTERNFISH_NAV_BLESS=1)",
                exp_path.display()
            )
        });
        if got != want {
            failures.push(format!("{}:\n--- want\n{want}--- got\n{got}", f.display()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Every error fixture parses with errors, keeps the defs outside the error
/// region and drops the broken one.
#[test]
fn error_fixtures_have_whole_line_regions() {
    for (g, f) in golden_files() {
        if !f
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .eq_ignore_ascii_case("error")
        {
            continue;
        }
        let content = std::fs::read(&f).unwrap();
        let r = extract(g, &content, &NavLimits::default()).record;
        assert_eq!(r.status, Status::Ok, "{g}");
        assert!(r.has_errors && !r.errors.is_empty(), "{g}: no error region");
        let names: Vec<String> = r
            .defs
            .iter()
            .map(|d| {
                String::from_utf8_lossy(&content[d.start as usize..(d.start + d.len) as usize])
                    .to_lowercase()
            })
            .collect();
        assert!(names.iter().any(|n| n == "good"), "{g}: {names:?}");
        assert!(names.iter().all(|n| n != "broken"), "{g}: {names:?}");
    }
}

/// The definition forms the stock tags queries miss (design §2 F13 and the
/// §4.2 list), per grammar: the full query finds each with this kind, the
/// crate's own `TAGS_QUERY` alone finds no def with that name.
#[test]
fn supplement_closes_every_probe_gap() {
    type Gap = (
        Grammar,
        &'static str,
        &'static [(&'static str, &'static str)],
    );
    let gaps: &[Gap] = &[
        (
            Grammar::Rust,
            "rust/defs.rs",
            &[
                ("MAX", "constant"),
                ("GLOBAL", "variable"),
                ("Fast", "constant"),
                ("Slow", "constant"),
                ("name", "field"),
                ("port", "field"),
                ("get", "method"),
                ("Item", "type"),
            ],
        ),
        (
            Grammar::Go,
            "go/defs.go",
            &[
                ("Global", "variable"),
                ("a", "variable"),
                ("b", "variable"),
                ("Max", "constant"),
                ("X", "constant"),
                ("Y", "constant"),
                ("Name", "field"),
                ("port", "field"),
                ("Get", "method"),
                ("Alias", "type"),
            ],
        ),
        (
            Grammar::Java,
            "java/Defs.java",
            &[
                ("count", "field"),
                ("NAME", "field"),
                ("OTHER", "field"),
                ("SIZE", "constant"),
                ("Mode", "enum"),
                ("FAST", "constant"),
                ("SLOW", "constant"),
                ("Point", "class"),
                ("Marker", "interface"),
                ("value", "method"),
            ],
        ),
        (
            Grammar::JavaScript,
            "javascript/defs.js",
            &[
                ("count", "field"),
                ("plain", "variable"),
                ("old", "variable"),
                ("tpl", "variable"),
            ],
        ),
        (
            Grammar::TypeScript,
            "typescript/defs.ts",
            &[
                ("foo", "function"),
                ("Impl", "class"),
                ("Color", "enum"),
                ("Red", "constant"),
                ("Green", "constant"),
                ("Alias", "type"),
                ("field", "field"),
                ("area", "field"),
                ("NS", "module"),
                ("arrow", "function"),
                ("plain", "variable"),
            ],
        ),
        (
            Grammar::Tsx,
            "tsx/defs.tsx",
            &[
                ("foo", "function"),
                ("title", "field"),
                ("View", "function"),
                ("Color", "enum"),
                ("Red", "constant"),
                ("Alias", "type"),
            ],
        ),
        (
            Grammar::Python,
            "python/defs.py",
            &[
                ("first", "variable"),
                ("second", "variable"),
                ("name", "field"),
                ("a", "field"),
                ("b", "field"),
            ],
        ),
        (
            Grammar::C,
            "c/defs.c",
            &[
                ("MAX", "macro"),
                ("SQUARE", "macro"),
                ("global", "variable"),
                ("initialized", "variable"),
                ("name", "variable"),
                ("table", "variable"),
                ("guarded", "variable"),
                ("x", "field"),
                ("ptr", "field"),
                ("buf", "field"),
                ("bits", "class"),
                ("FAST", "constant"),
                ("SLOW", "constant"),
            ],
        ),
        (
            Grammar::Cpp,
            "cpp/defs.cpp",
            &[
                ("MAX", "macro"),
                ("ns", "module"),
                ("counter", "variable"),
                ("size", "field"),
                ("Name", "type"),
                ("x", "field"),
                ("Fast", "constant"),
                ("Slow", "constant"),
                // C++17 nested namespace, nested and templated qualifiers.
                // (The destructors share their class's name, which stock
                // finds as a class; `defs.cpp.expected` pins them.)
                ("outer", "module"),
                ("inner", "module"),
                ("deep", "method"),
                ("reset", "method"),
                ("put", "method"),
            ],
        ),
    ];
    let limits = NavLimits::default();
    for &(g, file, forms) in gaps {
        let content = std::fs::read(golden_dir().join(file)).unwrap();
        let own_stock = match g {
            Grammar::Rust => tree_sitter_rust::TAGS_QUERY,
            Grammar::Go => tree_sitter_go::TAGS_QUERY,
            Grammar::Java => tree_sitter_java::TAGS_QUERY,
            Grammar::JavaScript => tree_sitter_javascript::TAGS_QUERY,
            Grammar::TypeScript | Grammar::Tsx => tree_sitter_typescript::TAGS_QUERY,
            Grammar::Python => tree_sitter_python::TAGS_QUERY,
            Grammar::C => tree_sitter_c::TAGS_QUERY,
            Grammar::Cpp => tree_sitter_cpp::TAGS_QUERY,
        };
        let stock = compile(g, own_stock).unwrap();
        let full = extract(g, &content, &limits).record;
        let only = extract_with_query(g, &content, &limits, &stock).record;
        let defs = |r: &NavRecord| -> Vec<(String, &'static str)> {
            r.defs
                .iter()
                .map(|d| {
                    (
                        String::from_utf8_lossy(
                            &content[d.start as usize..(d.start + d.len) as usize],
                        )
                        .into_owned(),
                        d.kind.name(),
                    )
                })
                .collect()
        };
        let (full, only) = (defs(&full), defs(&only));
        for &(name, kind) in forms {
            assert!(
                full.iter().any(|(n, k)| n == name && *k == kind),
                "{g}: full query lacks {name} {kind}: {full:?}"
            );
            assert!(
                only.iter().all(|(n, _)| n != name),
                "{g}: stock alone already finds {name}, so the gap claim is wrong: {only:?}"
            );
        }
    }
}

/// Ignoring the stock directives changes no definition capture: every
/// stock pattern with a directive yields the same defs with the directive
/// lines removed from the query text.
#[test]
fn ignoring_directives_changes_no_capture() {
    let limits = NavLimits::default();
    for (g, f) in golden_files() {
        let src = lanternfish_nav::queries::query_source(g, true);
        let stripped: String = src
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("(#strip!")
                    || t.starts_with("(#set-adjacent!")
                    || t.starts_with("(#select-adjacent!"))
            })
            .map(|l| format!("{l}\n"))
            .collect();
        if stripped.len() + 1 >= src.len() {
            continue; // no directives in this grammar's queries
        }
        let content = std::fs::read(&f).unwrap();
        let with = compile(g, &src).unwrap();
        let without = compile(g, &stripped).unwrap();
        assert_eq!(
            extract_with_query(g, &content, &limits, &with).record,
            extract_with_query(g, &content, &limits, &without).record,
            "{g} {}",
            f.display()
        );
    }
}

/// Text predicates are applied by the cursor (design F19): the JavaScript
/// stock `#not-eq? @name "constructor"` keeps `constructor` out of the
/// method defs, and `#not-match? @name "^(require)$"` is a reference
/// pattern (ignored either way). `#eq?` and `#any-of?` with our own
/// patterns.
#[test]
fn text_predicates_are_applied() {
    let content = std::fs::read(golden_dir().join("javascript/defs.js")).unwrap();
    let r = extract(Grammar::JavaScript, &content, &NavLimits::default()).record;
    let names: Vec<&[u8]> = r
        .defs
        .iter()
        .map(|d| &content[d.start as usize..(d.start + d.len) as usize])
        .collect();
    assert!(names.contains(&&b"method"[..]));
    assert!(!names.contains(&&b"constructor"[..]), "#not-eq? ignored");
    let src = b"fn keep() {}\nfn drop_me() {}\nfn also() {}\n";
    let limits = NavLimits::default();
    for (q, want) in [
        (
            r#"((function_item name: (identifier) @name) @definition.function (#eq? @name "keep"))"#,
            vec!["keep"],
        ),
        (
            r#"((function_item name: (identifier) @name) @definition.function (#any-of? @name "keep" "also"))"#,
            vec!["keep", "also"],
        ),
        (
            r#"((function_item name: (identifier) @name) @definition.function (#match? @name "^dr"))"#,
            vec!["drop_me"],
        ),
    ] {
        let dq = compile(Grammar::Rust, q).unwrap();
        let r = extract_with_query(Grammar::Rust, src, &limits, &dq).record;
        let got: Vec<&str> = r
            .defs
            .iter()
            .map(|d| {
                std::str::from_utf8(&src[d.start as usize..(d.start + d.len) as usize]).unwrap()
            })
            .collect();
        assert_eq!(got, want, "{q}");
    }
}
