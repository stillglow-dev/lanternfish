//! The import table ([`lanternfish_nav::imports`]): one rendered line per
//! bound name, per grammar, and the cases where the table must say that
//! it does not know.

use lanternfish_nav::imports::{MAX_IMPORTS, MAX_RUST_MODULE_BYTES, rust_path};
use lanternfish_nav::{
    Grammar, ImportStatus, ImportTable, Local, NavLimits, NavRecord, Status, extract,
};

fn table(g: Grammar, src: &str) -> ImportTable {
    let r = extract(g, src.as_bytes(), &NavLimits::default()).record;
    // What is stored is what was extracted.
    let stored = NavRecord::decode(&r.encode(), src.len() as u64).expect("decodes");
    assert_eq!(stored.imports, r.imports, "{src}");
    r.imports
}

/// `module [member] -> local`, one line per import, in file order.
fn render(g: Grammar, src: &str) -> Vec<String> {
    let t = table(g, src);
    assert_eq!(t.status, ImportStatus::Complete, "{src}");
    let text = |s: &lanternfish_nav::imports::Span| {
        String::from_utf8_lossy(s.of(src.as_bytes())).into_owned()
    };
    t.items
        .iter()
        .map(|i| {
            let member = i
                .member
                .as_ref()
                .map_or(String::new(), |m| format!(" {}", text(m)));
            let local = match &i.local {
                Local::Named(s) => text(s),
                Local::Implicit => "<implicit>".into(),
                Local::Wildcard => "<*>".into(),
                Local::Unbound => "<none>".into(),
            };
            format!("{}{member} -> {local}", text(&i.module))
        })
        .collect()
}

#[test]
fn go() {
    let src = "package p\n\nimport \"fmt\"\n\nimport (\n\t\"github.com/acme/common/expfmt\"\n\tjs \"encoding/json\"\n\t. \"math\"\n\t_ \"net/http/pprof\"\n\traw `os`\n)\n\nfunc f() { fmt.Println(js.Marshal(nil)) }\n";
    assert_eq!(
        render(Grammar::Go, src),
        [
            "fmt -> <implicit>",
            "github.com/acme/common/expfmt -> <implicit>",
            "encoding/json -> js",
            "math -> <*>",
            "net/http/pprof -> <none>",
            "os -> raw",
        ]
    );
}

#[test]
fn java() {
    let src = "package p;\n\nimport java.util.List;\nimport java.util.concurrent.*;\nimport static org.junit.Assert.assertEquals;\nimport static org.junit.Assert.*;\nimport Top;\n\nclass C {}\n";
    assert_eq!(
        render(Grammar::Java, src),
        [
            "java.util List -> List",
            "java.util.concurrent -> <*>",
            "org.junit.Assert assertEquals -> assertEquals",
            "org.junit.Assert -> <*>",
            "Top -> Top",
        ]
    );
}

#[test]
fn python() {
    let src = "import os\nimport a.b, c as d\nfrom x.y import z, w as v\nfrom . import sib\nfrom ..pkg import (one,\n    two as deux)\nfrom m import *\nfrom n import p, \\\n    q\n\ndef f():\n    import late\n";
    assert_eq!(
        render(Grammar::Python, src),
        [
            "os -> os",
            "a.b -> a.b",
            "c -> d",
            "x.y z -> z",
            "x.y w -> v",
            ". sib -> sib",
            "..pkg one -> one",
            "..pkg two -> deux",
            "m -> <*>",
            "n p -> p",
            "n q -> q",
            "late -> late",
        ]
    );
}

#[test]
fn javascript_and_typescript() {
    let src = "import d from \"mod-a\";\nimport * as ns from './b';\nimport { a, b as c } from \"mod-c\";\nimport e, { f } from \"mod-d\";\nimport \"side-effect\";\n\nexport const x = d + ns.y + a + c + e + f;\n";
    let want = [
        "mod-a -> d",
        "./b -> ns",
        "mod-c a -> a",
        "mod-c b -> c",
        "mod-d -> e",
        "mod-d f -> f",
        "side-effect -> <none>",
    ];
    for g in [Grammar::JavaScript, Grammar::TypeScript, Grammar::Tsx] {
        assert_eq!(render(g, src), want, "{g:?}");
    }
    assert_eq!(
        render(
            Grammar::TypeScript,
            "import type { T } from \"types\";\nimport { type U, v } from \"mixed\";\nlet a: T | U = v;\n"
        ),
        ["types T -> T", "mixed U -> U", "mixed v -> v"]
    );
}

#[test]
fn a_file_without_imports_is_complete_and_empty() {
    for (g, src) in [
        (Grammar::Go, "package p\n\nfunc f() {}\n"),
        (Grammar::Java, "class C {}\n"),
        (Grammar::Python, "x = 1\n"),
        (Grammar::TypeScript, "export const x = 1;\n"),
        (Grammar::Rust, "fn f() {}\n"),
        (Grammar::C, "int f(void) { return 0; }\n"),
        (Grammar::Cpp, "int f() { return 0; }\n"),
    ] {
        let t = table(g, src);
        assert_eq!(
            (t.status, t.items.len()),
            (ImportStatus::Complete, 0),
            "{g:?}"
        );
    }
}

/// A word in a comment or a string is not an import.
#[test]
fn imports_in_comments_and_strings_are_not_listed() {
    assert_eq!(
        render(
            Grammar::Python,
            "# import os\ns = 'import os'\nimport sys\n"
        ),
        ["sys -> sys"]
    );
    assert_eq!(
        render(
            Grammar::Go,
            "package p\n\n// import \"os\"\nvar s = `import \"os\"`\n"
        ),
        Vec::<String>::new()
    );
}

