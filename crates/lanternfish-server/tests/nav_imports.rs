//! Import-aware labels on the `lf_nav_*` tools: with `from`, every row
//! says whether its file imports that module, from the file's own import
//! table. The label never drops a row: counts cover every row, and a file
//! whose table is not complete is `unknown`, never `not_imported`.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/corpus.rs"]
mod corpus;

use std::sync::{Arc, OnceLock};

use corpus::{RepoSpec, make_corpus};
use lanternfish_core::Engine;
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::AllVisible;
use serde_json::{Value, json};

fn specs() -> Vec<RepoSpec> {
    let f = |p: &'static str, s: &str| (p, s.to_string());
    vec![(
        "h/acme/app",
        "main",
        vec![(
            "main",
            vec![
                f(
                    "go/uses.go",
                    "package a\n\nimport \"example.com/lib/codec\"\n\nfunc f() { codec.NewDecoder() }\n",
                ),
                f(
                    "go/other.go",
                    "package a\n\nimport \"encoding/json\"\n\nfunc g() { json.NewDecoder() }\n",
                ),
                f(
                    "go/broken.go",
                    "package a\n\nimport \"example.com/lib/codec\"\n\nfunc ( { NewDecoder ) ]]] {{\n",
                ),
                f(
                    "js/named.js",
                    "import { NewDecoder } from \"example.com/lib/codec\";\nNewDecoder();\n",
                ),
                f(
                    "js/dynamic.js",
                    "import x from \"other\";\nconst c = require(name);\nc.NewDecoder();\n",
                ),
                f(
                    "js/dynamic_named.js",
                    "import c from \"example.com/lib/codec\";\nrequire(name);\nc.NewDecoder();\n",
                ),
                f(
                    "py/member.py",
                    "from lib import codec\n\ncodec.NewDecoder()\n",
                ),
                f(
                    "py/sub.py",
                    "import lib.codec.fast\n\nlib.codec.NewDecoder()\n",
                ),
                f("py/none.py", "import json\n\njson.NewDecoder()\n"),
                f(
                    "java/A.java",
                    "import lib.codec.Reader;\n\nclass A { void f() { Reader.NewDecoder(); } }\n",
                ),
                f("rs/lib.rs", "fn main() { NewDecoder(); }\n"),
                // Review cases: each of these files does load the module
                // asked for, in its language's own terms.
                f(
                    "r/wild.java",
                    "import lib.codec.*;\n\nclass W { void f() { rvSym(); } }\n",
                ),
                f(
                    "r/nested.java",
                    "import lib.codec.Reader.Inner;\n\nclass N { void f() { rvSym(); } }\n",
                ),
                f(
                    "r/stat.java",
                    "import static lib.codec.Reader.make;\n\nclass S { void f() { rvSym(); } }\n",
                ),
                f(
                    "r/other.java",
                    "import lib.codecs.Reader;\n\nclass O { void f() { rvSym(); } }\n",
                ),
                f("r/deep.py", "from lib.codec.fast import x\n\nrvSym()\n"),
                f("r/star.py", "from lib import *\n\nrvSym()\n"),
                f("r/rel.py", "from . import codec\n\nrvSym()\n"),
                f("r/abs.py", "import libx.codec\n\nrvSym()\n"),
                f("r/sub.js", "import m from \"lodash/map\";\nrvSym();\n"),
                f("r/node.js", "import fs from \"node:fs\";\nrvSym();\n"),
                f("r/rel.js", "import c from \"./codec.js\";\nrvSym();\n"),
                f("r/reexp.js", "export * from \"lodash\";\nrvSym();\n"),
                f("r/none.js", "import x from \"lodashx\";\nrvSym();\n"),
                f("docs/notes.md", "Call NewDecoder first.\n"),
            ],
        )],
    )]
}

fn snap() -> &'static Arc<dyn IndexSnapshot> {
    static F: OnceLock<(tempfile::TempDir, Arc<dyn IndexSnapshot>)> = OnceLock::new();
    &F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = make_corpus(&dir.path().join("mirrors"), "navimp", specs());
        let nb = NavBuild::in_process();
        let scheme = nb.scheme();
        let idx = dir.path().join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2()
            .with_nav(nb)
            .index(&m, &idx)
            .unwrap();
        let s = SpikeSnapshot::open(&m, &idx, 1)
            .unwrap()
            .with_nav(scheme)
            .unwrap();
        assert!(s.nav_available());
        (dir, Arc::new(s) as Arc<dyn IndexSnapshot>)
    })
    .1
}

fn core() -> &'static Core {
    static C: OnceLock<Core> = OnceLock::new();
    C.get_or_init(make_core)
}

fn make_core() -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(snap().clone())),
        Arc::new(AllVisible::new(ManualClock::fixed().now())),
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

