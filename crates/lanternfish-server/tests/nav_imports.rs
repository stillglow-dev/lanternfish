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

/// Files that each hold the symbol `fpSym` once, a module asked for and
/// the label: `(path, content, from, label)`. A path may come again with
/// another `from`; its content is then empty here.
const FP: &[(&str, &str, &str, &str)] = &[
    // An imported parent of the module: it is reached through it.
    (
        "fp/join.py",
        "import os\n\nx = os.path.join(fpSym)\n",
        "os.path",
        "unknown",
    ),
    (
        "fp/np.py",
        "import numpy as np\n\nnp.linalg.fpSym()\n",
        "numpy.linalg",
        "unknown",
    ),
    ("fp/np.py", "", "numpyx.linalg", "not_imported"),
    (
        "fp/up.py",
        "from json import JSONDecoder\n\nfpSym()\n",
        "json.decoder",
        "unknown",
    ),
    ("fp/up.py", "", "xml.dom", "not_imported"),
    (
        "fp/pkg/rel.py",
        "from . import a\n\na.b.fpSym()\n",
        "fp.pkg.a.b",
        "unknown",
    ),
    ("fp/pkg/rel.py", "", "pkg.other.b", "unknown"),
    ("fp/pkg/rel.py", "", "json.decoder", "not_imported"),
    (
        "fp/Outer.java",
        "import a.b.C;\n\nclass O { C.Inner fpSym; }\n",
        "a.b.C.Inner",
        "unknown",
    ),
    ("fp/Outer.java", "", "a.b.D", "not_imported"),
    (
        "fp/parent.js",
        "import _ from \"lodash\";\n_.fpSym();\n",
        "lodash/map",
        "unknown",
    ),
    (
        "fp/ext.js",
        "import m from \"lodash/map.js\";\nm.fpSym();\n",
        "lodash/map",
        "unknown",
    ),
    ("fp/ext.js", "", "lodash/fp", "not_imported"),
    (
        "fp/index.ts",
        "import m from \"lodash/map/index\";\nm.fpSym();\n",
        "lodash/map",
        "imported",
    ),
    (
        "fp/re.rs",
        "use codec::Stream;\n\nfn f() { fpSym(); }\n",
        "codec::stream",
        "unknown",
    ),
    // `core` and `alloc` are `std` under another name, and the prelude
    // needs no import.
    (
        "fp/core.rs",
        "use core::cell::Cell;\n\nfn f() { fpSym(); }\n",
        "std::cell",
        "unknown",
    ),
    ("fp/core.rs", "", "std::vec", "unknown"),
    ("fp/core.rs", "", "tokio::sync", "not_imported"),
    // The path in full, with no import.
    (
        "fp/full.rs",
        "fn f() { std::fs::read(fpSym); }\n",
        "std::fs",
        "unknown",
    ),
    ("fp/full.rs", "", "::std::fs", "unknown"),
    ("fp/full.rs", "", "std::f", "not_imported"),
    ("fp/full.rs", "", "std", "unknown"),
    (
        "fp/crate.rs",
        "fn f() { serde::fpSym(); }\n",
        "serde",
        "unknown",
    ),
    ("fp/crate.rs", "", "serd", "not_imported"),
    (
        "fp/blank.rs",
        "fn f() { tokio ::\n    fs::read(fpSym); }\n",
        "tokio::fs",
        "unknown",
    ),
    (
        "fp/Full.java",
        "class F { java.util.concurrent.Future fpSym; }\n",
        "java.util.concurrent",
        "unknown",
    ),
    ("fp/Full.java", "", "java.util.conc", "not_imported"),
    ("fp/Full.java", "", "java.lang", "unknown"),
    ("fp/Full.java", "", "java.lang.Thread", "unknown"),
    ("fp/Full.java", "", "java.language", "not_imported"),
    // The package clause: the file is of the package, wherever it is.
    (
        "fp/Pkg.java",
        "package lib.codec;\n\nclass P { Reader fpSym; }\n",
        "lib.codec.Reader",
        "unknown",
    ),
    ("fp/Pkg.java", "", "lib.codecs.Reader", "not_imported"),
    (
        "fp/text.py",
        "def f(x: \"a.b.C\"):\n    fpSym(x)\n",
        "a.b",
        "unknown",
    ),
    ("fp/text.py", "", "a.b.D", "not_imported"),
    ("fp/text.py", "", "builtins", "unknown"),
    (
        "fp/decl.ts",
        "declare module \"express\" { interface R { fpSym: string } }\n",
        "express",
        "unknown",
    ),
    ("fp/decl.ts", "", "expres", "not_imported"),
    // A module of the file's own crate.
    (
        "fp/a/src/lib.rs",
        "mod codec;\nuse codec::X;\n\nfn f() { fpSym(); }\n",
        "mycrate::codec",
        "unknown",
    ),
    ("fp/a/src/lib.rs", "", "mycrate::frame", "not_imported"),
    (
        "fp/b/src/lib.rs",
        "mod codec;\n\nfn f() { codec::fpSym(); }\n",
        "mycrate::codec",
        "unknown",
    ),
    (
        "fp/c/src/lib.rs",
        "fn f() { crate::codec::fpSym(); }\n",
        "mycrate::codec",
        "unknown",
    ),
    // There `codec` is what the import says it is.
    (
        "fp/d/src/lib.rs",
        "use other::codec;\n\nfn f() { codec::fpSym(); }\n",
        "mycrate::codec",
        "not_imported",
    ),
    (
        "fp/my-crate/src/codec.rs",
        "fn fpSym() {}\n",
        "my_crate::codec",
        "in_module",
    ),
    (
        "fp/dir/src/codec.rs",
        "fn fpSym() {}\n",
        "my_crate::codec",
        "unknown",
    ),
    ("fp/dir/src/codec.rs", "", "my_crate::frame", "not_imported"),
    (
        "fp/e/src/lib.rs",
        "fn f() { crate::codec::fpSym(); }\n",
        "codec",
        "unknown",
    ),
    // A raw identifier is its name.
    (
        "fp/raw.rs",
        "use r#gen::X;\n\nfn f() { fpSym(); }\n",
        "gen",
        "imported",
    ),
    ("fp/raw.rs", "", "r#gen", "imported"),
    ("fp/raw.rs", "", "r#gen::X", "imported"),
    // Specifiers that a build maps.
    (
        "fp/at.ts",
        "import c from \"@/codec\";\nc.fpSym();\n",
        "codec",
        "unknown",
    ),
    (
        "fp/tilde.ts",
        "import c from \"~/codec\";\nc.fpSym();\n",
        "codec",
        "unknown",
    ),
    (
        "fp/hash.js",
        "import c from \"#codec\";\nc.fpSym();\n",
        "codec",
        "unknown",
    ),
    (
        "fp/url.js",
        "import c from \"npm:lodash@4\";\nc.fpSym();\n",
        "lodash",
        "unknown",
    ),
    (
        "fp/scoped.ts",
        "import c from \"@scope/codec\";\nc.fpSym();\n",
        "codec",
        "not_imported",
    ),
];