/// Every case where the table cannot be a ground for "not imported" says
/// so and lists nothing that could be read as the whole.
#[test]
fn unknown_is_said() {
    // Parse errors: an import may be inside the error region.
    let t = table(
        Grammar::Go,
        "package p\n\nimport (\n\t\"fmt\"\n\nfunc f( {\n",
    );
    assert_eq!((t.status, t.items.len()), (ImportStatus::Unreadable, 0));
    // A failed record (over the size limit).
    let limits = NavLimits {
        max_file_bytes: 8,
        ..NavLimits::default()
    };
    let t = extract(Grammar::Python, b"import os\nimport sys\n", &limits)
        .record
        .imports;
    assert_eq!((t.status, t.items.len()), (ImportStatus::Unreadable, 0));
    // Too many: none, not the first MAX_IMPORTS.
    let many: String = (0..=MAX_IMPORTS)
        .map(|i| format!("import m{i}\n"))
        .collect();
    let t = table(Grammar::Python, &many);
    assert_eq!((t.status, t.items.len()), (ImportStatus::TooMany, 0));
    let most: String = (0..MAX_IMPORTS).map(|i| format!("import m{i}\n")).collect();
    let t = table(Grammar::Python, &most);
    assert_eq!(
        (t.status, t.items.len()),
        (ImportStatus::Complete, MAX_IMPORTS)
    );
}

/// Modules loaded by a call are not listed, so the table is not the whole;
/// the static imports are still given.
#[test]
fn require_and_dynamic_import_make_the_table_partial() {
    for src in [
        "import a from \"a\";\nconst b = require(\"b\");\n",
        "import a from \"a\";\nconst b = await import(\"b\");\n",
        "import a from \"a\";\nconst b = require /* x */ (\"b\");\n",
    ] {
        let t = table(Grammar::JavaScript, src);
        assert_eq!(
            (t.status, t.items.len()),
            (ImportStatus::Dynamic, 1),
            "{src}"
        );
    }
    // The words alone, in a string or a comment or as part of a name, do not.
    let t = table(
        Grammar::JavaScript,
        "import a from \"a\";\n// require(\"b\")\nconst s = \"import('b')\";\nmyrequire(1);\n",
    );
    assert_eq!(t.status, ImportStatus::Complete);
}

/// The table is a function of the content alone.
#[test]
fn deterministic() {
    let src = "from x.y import z, w as v\nimport os\n";
    assert_eq!(table(Grammar::Python, src), table(Grammar::Python, src));
}

// Found by review: forms the grammars allow that the table did not read,
// each of which made a file that imports a module look as if it did not.

#[test]
fn a_reexport_is_an_import() {
    for g in [Grammar::JavaScript, Grammar::TypeScript, Grammar::Tsx] {
        assert_eq!(
            render(
                g,
                "export { a as b } from \"m/one\";\nexport * from \"m/two\";\nexport * as ns from \"m/three\";\nexport const x = 1;\nexport { x as y };\n"
            ),
            ["m/one -> <none>", "m/two -> <none>", "m/three -> <none>"],
            "{g:?}"
        );
    }
    assert_eq!(
        render(Grammar::TypeScript, "export type { T } from \"m/types\";\n"),
        ["m/types -> <none>"]
    );
}

#[test]
fn a_default_member_and_a_future_import_are_read() {
    assert_eq!(
        render(
            Grammar::JavaScript,
            "import { default as x, y } from \"m\";\n"
        ),
        ["m default -> x", "m y -> y"]
    );
    assert_eq!(
        render(
            Grammar::Python,
            "from __future__ import annotations, division as d\nimport os\n"
        ),
        [
            "__future__ annotations -> annotations",
            "__future__ division -> d",
            "os -> os"
        ]
    );
}

#[test]
fn a_name_that_is_not_written_plainly_is_not_read() {
    // The module's text would not equal the module: no table, never a
    // table that says another name.
    for (g, src) in [
        (Grammar::Go, "package p\n\nimport \"encoding\\x2fjson\"\n"),
        (Grammar::JavaScript, "import x from \"lod\\u0061sh\";\n"),
        (Grammar::TypeScript, "export * from \"lod\\u0061sh\";\n"),
        (Grammar::Python, "import os . path\n"),
        (Grammar::Python, "from a . b import c\n"),
        (Grammar::Python, "from a import b . c\n"),
        (Grammar::Java, "import java . util . List;\nclass C {}\n"),
        (Grammar::Java, "import java./* x */util.List;\nclass C {}\n"),
    ] {
        let t = table(g, src);
        assert_eq!(
            (t.status, t.items.len()),
            (ImportStatus::Unreadable, 0),
            "{g:?} {src}"
        );
    }
    // A raw Go string has no escapes: a backslash in it is a backslash.
    assert_eq!(
        table(Grammar::Go, "package p\n\nimport `a\\b`\n").status,
        ImportStatus::Complete
    );
}

#[test]
fn other_ways_to_load_a_module_make_the_table_partial() {
    for (g, src) in [
        (
            Grammar::JavaScript,
            "import a from \"a\";\nmodule.require(\"m\");\n",
        ),
        (Grammar::JavaScript, "const r = require;\nr(\"m\");\n"),
        (Grammar::JavaScript, "importScripts(\"m.js\");\n"),
        (
            Grammar::TypeScript,
            "import { createRequire } from \"module\";\nconst require = createRequire(import.meta.url);\n",
        ),
        (Grammar::Python, "import os\nm = __import__(\"a.b\")\n"),
        (
            Grammar::Python,
            "import importlib\nm = importlib.import_module(\"a.b\")\n",
        ),
        (
            Grammar::Python,
            "from importlib import import_module\nm = import_module(\"a.b\")\n",
        ),
    ] {
        let t = table(g, src);
        assert_eq!(t.status, ImportStatus::Dynamic, "{g:?} {src}");
    }
    // TypeScript's own `import x = require("m")` names its module.
    assert_eq!(
        table(Grammar::TypeScript, "import fs = require(\"fs\");\n").status,
        ImportStatus::Complete
    );
    // A property or a string called require loads nothing.
    assert_eq!(
        table(
            Grammar::JavaScript,
            "const o = { require: 1 };\nconst s = \"require\";\n"
        )
        .status,
        ImportStatus::Complete
    );
}

