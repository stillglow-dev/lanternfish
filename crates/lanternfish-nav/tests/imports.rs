//! The import table ([`lanternfish_nav::imports`]): one rendered line per
//! bound name, per grammar, and the cases where the table must say that
//! it does not know.

use lanternfish_nav::imports::MAX_IMPORTS;
use lanternfish_nav::{Grammar, ImportStatus, ImportTable, Local, NavLimits, NavRecord, extract};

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
    // No extraction for the grammar.
    for g in [Grammar::Rust, Grammar::C, Grammar::Cpp] {
        let t = table(g, "\n");
        assert_eq!(
            (t.status, t.items.len()),
            (ImportStatus::Unsupported, 0),
            "{g:?}"
        );
    }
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

/// `export … from "m"` loads `m` as an import does, and binds no name in
/// the file.
#[test]
fn a_reexport_is_listed() {
    let src = "import d from \"mod-a\";\nexport { a, b as c } from \"mod-b\";\nexport * from './c';\nexport * as ns from \"mod-d\";\nexport {} from \"mod-e\";\nexport { default } from \"mod-f\";\n\nexport const x = d;\nexport { x as y };\n";
    let want = [
        "mod-a -> d",
        "mod-b a -> <none>",
        "mod-b b -> <none>",
        "./c -> <none>",
        "mod-d -> <none>",
        "mod-e -> <none>",
        "mod-f default -> <none>",
    ];
    for g in [Grammar::JavaScript, Grammar::TypeScript, Grammar::Tsx] {
        assert_eq!(render(g, src), want, "{g:?}");
    }
    assert_eq!(
        render(
            Grammar::TypeScript,
            "export type { T } from \"types\";\nexport { type U, v } from \"mixed\";\n"
        ),
        [
            "types T -> <none>",
            "mixed U -> <none>",
            "mixed v -> <none>"
        ]
    );
    // An export of the file's own names loads nothing, and a call inside
    // one is still seen.
    let t = table(Grammar::JavaScript, "export const b = require(\"b\");\n");
    assert_eq!((t.status, t.items.len()), (ImportStatus::Dynamic, 0));
}

/// Other calls that load a module the table does not list.
#[test]
fn loader_calls_make_the_table_partial() {
    for src in [
        "import a from \"a\";\nconst b = module.require(\"b\");\n",
        "import a from \"a\";\nconst load = createRequire(import.meta.url);\nconst b = load(\"b\");\n",
        "import a from \"a\";\nconst b = jest.requireActual(\"b\");\n",
        "import a from \"a\";\nconst b = await vi.importActual(\"b\");\n",
    ] {
        let t = table(Grammar::JavaScript, src);
        assert_eq!(
            (t.status, t.items.len()),
            (ImportStatus::Dynamic, 1),
            "{src}"
        );
    }
    // Not a load: the path of a module, and a property that is not called.
    for src in [
        "import a from \"a\";\nconst p = require.resolve(\"b\");\n",
        "import a from \"a\";\nconst r = module.require;\n",
    ] {
        assert_eq!(
            table(Grammar::JavaScript, src).status,
            ImportStatus::Complete,
            "{src}"
        );
    }
    for src in [
        "import os\nm = __import__(name)\n",
        "import importlib\nm = importlib.import_module(name)\n",
        "from importlib import import_module\nm = import_module(\"a.b\")\n",
        "import pytest\nm = pytest.importorskip(\"numpy\")\n",
    ] {
        let t = table(Grammar::Python, src);
        assert_eq!(
            (t.status, t.items.len()),
            (ImportStatus::Dynamic, 1),
            "{src}"
        );
    }
    // The words alone do not.
    let t = table(
        Grammar::Python,
        "import os\n# __import__(name)\ns = \"import_module(x)\"\nmy_import_module = 1\nf = os.import_module\n",
    );
    assert_eq!(t.status, ImportStatus::Complete);
}