fn specs() -> Vec<RepoSpec> {
    let f = |p: &'static str, s: &str| (p, s.to_string());
    let mut specs = vec![(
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
                // Files inside the module asked for need no import of it.
                f("lib/codec/impl.go", "package codec\n\nfunc inSym() {}\n"),
                f(
                    "lib/codec/sub/deep.go",
                    "package sub\n\nfunc g() { inSym() }\n",
                ),
                f(
                    "other/codec/x.go",
                    "package codec\n\nfunc g() { inSym() }\n",
                ),
                f(
                    "src/main/java/lib/codec/Same.java",
                    "package lib.codec;\n\nclass Same { void f() { inSym(); } }\n",
                ),
                f(
                    "src/main/java/lib/other/Far.java",
                    "package lib.other;\n\nclass Far { void f() { inSym(); } }\n",
                ),
                f("py/lib/codec.py", "def inSym():\n    pass\n"),
                f("py/lib/codec/__init__.py", "import os\n\ninSym()\n"),
                f("py/lib/else.py", "import os\n\ninSym()\n"),
                // Relative Python imports, resolved against the file's place.
                f("py/lib/user.py", "from . import codec\n\nrelSym()\n"),
                f("py/lib/sub/deep.py", "from ..codec import x\n\nrelSym()\n"),
                f("py/lib/sub/near.py", "from .helper import y\n\nrelSym()\n"),
                f("py/lib/sub/star.py", "from . import *\n\nrelSym()\n"),
                f("top.py", "from .... import z\n\nrelSym()\n"),
                f("docs/notes.md", "Call NewDecoder first.\n"),
                // Rust and C: one symbol of their own, `OpenStream`.
                f(
                    "rs/direct.rs",
                    "use codec::stream::OpenStream;\n\nfn f() { OpenStream(); }\n",
                ),
                f(
                    "rs/group.rs",
                    "use codec::{\n    frame::Frame, // not this one\n    stream::{self, OpenStream as Open},\n};\n\nfn f() { stream::OpenStream(); }\n",
                ),
                f(
                    "rs/parent.rs",
                    "use codec::stream;\n\nfn f() { stream::OpenStream(); }\n",
                ),
                f(
                    "rs/glob.rs",
                    "use codec::stream::*;\n\nfn f() { OpenStream(); }\n",
                ),
                f("rs/global.rs", "pub use ::codec::stream::OpenStream;\n"),
                f(
                    "rs/crate_root.rs",
                    "extern crate codec;\n\nfn f() { codec::stream::OpenStream(); }\n",
                ),
                f(
                    "rs/relative.rs",
                    "use crate::codec::stream::OpenStream;\n\nfn f() { OpenStream(); }\n",
                ),
                f(
                    "rs/sibling.rs",
                    "use super::stream::OpenStream;\n\nfn f() { OpenStream(); }\n",
                ),
                f(
                    "rs/near.rs",
                    "use codec::streams::OpenStream;\nuse codecs::stream;\n\nfn f() { OpenStream(); }\n",
                ),
                f("rs/none.rs", "use std::fmt;\n\nfn f() { OpenStream(); }\n"),
                f(
                    "rs/macro.rs",
                    "use std::fmt;\n\nmacro_rules! bring { () => { use codec::stream::OpenStream; } }\n\nfn f() { bring!(); OpenStream(); }\n",
                ),
                f(
                    "c/uses.c",
                    "#include \"codec/stream.h\"\n\nvoid f(void) { OpenStream(); }\n",
                ),
                f(
                    "c/sys.cpp",
                    "#include <codec/stream.h>\nusing namespace codec;\n\nvoid f() { OpenStream(); }\n",
                ),
                f(
                    "c/other.c",
                    "#include \"stream.h\"\n#include \"codec/stream.hpp\"\n\nvoid f(void) { OpenStream(); }\n",
                ),
                f(
                    "c/none.c",
                    "#include \"codec/frame.h\"\n\nvoid f(void) { OpenStream(); }\n",
                ),
                f(
                    "c/macro.c",
                    "#include <stdio.h>\n#include STREAM_H\n\nvoid f(void) { OpenStream(); }\n",
                ),
                f(
                    "c/modules.cpp",
                    "#include <cstdio>\nimport codec.stream;\n\nvoid f() { OpenStream(); }\n",
                ),
            ],
        )],
    )];
    let fp = FP.iter().filter(|(_, src, _, _)| !src.is_empty());
    specs[0].2[0]
        .1
        .extend(fp.map(|(path, src, _, _)| f(path, src)));
    specs
}