#[test]
fn a_span_outside_the_content_has_no_bytes() {
    use lanternfish_nav::imports::Span;
    let s = Span {
        start: u32::MAX - 1,
        len: 8,
    };
    assert_eq!(s.get(b"abc"), None);
    assert_eq!(Span { start: 1, len: 2 }.get(b"abc"), Some(&b"bc"[..]));
    assert_eq!(Span { start: 2, len: 2 }.get(b"abc"), None);
}

/// As [`render`], with the module a Rust range spells: in a group the
/// range holds the group's earlier items, and [`rust_path`] joins the
/// pieces.
fn render_rust(src: &str) -> Vec<String> {
    let t = table(Grammar::Rust, src);
    assert_eq!(t.status, ImportStatus::Complete, "{src}");
    rust_lines(&t, src)
}

fn rust_lines(t: &ImportTable, src: &str) -> Vec<String> {
    let text = |s: &lanternfish_nav::imports::Span| {
        String::from_utf8_lossy(s.of(src.as_bytes())).into_owned()
    };
    t.items
        .iter()
        .map(|i| {
            let mut path = Vec::new();
            assert!(rust_path(i.module.of(src.as_bytes()), &mut path), "{src}");
            let member = i
                .member
                .as_ref()
                .map_or(String::new(), |m| format!(" {}", text(m)));
            let local = match &i.local {
                Local::Named(s) => text(s),
                Local::Implicit => "<implicit>".into(),
                Local::Wildcard => "<*>".into(),
                Local::Unbound => "<none>".into(),
            };
            format!("{}{member} -> {local}", String::from_utf8_lossy(&path))
        })
        .collect()
}

#[test]
fn rust() {
    let src = "use a::b::C;\nuse a::b::{C, D as E, self, f::*, g::{H, self as i}};\nuse a::b::*;\nuse a::b as c;\npub(crate) use ::x::y;\n#[macro_use]\nextern crate x;\nextern crate x as y;\nuse crate::m;\nuse self::n;\nuse super::super::o;\nuse {p, q::r};\nuse t as _;\nuse u;\nuse v::{};\nuse r#try::r#fn;\nmod z;\nmod w {\n    use k::l;\n}\nfn f() {\n    use in_fn::G;\n}\n";
    assert_eq!(
        render_rust(src),
        [
            "a::b C -> C",
            "a::b C -> C",
            "a::b D -> E",
            // `self` in a group is the group's own path.
            "a b -> b",
            "a::b::f -> <*>",
            "a::b::g H -> H",
            "a::b g -> i",
            "a::b -> <*>",
            "a b -> c",
            // A leading `::` is not part of the module.
            "x y -> y",
            "x -> x",
            "x -> y",
            "crate m -> m",
            "self n -> n",
            "super::super o -> o",
            "p -> p",
            "q r -> r",
            "t -> <none>",
            "u -> u",
            "v -> <none>",
            "r#try r#fn -> r#fn",
            "k l -> l",
            "in_fn G -> G",
        ]
    );
}

/// A path may be spelled with blanks and comments between its tokens:
/// the module is the same.
#[test]
fn rust_paths_are_joined_across_blanks_and_comments() {
    let src = "use a :: /* x /* nested */ */ b :: C;\nuse d::{\n    // e::F,\n    g :: H, /* i */ j\n    ::k::* , l as m,\n};\n";
    assert_eq!(
        render_rust(src),
        ["a::b C -> C", "d::g H -> H", "d::j::k -> <*>", "d l -> m"]
    );
}

/// The ranges are the ones the module doc gives: a module starts where
/// the declaration's path starts and ends where its last piece ends.
#[test]
fn rust_ranges() {
    let src = "use a::b::{C, f::*};\n";
    let t = table(Grammar::Rust, src);
    let raw: Vec<&str> = t
        .items
        .iter()
        .map(|i| std::str::from_utf8(i.module.of(src.as_bytes())).unwrap())
        .collect();
    assert_eq!(raw, ["a::b", "a::b::{C, f"]);
}

/// What a macro expands to is not read: a table that may be missing an
/// import says so, and keeps the ones it has.
#[test]
fn rust_macros_that_can_import_make_the_table_partial() {
    for src in [
        // A `use` in a macro's body or input.
        "use a::B;\nmacro_rules! m { () => { use x::y; } }\n",
        "use a::B;\ncfg_if! { if #[cfg(unix)] { use x::y; } }\n",
        "use a::B;\nfn f() { m! { use q; } }\n",
        "use a::B;\nmacro_rules! m { () => { extern crate x; } }\n",
        // A file of items that is not this file.
        "use a::B;\ninclude!(\"x.rs\");\n",
        "use a::B;\nfn f() { include!(concat!(env!(\"OUT_DIR\"), \"/g.rs\")); }\n",
        "use a::B;\nfn f() { core::include!(\"x.rs\"); }\n",
        // A macro called where items go expands to items.
        "use a::B;\nimports!();\n",
        "use a::B;\nmod m {\n    prelude! {}\n}\n",
    ] {
        let t = table(Grammar::Rust, src);
        assert_eq!(t.status, ImportStatus::Dynamic, "{src}");
        assert_eq!(rust_lines(&t, src), ["a B -> B"], "{src}");
    }
    // A macro called in a body that names no `use`, a macro that defines
    // none, and the words in a string or a comment do not.
    for src in [
        "use a::B;\nfn f() { println!(\"use x::y; include!\"); let v = vec![1]; }\n",
        "use a::B;\nmacro_rules! double { ($e:expr) => { $e * 2 } }\n",
        "use a::B;\n// include!(\"x.rs\"); m!();\nextern \"C\" { fn g(); }\n",
        "use a::B;\nfn f() { include_str!(\"x.txt\"); }\n",
    ] {
        let t = table(Grammar::Rust, src);
        assert_eq!(t.status, ImportStatus::Complete, "{src}");
    }
}