fn call(args: Value) -> Value {
    match tools::call(
        core(),
        &Principal::user("alice"),
        "lf_nav_references",
        &args,
        CancelToken::new(),
    ) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

/// `path -> import` over the rows.
fn labels(v: &Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = v["ok"]["results"]["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| {
            (
                r["path"].as_str().unwrap().to_string(),
                r["import"].as_str().unwrap_or("<absent>").to_string(),
            )
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

fn want(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

#[test]
fn without_from_no_row_carries_an_import_label() {
    let v = call(json!({"symbol": "NewDecoder"}));
    assert!(labels(&v).iter().all(|(_, l)| l == "<absent>"), "{v}");
    let r = &v["ok"]["results"];
    assert!(r.get("from").is_none() && r["counts"].get("by_import").is_none());
    let text = v["text"].as_str().unwrap();
    assert!(
        !text.contains("imported") && !text.contains("imports of "),
        "{v}"
    );
}

#[test]
fn rows_are_labelled_by_the_files_own_imports() {
    let v = call(json!({"symbol": "NewDecoder", "from": "example.com/lib/codec"}));
    assert_eq!(
        labels(&v),
        want(&[
            // No grammar, so no table.
            ("docs/notes.md", "unknown"),
            // Parse errors: the table is not complete, though the import
            // is there to read.
            ("go/broken.go", "unknown"),
            ("go/other.go", "not_imported"),
            ("go/uses.go", "imported"),
            // The module was written out of sight of the table.
            ("java/A.java", "not_imported"),
            // `require(`: an import that is listed counts, a missing one
            // does not prove absence.
            ("js/dynamic.js", "unknown"),
            ("js/dynamic_named.js", "imported"),
            ("js/named.js", "imported"),
            ("py/member.py", "not_imported"),
            ("py/none.py", "not_imported"),
            ("py/sub.py", "not_imported"),
            // A grammar without import extraction.
            ("rs/lib.rs", "unknown"),
        ])
    );
    let r = &v["ok"]["results"];
    assert_eq!(r["from"], "example.com/lib/codec");
    let c = &r["counts"];
    // Every row is counted and returned: the label filters nothing.
    assert_eq!(c["rows"], c["selected"]);
    assert_eq!(c["rows"], c["returned"]);
    let by = &c["by_import"];
    assert_eq!(
        by["imported"].as_u64().unwrap()
            + by["not_imported"].as_u64().unwrap()
            + by["unknown"].as_u64().unwrap(),
        c["rows"].as_u64().unwrap()
    );
    // js/named.js has two occurrences, the others one each.
    assert_eq!(by["imported"], 4, "{by}");
    assert_eq!(by["unknown"], 4, "{by}");
    let text = v["text"].as_str().unwrap();
    assert!(text.contains("go/uses.go:5:"), "{text}");
    assert!(
        text.lines()
            .any(|l| l.contains("go/uses.go:5:") && l.contains("code imported]")),
        "{text}"
    );
    assert!(
        text.contains("imports of example.com/lib/codec: imported 4, not_imported 5, unknown 4"),
        "{text}"
    );
}

#[test]
fn a_member_or_a_submodule_import_counts_where_the_language_means_it() {
    // Python `from lib import codec` and `import lib.codec.fast` both load
    // `lib.codec`.
    let v = call(json!({"symbol": "NewDecoder", "from": "lib.codec", "path": "py/**"}));
    assert_eq!(
        labels(&v),
        want(&[
            ("py/member.py", "imported"),
            ("py/none.py", "not_imported"),
            ("py/sub.py", "imported"),
        ])
    );
    // Java `import lib.codec.Reader;` imports the class and is in the
    // package.
    for from in ["lib.codec.Reader", "lib.codec"] {
        let v = call(json!({"symbol": "NewDecoder", "from": from, "path": "java/**"}));
        assert_eq!(labels(&v), want(&[("java/A.java", "imported")]), "{from}");
    }
    // A prefix that is not a whole component is not the module.
    let v = call(json!({"symbol": "NewDecoder", "from": "lib.cod", "path": "{py,java}/**"}));
    assert!(labels(&v).iter().all(|(_, l)| l == "not_imported"), "{v}");
    let v = call(json!({"symbol": "NewDecoder", "from": "example.com/lib", "path": "go/uses.go"}));
    assert_eq!(labels(&v), want(&[("go/uses.go", "not_imported")]));
}

#[test]
fn the_imports_filter_is_explicit_and_counts_still_cover_every_row() {
    let all = call(json!({"symbol": "NewDecoder", "from": "example.com/lib/codec"}));
    let v = call(
        json!({"symbol": "NewDecoder", "from": "example.com/lib/codec",
                        "imports": ["imported", "unknown"]}),
    );
    let c = &v["ok"]["results"]["counts"];
    assert_eq!(c["rows"], all["ok"]["results"]["counts"]["rows"]);
    assert_eq!(c["by_import"], all["ok"]["results"]["counts"]["by_import"]);
    assert_eq!(c["selected"], 8);
    assert_eq!(c["returned"], 8);
    assert!(labels(&v).iter().all(|(_, l)| l != "not_imported"), "{v}");
    assert_eq!(
        v["ok"]["results"]["imports_filter"],
        json!(["imported", "unknown"])
    );
    assert!(
        v["text"].as_str().unwrap().contains("8 pass the filters"),
        "{v}"
    );
}

#[test]
fn bad_arguments_are_refused() {
    for (args, want) in [
        (
            json!({"symbol": "x", "imports": ["imported"]}),
            "imports needs from",
        ),
        (json!({"symbol": "x", "from": ""}), "from is empty"),
        (json!({"symbol": "x", "from": "a b"}), "from has whitespace"),
        (
            json!({"symbol": "x", "from": "a", "imports": []}),
            "imports is empty",
        ),
        (
            json!({"symbol": "x", "from": "m".repeat(300)}),
            "from is over",
        ),
    ] {
        let v = call(args.clone());
        assert_eq!(v["err"]["error"]["code"], "invalid_argument", "{args}: {v}");
        assert!(v["text"].as_str().unwrap().contains(want), "{args}: {v}");
    }
}

#[test]
fn a_cursor_is_bound_to_from_and_the_filter() {
    let a = json!({"symbol": "NewDecoder", "from": "example.com/lib/codec", "limit": 2});
    let p1 = call(a.clone());
    let cur = p1["ok"]["results"]["cursor"]
        .as_str()
        .expect("a cursor")
        .to_string();
    let mut same = a.clone();
    same["cursor"] = json!(cur);
    let p2 = call(same);
    assert_eq!(p2["ok"]["results"]["counts"]["before"], 2, "{p2}");
    for other in [
        json!({"symbol": "NewDecoder", "from": "encoding/json", "limit": 2, "cursor": cur}),
        json!({"symbol": "NewDecoder", "limit": 2, "cursor": cur}),
        json!({"symbol": "NewDecoder", "from": "example.com/lib/codec",
               "imports": ["imported"], "limit": 2, "cursor": cur}),
    ] {
        let v = call(other.clone());
        assert!(v.get("err").is_some(), "{other}: {v}");
    }
}

#[test]
fn a_file_that_loads_the_module_in_its_languages_terms_is_never_not_imported() {
    let of = |from: &str, path: &str| {
        let v = call(json!({"symbol": "rvSym", "from": from, "path": path}));
        let l = labels(&v);
        assert_eq!(l.len(), 1, "{from} {path}: {v}");
        l[0].1.clone()
    };
    for (from, path, want) in [
        // Java: a wildcard import of the package brings the class; an
        // import of something inside the package or class names it.
        ("lib.codec.Reader", "r/wild.java", "imported"),
        ("lib.codec", "r/wild.java", "imported"),
        ("lib.codec", "r/nested.java", "imported"),
        ("lib.codec.Reader", "r/nested.java", "imported"),
        ("lib.codec", "r/stat.java", "imported"),
        ("lib.codec.Reader", "r/stat.java", "imported"),
        ("lib.codec", "r/other.java", "not_imported"),
        ("lib.cod", "r/wild.java", "not_imported"),
        // Python: a from-import of a submodule loads its parents; a star
        // import may bring a submodule.
        ("lib.codec", "r/deep.py", "imported"),
        ("lib", "r/deep.py", "imported"),
        ("lib.codec", "r/star.py", "imported"),
        ("lib.codec", "r/abs.py", "not_imported"),
        // A relative import names a module this file cannot spell out:
        // a miss is not known to be one.
        ("lib.codec", "r/rel.py", "unknown"),
        ("lodash", "r/rel.js", "unknown"),
        ("./codec.js", "r/rel.js", "imported"),
        // JavaScript: a subpath of a package, the node: prefix, a
        // re-export.
        ("lodash", "r/sub.js", "imported"),
        ("lodash/map", "r/sub.js", "imported"),
        ("fs", "r/node.js", "imported"),
        ("node:fs", "r/node.js", "imported"),
        ("lodash", "r/reexp.js", "imported"),
        ("lodash", "r/none.js", "not_imported"),
        ("lod", "r/sub.js", "not_imported"),
    ] {
        assert_eq!(of(from, path), want, "from {from} in {path}");
    }
}

#[test]
fn a_filtered_answer_pages_to_its_end() {
    let a = json!({"symbol": "NewDecoder", "from": "example.com/lib/codec",
                   "imports": ["imported", "unknown"], "limit": 3});
    let mut seen = Vec::new();
    let mut args = a.clone();
    for _ in 0..10 {
        let v = call(args.clone());
        let r = &v["ok"]["results"];
        for row in r["results"].as_array().unwrap() {
            seen.push((
                row["path"].as_str().unwrap().to_string(),
                row["line"].as_u64().unwrap(),
                row["col_start"].as_u64().unwrap(),
            ));
        }
        match r["cursor"].as_str() {
            Some(c) => {
                args = a.clone();
                args["cursor"] = json!(c);
            }
            None => break,
        }
    }
    let n = seen.len();
    seen.sort();
    seen.dedup();
    assert_eq!((n, seen.len()), (8, 8), "{seen:?}");
}