#[test]
fn a_file_that_may_reach_the_module_is_never_not_imported() {
    let mut wrong = Vec::new();
    for (path, _, from, want) in FP {
        let v = call(json!({"symbol": "fpSym", "from": from, "path": path}));
        let l = labels(&v);
        assert_eq!(l.len(), 1, "{from} {path}: {v}");
        if l[0].1 != *want {
            wrong.push(format!("{path} from {from}: {}, not {want}", l[0].1));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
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
            // Every `use` was read and there is none.
            ("rs/lib.rs", "not_imported"),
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
            + by["in_module"].as_u64().unwrap()
            + by["unknown"].as_u64().unwrap(),
        c["rows"].as_u64().unwrap()
    );
    // js/named.js has two occurrences, the others one each.
    assert_eq!(by["imported"], 4, "{by}");
    assert_eq!(by["unknown"], 3, "{by}");
    let text = v["text"].as_str().unwrap();
    assert!(text.contains("go/uses.go:5:"), "{text}");
    assert!(
        text.lines()
            .any(|l| l.contains("go/uses.go:5:") && l.contains("code imported]")),
        "{text}"
    );
    assert!(
        text.contains(
            "imports of example.com/lib/codec: imported 4, in_module 0, not_imported 6, unknown 3"
        ),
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
    // A prefix that is not a whole component is not the module. What
    // `from lib import codec` binds may come from any module of `lib`.
    let v = call(json!({"symbol": "NewDecoder", "from": "lib.cod", "path": "{py,java}/**"}));
    assert_eq!(
        labels(&v),
        want(&[
            ("java/A.java", "not_imported"),
            ("py/member.py", "unknown"),
            ("py/none.py", "not_imported"),
            ("py/sub.py", "not_imported"),
        ])
    );
    let v = call(json!({"symbol": "NewDecoder", "from": "example.com/lib", "path": "go/uses.go"}));
    assert_eq!(labels(&v), want(&[("go/uses.go", "not_imported")]));
}

#[test]
fn a_rust_use_counts_for_every_module_on_its_path() {
    let rs = |from: &str| {
        labels(&call(
            json!({"symbol": "OpenStream", "from": from, "path": "rs/**"}),
        ))
    };
    let stream = want(&[
        // `extern crate codec;`: `codec::stream::..` is reachable through
        // it, and whether the file goes that way is not in its imports.
        ("rs/crate_root.rs", "unknown"),
        ("rs/direct.rs", "imported"),
        ("rs/glob.rs", "imported"),
        ("rs/global.rs", "imported"),
        // In a group, over a comment and a line break.
        ("rs/group.rs", "imported"),
        // A macro in the file writes a `use`.
        ("rs/macro.rs", "unknown"),
        // `codec::streams` and `codecs::stream` are other modules.
        ("rs/near.rs", "not_imported"),
        ("rs/none.rs", "not_imported"),
        ("rs/parent.rs", "imported"),
        // `crate::codec::stream` writes `codec::stream` out, which is how
        // a file of the 2015 edition names it.
        ("rs/relative.rs", "unknown"),
        // `super::stream` is `codec::stream` in a file of `codec`: where
        // the file is, the table does not say.
        ("rs/sibling.rs", "unknown"),
    ]);
    assert_eq!(rs("codec::stream"), stream);
    // A leading `::` is not part of the module, on either side.
    assert_eq!(rs("::codec::stream"), stream);
    assert_eq!(
        rs("crate::codec::stream")
            .into_iter()
            .filter(|(_, l)| l == "imported")
            .collect::<Vec<_>>(),
        want(&[("rs/relative.rs", "imported")])
    );
    // The item itself, and the crate.
    assert_eq!(
        rs("codec::stream::OpenStream"),
        want(&[
            ("rs/crate_root.rs", "unknown"),
            ("rs/direct.rs", "imported"),
            // A glob or the parent module may bring it in.
            ("rs/glob.rs", "unknown"),
            ("rs/global.rs", "imported"),
            ("rs/group.rs", "imported"),
            ("rs/macro.rs", "unknown"),
            ("rs/near.rs", "not_imported"),
            ("rs/none.rs", "not_imported"),
            ("rs/parent.rs", "unknown"),
            ("rs/relative.rs", "unknown"),
            ("rs/sibling.rs", "unknown"),
        ])
    );
    // Under the crate's own name, the `crate::` path may be the module,
    // and so may a path that starts at a module the file sees.
    assert_eq!(
        rs("acme::codec::stream"),
        want(&[
            ("rs/crate_root.rs", "unknown"),
            ("rs/direct.rs", "unknown"),
            ("rs/glob.rs", "unknown"),
            ("rs/global.rs", "unknown"),
            ("rs/group.rs", "unknown"),
            ("rs/macro.rs", "unknown"),
            ("rs/near.rs", "not_imported"),
            ("rs/none.rs", "not_imported"),
            ("rs/parent.rs", "unknown"),
            ("rs/relative.rs", "unknown"),
            ("rs/sibling.rs", "unknown"),
        ])
    );
    assert_eq!(
        rs("codec"),
        want(&[
            ("rs/crate_root.rs", "imported"),
            ("rs/direct.rs", "imported"),
            ("rs/glob.rs", "imported"),
            ("rs/global.rs", "imported"),
            ("rs/group.rs", "imported"),
            ("rs/macro.rs", "unknown"),
            ("rs/near.rs", "imported"),
            ("rs/none.rs", "not_imported"),
            ("rs/parent.rs", "imported"),
            // A file of the crate `codec` itself may say `crate::`.
            ("rs/relative.rs", "unknown"),
            ("rs/sibling.rs", "unknown"),
        ])
    );
    // Whole names only.
    for from in ["codec::str", "cod", "codec::stream::Open", "codec::"] {
        let got = rs(from);
        assert!(got.iter().all(|(_, l)| l != "imported"), "{from}: {got:?}");
    }
}

#[test]
fn a_c_include_is_matched_on_its_path_as_written() {
    let v = call(json!({"symbol": "OpenStream", "from": "codec/stream.h", "path": "c/**"}));
    assert_eq!(
        labels(&v),
        want(&[
            // `#include STREAM_H`: a path that is not written there.
            ("c/macro.c", "unknown"),
            // C++ modules are not read.
            ("c/modules.cpp", "unknown"),
            ("c/none.c", "not_imported"),
            // `stream.h` may be the same file, found another way.
            ("c/other.c", "unknown"),
            // Quotes and angle brackets alike.
            ("c/sys.cpp", "imported"),
            ("c/uses.c", "imported"),
        ])
    );
    for from in ["codec", "codec/stream", "<codec/stream.h>", "stream.hpp"] {
        let v = call(json!({"symbol": "OpenStream", "from": from, "path": "c/{uses.c,sys.cpp}"}));
        assert!(labels(&v).iter().all(|(_, l)| l == "not_imported"), "{v}");
    }
    let v = call(json!({"symbol": "OpenStream", "from": "stdio.h", "path": "c/macro.c"}));
    assert_eq!(labels(&v), want(&[("c/macro.c", "imported")]));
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
    assert_eq!(c["selected"], 7);
    assert_eq!(c["returned"], 7);
    assert!(labels(&v).iter().all(|(_, l)| l != "not_imported"), "{v}");
    assert_eq!(
        v["ok"]["results"]["imports_filter"],
        json!(["imported", "unknown"])
    );
    assert!(
        v["text"].as_str().unwrap().contains("7 pass the filters"),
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
        // Bytes, not characters: 129 of two bytes each.
        (
            json!({"symbol": "x", "from": "é".repeat(129)}),
            "from is over 256 bytes",
        ),
        // Characters that show nothing or turn the text around: `from` is
        // printed in the answer.
        (
            json!({"symbol": "x", "from": "a\u{202e}b"}),
            "from has whitespace",
        ),
        (
            json!({"symbol": "x", "from": "a\u{2066}b"}),
            "from has whitespace",
        ),
        (
            json!({"symbol": "x", "from": "a\u{200b}b"}),
            "from has whitespace",
        ),
        (
            json!({"symbol": "x", "from": "\u{feff}ab"}),
            "from has whitespace",
        ),
        (
            json!({"symbol": "x", "from": "a\u{ad}b"}),
            "from has whitespace",
        ),
        (
            json!({"symbol": "x", "from": "a\u{600}b"}),
            "from has whitespace",
        ),
    ] {
        let v = call(args.clone());
        assert_eq!(v["err"]["error"]["code"], "invalid_argument", "{args}: {v}");
        assert!(v["text"].as_str().unwrap().contains(want), "{args}: {v}");
    }
}

#[test]
fn the_bound_of_from_is_the_same_in_the_schema_and_the_code() {
    let v = call(json!({"symbol": "NewDecoder", "from": "é".repeat(128)}));
    assert!(v.get("ok").is_some(), "256 bytes are accepted: {v}");
    for d in core().toolset().definitions() {
        let from = &d["inputSchema"]["properties"]["from"];
        if from.is_null() {
            continue;
        }
        // A schema counts characters: no `maxLength` says what the code does.
        assert!(from.get("maxLength").is_none(), "{from}");
        let text = from["description"].as_str().unwrap();
        assert!(text.contains("at most 256 bytes"), "{text}");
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
        ("lib.codec", "r/rel.py", "not_imported"),
        ("r.codec", "r/rel.py", "imported"),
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
    assert_eq!((n, seen.len()), (7, 7), "{seen:?}");
}

#[test]
fn a_file_inside_the_module_is_in_module_and_never_not_imported() {
    let of = |from: &str, path: &str| {
        let v = call(json!({"symbol": "inSym", "from": from, "path": path}));
        let l = labels(&v);
        assert_eq!(l.len(), 1, "{from} {path}: {v}");
        l[0].1.clone()
    };
    for (from, path, want) in [
        // Go: the directory is the package; a major-version part of the
        // import path is not a directory.
        ("example.com/lib/codec", "lib/codec/impl.go", "in_module"),
        ("example.com/lib/v2/codec", "lib/codec/impl.go", "in_module"),
        (
            "example.com/lib/codec",
            "lib/codec/sub/deep.go",
            "not_imported",
        ),
        // Two trailing parts must agree: another codec is not this one.
        ("example.com/lib/codec", "other/codec/x.go", "not_imported"),
        // A one-part module agrees on its one part.
        ("codec", "other/codec/x.go", "in_module"),
        // Java: the package, or a class of it.
        (
            "lib.codec",
            "src/main/java/lib/codec/Same.java",
            "in_module",
        ),
        (
            "lib.codec.Reader",
            "src/main/java/lib/codec/Same.java",
            "in_module",
        ),
        (
            "lib.codec",
            "src/main/java/lib/other/Far.java",
            "not_imported",
        ),
        // Python: the module's own file, or its package's.
        ("lib.codec", "py/lib/codec.py", "in_module"),
        ("lib.codec", "py/lib/codec/__init__.py", "in_module"),
        ("lib.codec.NewDecoder", "py/lib/codec.py", "in_module"),
        ("lib.codec", "py/lib/else.py", "not_imported"),
    ] {
        assert_eq!(of(from, path), want, "from {from} in {path}");
    }
    // The label is counted, shown and filtered like the others.
    let v = call(json!({"symbol": "inSym", "from": "lib.codec", "imports": ["in_module"]}));
    let c = &v["ok"]["results"]["counts"];
    assert_eq!(c["by_import"]["in_module"], 3, "{v}");
    assert_eq!(c["selected"], 3);
    assert!(v["text"].as_str().unwrap().contains("in_module]"), "{v}");
}

#[test]
fn a_relative_python_import_is_resolved_against_the_files_own_path() {
    let of = |from: &str, path: &str| {
        let v = call(json!({"symbol": "relSym", "from": from, "path": path}));
        let l = labels(&v);
        assert_eq!(l.len(), 1, "{from} {path}: {v}");
        l[0].1.clone()
    };
    for (from, path, want) in [
        // `from . import codec` in py/lib is lib.codec.
        ("lib.codec", "py/lib/user.py", "imported"),
        ("codec", "py/lib/user.py", "imported"),
        // `from ..codec import x` in py/lib/sub is lib.codec.
        ("lib.codec", "py/lib/sub/deep.py", "imported"),
        ("lib.codec.x", "py/lib/sub/deep.py", "imported"),
        // `from .helper import y` in py/lib/sub is lib.sub.helper: not
        // lib.codec, and now known not to be.
        ("lib.codec", "py/lib/sub/near.py", "not_imported"),
        ("lib.sub.helper", "py/lib/sub/near.py", "imported"),
        // A name that is no dotted Python module cannot be it.
        ("example.com/lib/codec", "py/lib/user.py", "not_imported"),
        ("a::b", "py/lib/user.py", "not_imported"),
        // A star import of the package may bring any module of it.
        ("lib.sub.other", "py/lib/sub/star.py", "imported"),
        ("lib.codec", "py/lib/sub/star.py", "unknown"),
        // More dots than directories: where it points is not known.
        ("lib.codec", "top.py", "unknown"),
    ] {
        assert_eq!(of(from, path), want, "from {from} in {path}");
    }
}