#[test]
fn rust_forms_that_are_not_read_leave_no_table() {
    for src in [
        "use *;\n",
        "use <T as U>::V;\n",
        "use a::<T>::b;\n",
        "use a::{::b};\n",
        "use {self};\n",
        "use a::{$x};\n",
    ] {
        let t = table(Grammar::Rust, src);
        assert_ne!(t.status, ImportStatus::Complete, "{src}");
        assert_ne!(t.status, ImportStatus::Dynamic, "{src}");
        assert!(t.items.is_empty(), "{src}");
    }
}

/// A group's ranges overlap, so a long group costs its length squared to
/// read back: over the limit there is no table.
#[test]
fn rust_groups_are_bounded() {
    let group = |n: usize| {
        let items: String = (0..n).map(|i| format!("x{i:04}::Y, ")).collect();
        format!("use a::{{{items}}};\n")
    };
    let t = table(Grammar::Rust, &group(100));
    assert_eq!((t.status, t.items.len()), (ImportStatus::Complete, 100));
    let sum: usize = t.items.iter().map(|i| i.module.len as usize).sum();
    assert!(sum <= MAX_RUST_MODULE_BYTES);
    let t = table(Grammar::Rust, &group(600));
    assert_eq!((t.status, t.items.len()), (ImportStatus::Unreadable, 0));
}

/// Groups in groups: over the nesting limit the file is not parsed, and
/// under it the tree is walked without recursion and read whole.
#[test]
fn rust_groups_nest_up_to_the_limit() {
    let nested = |n: usize| format!("use {}x{};\n", "a::{".repeat(n), "}".repeat(n));
    let limits = NavLimits::default();
    let status = |src: &str| {
        extract(Grammar::Rust, src.as_bytes(), &limits)
            .record
            .status
    };
    let over = nested(3000);
    assert_eq!(status(&over), Status::TooDeep);
    assert_eq!(table(Grammar::Rust, &over).status, ImportStatus::Unreadable);
    let under = nested(limits.max_nesting as usize - 1);
    assert_eq!(status(&under), Status::Ok);
    let path = vec!["a"; limits.max_nesting as usize - 1].join("::");
    assert_eq!(render_rust(&under), [format!("{path} x -> x")]);
}

/// The normal form of a module range, on its own.
#[test]
fn rust_path_joins_or_refuses() {
    let path = |s: &str| {
        let mut out = Vec::new();
        rust_path(s.as_bytes(), &mut out).then(|| String::from_utf8(out).unwrap())
    };
    assert_eq!(path("a::b").as_deref(), Some("a::b"));
    assert_eq!(path("::a::b").as_deref(), Some("a::b"));
    assert_eq!(
        path("a::{b::{C, D as E}, *, f::*, g").as_deref(),
        Some("a::g")
    );
    assert_eq!(path("{a, b::c").as_deref(), Some("b::c"));
    assert_eq!(path("a /* /* */ */ :: // x\n b").as_deref(), Some("a::b"));
    for bad in ["a}", "a, b", "a:b", "a /* b", "a / b", ""] {
        assert_eq!(path(bad), None, "{bad}");
    }
}

#[test]
fn c_and_cpp_includes() {
    let src = "#include <stdio.h>\n#include \"a/b.h\"\n# include <x.h>\n#if X\n#include \"c.h\"\n#else\n#include \"d.h\" // or #include \"e.h\"\n#endif\n/* #include <commented.h> */\nconst char *s = \"#include <str.h>\";\nint f(void) {\n#include \"in.h\"\n  return 0;\n}\n#define TWO \\\n  2\n";
    let want = [
        "stdio.h -> <none>",
        "a/b.h -> <none>",
        "x.h -> <none>",
        "c.h -> <none>",
        "d.h -> <none>",
        "in.h -> <none>",
    ];
    for g in [Grammar::C, Grammar::Cpp] {
        assert_eq!(render(g, src), want, "{g:?}");
    }
    // `using` loads nothing: it renames what an include declared.
    assert_eq!(
        render(
            Grammar::Cpp,
            "#include <string>\nusing namespace std;\nusing std::string;\nusing N = std::string;\nconst char *s = R\"(#include <z>)\";\nint important = 1;\n"
        ),
        ["string -> <none>"]
    );
}

/// An include that is not read, or may not have been seen, is said.
#[test]
fn c_includes_that_are_not_read_make_the_table_partial() {
    for src in [
        "#include <a.h>\n#include MACRO\n",
        "#include <a.h>\n#include PATH(x)\n",
        "#include <a.h>\n#import \"o.h\"\n",
        "#include <a.h>\n#include_next <n.h>\n",
        // The directive's name over two lines.
        "#include <a.h>\n#in\\\nclude <s.h>\n",
        "#include <a.h>\n#define INC #include <s.h>\n",
    ] {
        for g in [Grammar::C, Grammar::Cpp] {
            let t = table(g, src);
            assert_eq!(
                (t.status, t.items.len()),
                (ImportStatus::Dynamic, 1),
                "{g:?} {src}"
            );
        }
    }
    // Other spellings: never complete, whatever the parser made of them.
    for src in [
        "#include <a.h>\n#\\\ninclude <s.h>\n",
        "#include <a.h>\n# /* c */ include <s.h>\n",
        "#include <a.h>\n%:include <d.h>\n",
        "#include <a.h>\n??=include <t.h>\n",
        "#include <a.h>\n#include L\"w.h\"\n",
        "#include <a.h>\n#include \"a\\\nb.h\"\n",
        "#include <a.h>\n#include\n",
    ] {
        let t = table(Grammar::C, src);
        assert_ne!(t.status, ImportStatus::Complete, "{src}");
    }
}

/// C++ modules are not read.
#[test]
fn cpp_modules_make_the_table_partial() {
    for src in [
        "#include <a.h>\nimport std;\n",
        "#include <a.h>\nimport <vector>;\n",
        "#include <a.h>\nimport \"x.h\";\n",
        "#include <a.h>\nmodule foo;\n",
        "#include <a.h>\nmodule;\n#include <b.h>\nexport module foo;\n",
        "#include <a.h>\n  /* c */ import std;\n",
        // A comment, a line break or a partition after the word.
        "#include <a.h>\nimport /* c */ std;\n",
        "#include <a.h>\nimport // c\n  std;\n",
        "#include <a.h>\nimport \\\nstd;\n",
        "#include <a.h>\nimport :part;\n",
        "#include <a.h>\nexport import :part;\n",
        "#include <a.h>\nmodule /* c */ : private;\n",
    ] {
        // A header of C++ may be parsed as C.
        for g in [Grammar::Cpp, Grammar::C] {
            let t = table(g, src);
            assert_ne!(t.status, ImportStatus::Complete, "{g:?} {src}");
        }
    }
    let t = table(Grammar::Cpp, "#include <a.h>\nimport std;\n");
    assert_eq!((t.status, t.items.len()), (ImportStatus::Dynamic, 1));
    // The words as plain names are not module declarations.
    for src in [
        "#include <a.h>\nint import, module;\nstruct module *m;\n",
        "#include <a.h>\nvoid f(struct module *module) {\n  module->import = 1;\n  module = 0;\n  import(module);\n}\n",
        "#include <a.h>\nconst char *s = \"import\";\n",
    ] {
        for g in [Grammar::Cpp, Grammar::C] {
            let t = table(g, src);
            assert_eq!(t.status, ImportStatus::Complete, "{g:?} {src}");
        }
    }
}

/// Hostile content: every byte of a file changed in turn, and long runs
/// of what the readers scan for. No panic, a table that decodes against
/// the content, and Rust modules that read back.
#[test]
fn mangled_rust_and_c_never_break_the_table() {
    let rust = "use a::b::{C, D as E, self, f::*, g::{H, self as i}};\npub use ::x::y as _;\nextern crate z as w;\nmacro_rules! m { () => { use q::r; } }\nfn f() { m!(); }\n";
    let c = "#include <a/b.h>\n#include \"c.h\" /* d */\n#if X\n# include MACRO\n#endif\nimport std;\n#in\\\nclude <e.h>\n";
    let junk = b"{},:*/#\\\n\"<> \0\xff";
    for (grammars, src) in [
        (&[Grammar::Rust][..], rust),
        (&[Grammar::C, Grammar::Cpp][..], c),
    ] {
        for at in 0..src.len() {
            for &b in junk {
                let mut bytes = src.as_bytes().to_vec();
                bytes[at] = b;
                for &g in grammars {
                    let r = extract(g, &bytes, &NavLimits::default()).record;
                    let stored =
                        NavRecord::decode(&r.encode(), bytes.len() as u64).expect("decodes");
                    assert_eq!(stored.imports, r.imports);
                    if g == Grammar::Rust {
                        let mut path = Vec::new();
                        for i in &r.imports.items {
                            assert!(rust_path(i.module.of(&bytes), &mut path));
                        }
                    }
                }
            }
        }
    }
}

/// Long runs of what the readers scan for. On one line they are over the
/// line limit and never parsed; broken into lines they are parsed, and
/// the table says what the run holds.
#[test]
fn long_runs_reach_the_readers_and_end_in_a_table() {
    let limits = NavLimits::default();
    let one_line = "use a::{b, c};".repeat(20_000);
    let r = extract(Grammar::Rust, one_line.as_bytes(), &limits).record;
    assert_eq!(r.status, Status::LongLines);
    assert_eq!(r.imports.status, ImportStatus::Unreadable);
    for (g, unit, n, want, items) in [
        (
            Grammar::Rust,
            "use a::{b, c};\n",
            2_000,
            ImportStatus::Complete,
            4_000,
        ),
        (
            Grammar::Rust,
            "use a::{b, c};\n",
            2_100,
            ImportStatus::TooMany,
            0,
        ),
        (Grammar::Rust, "m!{use}\n", 20_000, ImportStatus::Dynamic, 0),
        (
            Grammar::Rust,
            "use a::{b::*, c::d as _};\n",
            1_000,
            ImportStatus::Complete,
            2_000,
        ),
        (
            Grammar::C,
            "#include <a.h>\n",
            4_000,
            ImportStatus::Complete,
            4_000,
        ),
        (
            Grammar::C,
            "#include <a.h>\n",
            20_000,
            ImportStatus::TooMany,
            0,
        ),
        (Grammar::C, "#include A\n", 20_000, ImportStatus::Dynamic, 0),
        (
            Grammar::Cpp,
            "import x;\n",
            20_000,
            ImportStatus::Dynamic,
            0,
        ),
        (
            Grammar::Cpp,
            "import /* c */ x;\n",
            10_000,
            ImportStatus::Dynamic,
            0,
        ),
        (
            Grammar::JavaScript,
            "define([\"a\"]);\n",
            4_000,
            ImportStatus::Complete,
            4_000,
        ),
    ] {
        let src = unit.repeat(n);
        let r = extract(g, src.as_bytes(), &limits).record;
        assert_eq!(r.status, Status::Ok, "{unit}");
        let t = table(g, &src);
        assert_eq!((t.status, t.items.len()), (want, items), "{unit}");
    }
    // Runs that no parser reads as a file: an answer, and no import.
    for (g, unit) in [
        (Grammar::C, "# \n"),
        (Grammar::C, "#\\\n"),
        (Grammar::C, "#/*\n"),
        (Grammar::Cpp, "import /*\n"),
        (Grammar::Cpp, "import \\\n"),
    ] {
        let src = unit.repeat(1_000);
        assert!(!src.lines().any(|l| l.len() > 1000));
        let t = table(g, &src);
        assert!(t.items.is_empty(), "{unit}");
        assert_ne!(t.status, ImportStatus::TooMany, "{unit}");
    }
}

#[test]
fn test_framework_loaders_make_the_table_partial() {
    // Found by a trial on public repositories.
    for (g, src) in [
        (
            Grammar::JavaScript,
            "const real = jest.requireActual(\"m\");\n",
        ),
        (
            Grammar::TypeScript,
            "const real = await vi.importActual(\"m\");\n",
        ),
        (Grammar::JavaScript, "const r = createRequire(here);\n"),
        (Grammar::JavaScript, "jest.requireMock(\"m\");\n"),
        (Grammar::Python, "np = pytest.importorskip(\"numpy\")\n"),
    ] {
        assert_eq!(table(g, src).status, ImportStatus::Dynamic, "{g:?} {src}");
    }
}

/// AMD: the array of specifiers is the module's import list.
#[test]
fn amd_dependencies_are_read_or_make_the_table_partial() {
    for g in [Grammar::JavaScript, Grammar::TypeScript] {
        assert_eq!(
            render(
                g,
                "define([\"jquery\", './a'], function ($, a) { $(a); });\n"
            ),
            ["jquery -> <none>", "./a -> <none>"]
        );
        assert_eq!(
            render(
                g,
                "define(\"name\", [\"jquery\", \"exports\", \"module\"], function ($) {});\n"
            ),
            ["jquery -> <none>"]
        );
        assert_eq!(
            render(g, "window.define([\"jquery\"], f);\n"),
            ["jquery -> <none>"]
        );
        // No dependencies: no import.
        for none in [
            "define({ a: 1 });\n",
            "define(\"name\", function () {});\n",
            "customElements.define(\"x-y\", C, { extends: \"p\" });\n",
        ] {
            assert_eq!(render(g, none), Vec::<String>::new(), "{none}");
        }
        for (src, items) in [
            // `require` with an array is still `require`; what it names is
            // read.
            ("require([\"a\", \"b\"], function (a, b) {});\n", 2),
            ("requirejs([\"a\"], f);\n", 1),
            ("define([\"a\", name], f);\n", 1),
            ("define([\"a\", ...more], f);\n", 1),
            ("define([\"lod\\u0061sh\"], f);\n", 0),
            (
                "define([\"require\", \"a\"], function (r) { r(\"b\"); });\n",
                1,
            ),
            ("define(deps, f);\n", 0),
            ("define(\"name\", deps, f);\n", 0),
            ("define(...args);\n", 0),
            // The loader under another name.
            ("const d = define;\nd([\"a\"], f);\n", 0),
            ("(function (d) { d([\"a\"], f); })(define);\n", 0),
            ("System.register([\"a\"], f);\n", 0),
            ("System.import(\"a\");\n", 0),
        ] {
            let t = table(g, src);
            assert_eq!(
                (t.status, t.items.len()),
                (ImportStatus::Dynamic, items),
                "{g:?} {src}"
            );
        }
    }
    // The usual guard of a file for either loader.
    assert_eq!(
        table(
            Grammar::JavaScript,
            "if (typeof define === \"function\" && define.amd) { define([\"a\"], f); }\n"
        )
        .status,
        ImportStatus::Complete
    );
}

/// A loader the walk cannot follow, by what the file writes.
#[test]
fn a_loader_under_another_name_makes_the_table_partial() {
    use Grammar::{Go, Java, JavaScript, Python, Tsx, TypeScript};
    for (g, src) in [
        (
            Python,
            "from importlib import import_module as im\nim(\"a.b\")\n",
        ),
        (Python, "from importlib import import_module\n"),
        (Python, "f = getattr(importlib, \"import_module\")\n"),
        (
            Python,
            "s = importlib.util.spec_from_file_location(\"m\", p)\n",
        ),
        (
            Python,
            "from importlib.util import spec_from_file_location as s\n",
        ),
        (Python, "importlib.util.find_spec(\"m\")\n"),
        (Python, "runpy.run_module(\"m\")\n"),
        (
            JavaScript,
            "import { createRequire as cr } from \"module\";\nconst r = cr(u);\nr(\"m\");\n",
        ),
        (JavaScript, "module[\"require\"](\"m\");\n"),
        (JavaScript, "module[name](\"m\");\n"),
        (JavaScript, "const { require: r } = module;\nr(\"m\");\n"),
        (JavaScript, "const { require } = module;\n"),
        (JavaScript, "let r;\n({ require: r } = module);\n"),
        (JavaScript, "f({ require });\n"),
        (
            TypeScript,
            "vi.mock(\"m\", async (importOriginal) => ({ ...(await importOriginal()) }));\n",
        ),
        (
            TypeScript,
            "const all = import.meta.glob(\"./dir/*.ts\");\n",
        ),
        (
            TypeScript,
            "const all = import.meta.globEager(\"./dir/*.ts\");\n",
        ),
        (TypeScript, "const m = import.meta;\nm.glob(\"./*.ts\");\n"),
        (
            TypeScript,
            "/// <reference path=\"types/m.d.ts\" />\nlet a = 1;\n",
        ),
        (TypeScript, "/// <reference types={x} />\nlet a = 1;\n"),
        (
            TypeScript,
            "/// <amd-dependency path=\"m\" />\nlet a = 1;\n",
        ),
        (TypeScript, "let a: import(\"m\").T;\n"),
        (TypeScript, "let a: typeof import(\"m\");\n"),
        (Tsx, "/** @jsxImportSource preact */\nexport const a = 1;\n"),
        (
            JavaScript,
            "new Worker(new URL(\"./w.js\", import.meta.url));\n",
        ),
        (
            Java,
            "class C { Object f(String n) throws Exception { return Class.forName(n); } }\n",
        ),
        (
            Java,
            "class C { Object f() throws Exception { return Class.forName(\"a.b.C\" + x); } }\n",
        ),
        (
            Java,
            "class C { Object f() throws Exception { return java.lang.Class.forName(\"a.b.C$D\"); } }\n",
        ),
        (Java, "class C { F f = Class::forName; }\n"),
        (
            Java,
            "class C { Object f(ClassLoader l) throws Exception { return l.loadClass(\"a.b.C\"); } }\n",
        ),
        (
            Java,
            "import java.util.ServiceLoader;\nclass C { Object f() { return ServiceLoader.load(S.class); } }\n",
        ),
        (
            Java,
            "class C { Object f() { return java.util.ServiceLoader.load(S.class); } }\n",
        ),
        (
            Go,
            "package p\n\nimport _ \"unsafe\"\n\n//go:linkname f encoding/json.unquote\nfunc f()\n",
        ),
    ] {
        assert_eq!(table(g, src).status, ImportStatus::Dynamic, "{g:?} {src}");
    }
    // What only looks like one.
    for (g, src) in [
        (Python, "s = \"a call of import_module\"\n"),
        (
            JavaScript,
            "const o = { require: 1 };\no[\"other\"]();\nmodule.exports = o;\n",
        ),
        (JavaScript, "const u = import.meta.url;\n"),
        (TypeScript, "import a = N.b;\n"),
        (
            TypeScript,
            "/// <reference lib=\"dom\" />\n/// a note\nlet a = 1;\n",
        ),
        (
            Java,
            "class C { Object f() { return Charset.forName(\"UTF-8\"); } }\n",
        ),
        (Java, "import java.util.ServiceLoader;\nclass C {}\n"),
    ] {
        assert_eq!(table(g, src).status, ImportStatus::Complete, "{g:?} {src}");
    }
}

/// Where such a loader names its module in a literal, the name is read.
#[test]
fn literal_specifiers_of_other_loaders_are_read() {
    assert_eq!(
        render(
            Grammar::TypeScript,
            "/// <reference types=\"node\" />\nimport a from \"a\";\n"
        ),
        ["node -> <none>", "a -> a"]
    );
    assert_eq!(
        render(
            Grammar::Java,
            "class C { Object f() throws Exception { return Class.forName(\"a.b.D\"); } }\n"
        ),
        ["a.b D -> <none>"]
    );
}

/// The record of `unit` repeated `n` times and `end`, read on a thread of
/// its own with the default stack, as a worker's is: a recursion over the
/// tree would end the process. Fails when it takes over `secs`.
fn read_deep(g: Grammar, unit: &str, n: usize, end: &str, secs: u64) -> NavRecord {
    let src = unit.repeat(n) + end;
    let what = format!("{g} {unit:?} x {n}");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        let r = extract(g, src.as_bytes(), &NavLimits::default()).record;
        let _ = tx.send((r, t.elapsed()));
    });
    let (r, took) = rx
        .recv_timeout(std::time::Duration::from_secs(secs))
        .unwrap_or_else(|e| panic!("{what}: {e}"));
    eprintln!("{what:40} {:?} {:?} {took:?}", r.status, r.imports.status);
    r
}

/// Files with no parse error whose trees are as deep as the file is long
/// (a left-leaning expression, a chain of conditionals). A walk that asks
/// a node for its parent pays the node's depth each time (`Node::parent`
/// descends from the root): the first three once took one to four minutes
/// in a release build. Now each is well under a second in a debug build,
/// two orders of magnitude below the bound.
#[test]
fn deep_trees_cost_the_walk_no_more_than_their_length() {
    for (g, unit) in [
        (Grammar::JavaScript, "define+\n"),
        (Grammar::JavaScript, "a?define:\n"),
        (Grammar::JavaScript, "import.meta+\n"),
        (Grammar::TypeScript, "define+\n"),
        (Grammar::Tsx, "import.meta+\n"),
        (Grammar::JavaScript, "Worker+\n"),
    ] {
        let r = read_deep(g, unit, 40_000, "1;\n", 90);
        assert_eq!(r.status, Status::Ok, "{g} {unit:?}");
        assert_eq!(r.imports.status, ImportStatus::Dynamic, "{g} {unit:?}");
    }
}

/// The deepest trees a file may have: no limit on nesting counts an
/// expression without brackets, and the walk ends in a status. The bound
/// is there to end a hang, not to measure.
#[test]
fn the_deepest_expressions_end_in_a_status() {
    for (g, unit, end) in [
        (Grammar::JavaScript, "a+\n", "1;\n"),
        (Grammar::JavaScript, "define+\n", "1;\n"),
        (Grammar::TypeScript, "a+\n", "1;\n"),
        (Grammar::JavaScript, "!\n", "define;\n"),
    ] {
        let n = ((1 << 20) - end.len()) / unit.len();
        let r = read_deep(g, unit, n, end, 900);
        assert!(
            matches!(
                r.status,
                Status::Ok | Status::NodeBudget | Status::ParseBudget
            ),
            "{g} {unit:?}: {:?}",
            r.status
        );
    }
}

/// What only looks like a loader leaves the table complete, and lists
/// nothing that is no module.
#[test]
fn what_is_no_loader_leaves_the_table_complete() {
    for (g, src) in [
        (Grammar::JavaScript, "const c = esc[\"\\n\"];\n"),
        (
            Grammar::JavaScript,
            "const c = esc['\\u001b'] + esc[\"\\\\\"];\n",
        ),
        (
            Grammar::JavaScript,
            "const c = esc[\"\\033\"] + esc[\"\\0\"];\n",
        ),
        (Grammar::JavaScript, "const { \"\\n\": nl } = esc;\n"),
        (
            Grammar::JavaScript,
            "const { [\"a\"]: a, [k]: b } = props;\n",
        ),
        (Grammar::TypeScript, "const e = import.meta[\"env\"];\n"),
        (Grammar::TypeScript, "const { env } = import.meta;\n"),
        (
            Grammar::TypeScript,
            "const { env: { MODE }, url = 1 }: ImportMeta = import.meta;\n",
        ),
        (Grammar::JavaScript, "let env;\n({ env } = import.meta);\n"),
        (Grammar::JavaScript, "registry.define([\"title\"]);\n"),
        (
            Grammar::JavaScript,
            "registry.define(\"a\", [\"title\", x]);\n",
        ),
        // A worker by a literal, or none at all.
        (Grammar::JavaScript, "new Worker(\"jobs\", run);\n"),
        (Grammar::JavaScript, "new window.Worker(\"w.js\");\n"),
        (Grammar::JavaScript, "class Worker {}\nnew Worker();\n"),
        (
            Grammar::TypeScript,
            "function f(w: Worker): Worker { return w; }\n",
        ),
        (
            Grammar::JavaScript,
            "if (typeof Worker === \"undefined\" || w instanceof Worker) f();\n",
        ),
        (Grammar::Tsx, "export const a = <Worker name=\"x\" />;\n"),
    ] {
        assert_eq!(render(g, src), Vec::<String>::new(), "{g:?} {src}");
    }
    assert_eq!(
        render(
            Grammar::TypeScript,
            "import { Worker } from \"bullmq\";\nexport { Worker };\nnew Worker(\"./jobs\", run);\n"
        ),
        ["bullmq Worker -> Worker", "./jobs -> <none>"]
    );
    assert_eq!(
        render(
            Grammar::JavaScript,
            "globalThis.define([\"jquery\"], f);\nregistry.define([\"title\"]);\n"
        ),
        ["jquery -> <none>"]
    );
}

/// The same shapes where they do load what is not listed, or may.
#[test]
fn loaders_in_the_same_shapes_make_the_table_partial() {
    for (g, src) in [
        (Grammar::JavaScript, "module[\"\\x72equire\"](\"m\");\n"),
        (Grammar::JavaScript, "module[\"re\\u{71}uire\"](\"m\");\n"),
        (Grammar::JavaScript, "module[\"re\\\nquire\"](\"m\");\n"),
        (Grammar::JavaScript, "module[\"\\162equire\"](\"m\");\n"),
        (Grammar::JavaScript, "m[\"requir\\u{000000065}\"](\"m\");\n"),
        (Grammar::JavaScript, "m[`require`](\"m\");\n"),
        (
            Grammar::JavaScript,
            "const { [\"require\"]: r } = module;\n",
        ),
        (
            Grammar::JavaScript,
            "const { ['requ\\ire']: r } = module;\n",
        ),
        (Grammar::JavaScript, "const { [`require`]: r } = module;\n"),
        (Grammar::JavaScript, "const { [name]: r } = module;\n"),
        (Grammar::JavaScript, "let r;\n({ [name]: r } = module);\n"),
        (Grammar::TypeScript, "import.meta[\"glob\"](\"./*.ts\");\n"),
        (
            Grammar::TypeScript,
            "import.meta[\"\\x67lob\"](\"./*.ts\");\n",
        ),
        (Grammar::TypeScript, "import.meta[name](\"./*.ts\");\n"),
        (Grammar::TypeScript, "const { glob } = import.meta;\n"),
        (
            Grammar::TypeScript,
            "const { globEager = 1 } = import.meta;\n",
        ),
        (Grammar::TypeScript, "const { glob: g } = import.meta;\n"),
        (
            Grammar::TypeScript,
            "const { [\"glob\"]: g } = import.meta;\n",
        ),
        (Grammar::TypeScript, "const { [name]: g } = import.meta;\n"),
        (
            Grammar::TypeScript,
            "const { env, ...rest } = import.meta;\n",
        ),
        // The value of the assignment is `import.meta` itself.
        (
            Grammar::JavaScript,
            "let env;\nconst m = ({ env } = import.meta);\n",
        ),
        (Grammar::JavaScript, "self.define([\"a\"], f);\n"),
        (Grammar::JavaScript, "window.define(deps, f);\n"),
        (Grammar::JavaScript, "new Worker(url);\n"),
        (Grammar::JavaScript, "new Worker(...args);\n"),
        (Grammar::JavaScript, "new Worker(\"\\x6d\");\n"),
        (Grammar::JavaScript, "new Worker(`./${name}.js`);\n"),
        (Grammar::JavaScript, "new threads.Worker(url);\n"),
        (Grammar::JavaScript, "const W = Worker;\nnew W(url);\n"),
        (
            Grammar::JavaScript,
            "class W extends Worker {}\nnew W(url);\n",
        ),
        (
            Grammar::JavaScript,
            "const { Worker: W } = threads;\nnew W(url);\n",
        ),
        (
            Grammar::JavaScript,
            "import { Worker as W } from \"worker_threads\";\nnew W(url);\n",
        ),
        (
            Grammar::JavaScript,
            "import { Worker } from \"worker_threads\";\nnew Worker(url);\n",
        ),
    ] {
        assert_eq!(table(g, src).status, ImportStatus::Dynamic, "{g:?} {src}");
    }
}
