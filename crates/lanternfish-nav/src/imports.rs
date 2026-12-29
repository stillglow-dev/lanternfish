//! The import table of one parsed file: which module each import names,
//! which member of it, and the name the file binds.
//!
//! This is the input of import-aware references. An occurrence of a name
//! can then be labelled by whether its file imports the module that
//! defines it. The label never filters: a table that is not
//! [`ImportStatus::Complete`] says nothing about the file, and the
//! occurrence stays a plain name match.
//!
//! The table is part of the nav record: it holds byte ranges only and is a
//! pure function of `(grammar, content)`.
//!
//! One [`Import`] per name an import statement binds:
//!
//! | source | module | member | local |
//! |---|---|---|---|
//! | Go `import "a/b"` | `a/b` | none | [`Local::Implicit`] |
//! | Go `import x "a/b"` | `a/b` | none | `x` |
//! | Go `import . "a/b"` | `a/b` | none | [`Local::Wildcard`] |
//! | Go `import _ "a/b"` | `a/b` | none | [`Local::Unbound`] |
//! | Java `import a.b.C;` | `a.b` | `C` | `C` |
//! | Java `import a.b.*;` | `a.b` | none | [`Local::Wildcard`] |
//! | Java `import static a.b.C.m;` | `a.b.C` | `m` | `m` |
//! | Python `import a.b` | `a.b` | none | `a.b` |
//! | Python `import a.b as x` | `a.b` | none | `x` |
//! | Python `from a.b import c as d` | `a.b` | `c` | `d` |
//! | Python `from a.b import *` | `a.b` | none | [`Local::Wildcard`] |
//! | JS/TS `import d from "m"` | `m` | none | `d` |
//! | JS/TS `import * as ns from "m"` | `m` | none | `ns` |
//! | JS/TS `import {a as b} from "m"` | `m` | `a` | `b` |
//! | JS/TS `import "m"` | `m` | none | [`Local::Unbound`] |
//! | JS/TS `export … from "m"` | `m` | none | [`Local::Unbound`] |
//! | JS/TS `define(["m"], f)`, `require(["m"], f)` | `m` | none | [`Local::Unbound`] |
//! | JS/TS `new Worker("./m.js")` | `./m.js` | none | [`Local::Unbound`] |
//! | TS `/// <reference types="m" />` | `m` | none | [`Local::Unbound`] |
//! | Java `Class.forName("a.b.C")` | `a.b` | `C` | [`Local::Unbound`] |
//! | Python `from __future__ import a` | `__future__` | `a` | `a` |
//! | Rust `use a::b::C;` | `a::b` | `C` | `C` |
//! | Rust `use a::b as c;` | `a` | `b` | `c` |
//! | Rust `use a;`, `extern crate a;` | `a` | none | `a` |
//! | Rust `use a::b::*;` | `a::b` | none | [`Local::Wildcard`] |
//! | Rust `use a::B as _;` | `a` | `B` | [`Local::Unbound`] |
//! | Rust `use a::b::{C, D as E};` | `a::b` twice | `C`, `D` | `C`, `E` |
//! | Rust `use a::b::{self};` | `a` | `b` | `b` |
//! | Rust `use a::{b::C, d::*};` | `a::b`, `a::d` | `C`, none | `C`, [`Local::Wildcard`] |
//! | C, C++ `#include "a/b.h"`, `#include <a/b.h>` | `a/b.h` | none | [`Local::Unbound`] |
//!
//! A module range excludes the quotes of a string. The Go package name of
//! an import without an alias is not in the file, so its local name is
//! [`Local::Implicit`]: a reader derives it from the path or the package.
//!
//! # Rust
//!
//! One import per name a use tree binds: the member is the last name of
//! its path and the module is the path before it; a path of one name is
//! the module, with no member. `self` in a group is the group's own path.
//! `pub use`, a `use` in a function or a module body and `extern crate`
//! are imports of the file like any other; `mod x;` is not one. `crate`,
//! `self` and `super` are kept as written: nothing is resolved. A leading
//! `::` is not part of the module.
//!
//! A group spells a module in pieces (`a::{b::C, d::*}` spells `a::d`
//! as `a::` and `d`), and a range is one run of bytes. So the range of
//! a Rust module starts where the declaration's use tree starts and ends
//! where the module's last name ends: it holds the group's earlier items
//! between the pieces, and blanks and comments wherever the file has
//! them. [`rust_path`] gives the path such a range spells, and is the
//! only way to read one. A table is `Complete` only if `rust_path` gave,
//! for every module, the path the syntax tree has. The ranges of one
//! group overlap, so together they are at most
//! [`MAX_RUST_MODULE_BYTES`].
//!
//! What a macro expands to is not read. The table is
//! [`ImportStatus::Dynamic`] when the file has a macro definition or a
//! macro call with a `use` or `extern` token in it, a call of `include!`,
//! or a macro call where items go (in the file or in a module body, as
//! `cfg_if! { .. }` or `imports!();`). A macro call in a function body
//! with no such token is taken not to import, and attribute macros and
//! derives are taken not to: a `use` that only such a macro writes is
//! not seen. A path used in full (`a::b::c()`) needs no `use` and is not
//! an import.
//!
//! # C and C++
//!
//! The module is the path between the quotes or the angle brackets, as
//! written; the two forms are not told apart. An include under `#if` or
//! in a function body is listed like any other. A `using` declaration or
//! directive loads nothing: it names what an include already declared.
//!
//! The table is [`ImportStatus::Dynamic`] when the file has an include
//! whose argument is not a path (`#include MACRO`), `#import` or
//! `#include_next`, or a line that starts as a C++ module declaration
//! does (`import a.b;`, `import <a>;`, `export import :p;`, `module a;`,
//! with comments and line breaks between: C++ modules are not read, and a
//! header may be parsed as C, so the content is scanned for them). The parser does not see every spelling of
//! a directive the language allows (the name over two lines, a comment
//! after the `#`, `%:` and `??=`), so the content is also scanned for
//! them: an include directive outside a comment or a string that the
//! tree does not have as an include it read makes the table `Dynamic`.
//! A path with a line break in it, or in a string with a prefix, is not
//! read.
//!
//! # Not complete
//!
//! Never a ground for "this file does not import it":
//!
//! - a file with parse errors or an import statement of a form that is
//!   not read, or more than [`MAX_IMPORTS`] imports;
//! - a loader whose module is not listed, by its name wherever it is
//!   used, taken out of an object or bound by an import under another
//!   name. JavaScript and TypeScript: `require`, `import(`,
//!   `importScripts`, `createRequire`, the loaders of jest and vitest, a
//!   `Worker` made of what is no plain literal or given another name,
//!   `import.meta.glob`, SystemJS, an AMD `define` given another name or
//!   a list that is not written in the call. Python:
//!   `__import__`, `import_module`, `spec_from_file_location` and their
//!   kind. Java: `Class.forName` of what is no plain literal, a class
//!   loader's `loadClass`, `ServiceLoader`, a module declaration. Go:
//!   `//go:linkname`;
//! - TypeScript's `/// <reference path="…" />`, and a JSX pragma;
//! - the Rust and C cases above.
//!
//! A name that is not written plainly (an escape in a string, a space or
//! a comment inside a dotted name) is a form that is not read: its bytes
//! would not be the module's name.
//!
//! # What a complete table does not show
//!
//! These are known, and a reader must not take the table for more:
//!
//! - a C or C++ header reached through another header: only the file's own
//!   includes are listed;
//! - a build that maps a package to a directory of another name (Python
//!   `package_dir`), or one import name to another module: names are kept
//!   as written;
//! - a loader reached in a way that spells none of the names above.

use std::borrow::Cow;

use tree_sitter::Node;

use crate::lang::Grammar;

/// Most imports of one file; a file with more has no table
/// ([`ImportStatus::TooMany`]), never a cut one.
pub const MAX_IMPORTS: usize = 4096;

/// Most bytes the module ranges of one Rust file cover together. The
/// ranges of a group overlap, so reading them all back costs this, not
/// the file's length; a file over it has no table
/// ([`ImportStatus::Unreadable`]).
pub const MAX_RUST_MODULE_BYTES: usize = 1 << 20;

/// A byte range of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Span {
    pub start: u32,
    pub len: u32,
}

impl Span {
    /// The bytes of `content` this span covers; none when the span is
    /// not inside `content` (a record made for other bytes).
    pub fn get<'a>(&self, content: &'a [u8]) -> Option<&'a [u8]> {
        let start = self.start as usize;
        content.get(start..start.checked_add(self.len as usize)?)
    }

    /// [`Span::get`], empty when the span is not inside `content`.
    pub fn of<'a>(&self, content: &'a [u8]) -> &'a [u8] {
        self.get(content).unwrap_or_default()
    }
}

/// The name an import binds in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Local {
    /// This name, as written.
    Named(Span),
    /// The module's own name, which the file does not spell (Go).
    Implicit,
    /// Every exported name of the module, unqualified.
    Wildcard,
    /// No name (a Go blank import, a side-effect import).
    Unbound,
}

/// One name bound by an import statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Import {
    /// The module, package or source file named.
    pub module: Span,
    /// The member of the module that is imported, when the statement
    /// names one.
    pub member: Option<Span>,
    /// The name bound in this file.
    pub local: Local,
}

/// Whether [`ImportTable::items`] is every import of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImportStatus {
    /// Every import statement of the file is listed.
    Complete,
    /// The grammar has no import extraction. Every grammar has one now;
    /// the status stays for the record's encoding.
    Unsupported,
    /// The file did not parse, parsed with errors, or has an import
    /// statement of a form that is not read.
    Unreadable,
    /// More than [`MAX_IMPORTS`] imports.
    TooMany,
    /// The file also loads modules in a way that is not listed
    /// (`require(`, `import(`, a Rust macro that can import, a C include
    /// that is not a path, a C++ module).
    Dynamic,
}

/// The imports of one file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImportTable {
    pub status: ImportStatus,
    /// In file order. Empty unless `status` is `Complete` or `Dynamic`.
    pub items: Vec<Import>,
}

impl ImportTable {
    /// A table that says nothing about the file.
    pub fn unknown(status: ImportStatus) -> Self {
        ImportTable {
            status,
            items: Vec::new(),
        }
    }
}

/// The import table of a parsed tree. `has_errors` is the record's flag.
pub(crate) fn collect(
    grammar: Grammar,
    root: Node<'_>,
    content: &[u8],
    has_errors: bool,
) -> ImportTable {
    let family = match grammar {
        Grammar::Go => Family::Go,
        Grammar::Java => Family::Java,
        Grammar::Python => Family::Python,
        Grammar::JavaScript | Grammar::TypeScript | Grammar::Tsx => Family::Js,
        Grammar::Rust => Family::Rust,
        Grammar::C => Family::C,
        Grammar::Cpp => Family::Cpp,
    };
    if has_errors {
        return ImportTable::unknown(ImportStatus::Unreadable);
    }
    let mut out = Out {
        content,
        items: Vec::new(),
        dynamic: false,
        rust_bytes: 0,
        directives: match family {
            Family::C | Family::Cpp => Directives::scan(content),
            _ => Directives::default(),
        },
    };
    // Iterative pre-order walk: nesting depth cannot overflow our stack.
    // An import statement is read and not descended into. `up` holds the
    // ancestors of the node at hand, the root first: `Node::parent`
    // descends from the root, so asking a node for it costs its depth.
    let mut cursor = root.walk();
    let mut up: Vec<Node<'_>> = Vec::new();
    'walk: loop {
        let node = cursor.node();
        let read = match family.read(node, &up, &mut out) {
            Ok(read) => read,
            Err(Unread) => return ImportTable::unknown(ImportStatus::Unreadable),
        };
        if out.items.len() > MAX_IMPORTS {
            return ImportTable::unknown(ImportStatus::TooMany);
        }
        if !read && cursor.goto_first_child() {
            up.push(node);
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                continue 'walk;
            }
            if !cursor.goto_parent() {
                break 'walk;
            }
            up.pop();
        }
    }
    // The record stores modules in file order; a tree that gave another
    // order is not one this module understands.
    if !out.items.is_sorted_by_key(|i| i.module.start) {
        return ImportTable::unknown(ImportStatus::Unreadable);
    }
    ImportTable {
        status: if out.dynamic || out.directives.any_unseen() {
            ImportStatus::Dynamic
        } else {
            ImportStatus::Complete
        },
        items: out.items,
    }
}

/// An import statement of a form this module does not read. The file then
/// has no table: a guessed or partial one could wrongly say "not
/// imported".
struct Unread;

struct Out<'a> {
    content: &'a [u8],
    items: Vec<Import>,
    dynamic: bool,
    /// Rust: the bytes the module ranges cover so far.
    rust_bytes: usize,
    /// C and C++: the include directives a scan of the content found.
    directives: Directives,
}

impl Out<'_> {
    fn push(&mut self, module: Span, member: Option<Span>, local: Local) {
        // Past the cap nothing more is kept; `collect` then drops them all.
        if self.items.len() <= MAX_IMPORTS {
            self.items.push(Import {
                module,
                member,
                local,
            });
        }
    }

    /// The range of a string literal without its quotes.
    fn unquoted(&self, node: Node<'_>) -> Result<Span, Unread> {
        let (start, end) = (node.start_byte(), node.end_byte());
        let text = &self.content[start..end];
        match (text.first(), text.last()) {
            (Some(a), Some(b)) if text.len() >= 2 && a == b && b"\"'`".contains(a) => {
                // An escape spells a name its bytes do not show
                // (`"encoding\x2fjson"`). A Go raw string has none.
                if *a != b'`' && text.contains(&b'\\') {
                    return Err(Unread);
                }
                span(start + 1, end - 1)
            }
            _ => Err(Unread),
        }
    }
}

fn span(start: usize, end: usize) -> Result<Span, Unread> {
    match (u32::try_from(start), u32::try_from(end - start)) {
        // An empty range names nothing (`import ""`).
        (Ok(start), Ok(len)) if len > 0 => Ok(Span { start, len }),
        _ => Err(Unread),
    }
}

fn span_of(node: Node<'_>) -> Result<Span, Unread> {
    span(node.start_byte(), node.end_byte())
}

/// The range of a dotted name, when its bytes are the name: the grammars
/// allow spaces, line breaks and comments between the parts
/// (`java . util`, `os . path`), and such a range would not read as the
/// module it names.
fn dotted(node: Node<'_>, out: &Out<'_>) -> Result<Span, Unread> {
    let text = &out.content[node.start_byte()..node.end_byte()];
    if text
        .iter()
        .any(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'#' | b'\\' | b'*'))
    {
        return Err(Unread);
    }
    span_of(node)
}

/// The first direct child of this kind (named or not).
fn child_of_kind<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut c = node.walk();
    if c.goto_first_child() {
        loop {
            if c.node().kind() == kind {
                return Some(c.node());
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
    None
}

/// The named children of `node`, with the field each is in.
fn named_children<'t>(node: Node<'t>) -> Vec<(Option<&'t str>, Node<'t>)> {
    let mut out = Vec::new();
    let mut c = node.walk();
    if c.goto_first_child() {
        loop {
            if c.node().is_named() {
                out.push((c.field_name(), c.node()));
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
    out
}

/// Whether `node` has a direct child of this kind (named or not).
fn has_child(node: Node<'_>, kind: &str) -> bool {
    let mut c = node.walk();
    if c.goto_first_child() {
        loop {
            if c.node().kind() == kind {
                return true;
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
    false
}

/// Names that load a module the table does not list, as an identifier, a
/// property (`module.require`, `jest.requireActual`, `vi.importActual`),
/// a key that is taken out of an object (`const {require: r} = module`)
/// or a name an import binds, under whatever local name; `createRequire`
/// makes such a function, and `importOriginal` is what vitest passes to a
/// mock's factory.
const JS_LOADERS: [&[u8]; 9] = [
    b"require",
    b"requirejs",
    b"importScripts",
    b"createRequire",
    b"requireActual",
    b"importActual",
    b"importOriginal",
    b"requireMock",
    b"importMock",
];

/// The constructors that load the script their first argument names. The
/// names are common ones (a job queue's worker, a class of the file), so
/// a use counts by what it does: [`js_plain_worker`], [`js_new_worker`].
const JS_WORKERS: [&[u8]; 2] = [b"Worker", b"SharedWorker"];

/// The same for Python; `importorskip` is pytest's, and returns the
/// module.
const PYTHON_LOADERS: [&[u8]; 13] = [
    b"__import__",
    b"import_module",
    b"importorskip",
    b"find_spec",
    b"spec_from_file_location",
    b"spec_from_loader",
    b"module_from_spec",
    b"load_module",
    b"load_source",
    b"SourceFileLoader",
    b"SourcelessFileLoader",
    b"run_module",
    b"run_path",
];

fn text<'a>(node: Node<'_>, content: &'a [u8]) -> &'a [u8] {
    &content[node.start_byte()..node.end_byte()]
}

#[derive(Clone, Copy)]
enum Family {
    Go,
    Java,
    Python,
    Js,
    Rust,
    C,
    Cpp,
}

impl Family {
    /// Read `node` if it is an import statement: `Ok(true)` when it was
    /// one (the walk does not descend into it). `up` holds the node's
    /// ancestors, its parent last.
    fn read(self, node: Node<'_>, up: &[Node<'_>], out: &mut Out<'_>) -> Result<bool, Unread> {
        match (self, node.kind()) {
            (Family::Go, "import_spec") => go_spec(node, out),
            (Family::Go, "comment") => {
                // `//go:linkname f a/b.g` uses a package that no import
                // names.
                out.dynamic |= text(node, out.content).starts_with(b"//go:linkname");
                return Ok(false);
            }
            (Family::Java, "import_declaration") => java_import(node, out),
            (Family::Java, "method_invocation") => {
                java_call(node, out);
                return Ok(false);
            }
            (Family::Java, "method_reference") => {
                // `Class::forName`, `loader::loadClass`.
                let t = text(node, out.content);
                out.dynamic |= [&b"forName"[..], b"loadClass", b"findClass"]
                    .iter()
                    .any(|n| t.ends_with(n));
                return Ok(false);
            }
            (Family::Java, "identifier" | "type_identifier") => {
                // What a `ServiceLoader` loads is named in the build.
                out.dynamic |= text(node, out.content) == b"ServiceLoader";
                return Ok(false);
            }
            (Family::Java, "module_declaration") => {
                // `requires a.b;`, `provides a.B with c.D;`.
                out.dynamic = true;
                return Ok(false);
            }
            (Family::Python, "import_statement") => python_import(node, out),
            (Family::Python, "import_from_statement") => python_from(node, out, None),
            (Family::Python, "future_import_statement") => {
                let module = child_of_kind(node, "__future__").ok_or(Unread)?;
                python_from(node, out, Some(span_of(module)?))
            }
            (Family::Python, "identifier") => {
                // `__import__("m")`, `importlib.import_module("m")`: a
                // module that is not listed. Any use of the names counts;
                // one inside an import statement is not walked.
                out.dynamic |= PYTHON_LOADERS.contains(&text(node, out.content));
                return Ok(false);
            }
            (Family::Python, "string_content") => {
                // `getattr(importlib, "import_module")`.
                out.dynamic |= PYTHON_LOADERS.contains(&text(node, out.content));
                return Ok(false);
            }
            (Family::Js, "import_statement") => js_import(node, out),
            (Family::Js, "export_statement") => {
                // `export … from "m"` loads m; another export is walked.
                let Some(source) = node.child_by_field_name("source") else {
                    return Ok(false);
                };
                let module = out.unquoted(source)?;
                out.push(module, None, Local::Unbound);
                Ok(())
            }
            (Family::Js, "call_expression") => {
                // The arguments are still walked.
                js_call(node, out)?;
                return Ok(false);
            }
            (Family::Js, "import") => {
                // `import("m")`, also in a type: a load that is not
                // listed. The word of an import statement is not walked;
                // `import.meta` and `import a = N.b` load nothing.
                out.dynamic |= !up
                    .last()
                    .is_some_and(|p| matches!(p.kind(), "meta_property" | "import_alias"));
                return Ok(false);
            }
            (
                Family::Js,
                "identifier"
                | "shorthand_property_identifier"
                | "shorthand_property_identifier_pattern",
            ) => {
                // `require` however it is used (called, passed on, made
                // with `createRequire`) loads modules that are not listed.
                let name = text(node, out.content);
                out.dynamic |= JS_LOADERS.contains(&name)
                    || (JS_WORKERS.contains(&name) && !js_plain_worker(node, up))
                    || (name == b"define" && !js_plain_define(node, up));
                return Ok(false);
            }
            (Family::Js, "member_expression") => {
                // `module.require(...)`, `import.meta.glob(...)`.
                if let Some(p) = node.child_by_field_name("property") {
                    let name = text(p, out.content);
                    let of = |kind: &str| {
                        node.child_by_field_name("object")
                            .is_some_and(|o| o.kind() == kind)
                    };
                    out.dynamic |= JS_LOADERS.contains(&name)
                        || (JS_WORKERS.contains(&name) && !js_plain_worker(node, up))
                        || (of("meta_property") && name.starts_with(b"glob"));
                }
                return Ok(false);
            }
            (Family::Js, "meta_property") => {
                // `import.meta` under another name (`m.glob`).
                out.dynamic |= text(node, out.content).starts_with(b"import")
                    && !js_plain_meta(up, out.content);
                return Ok(false);
            }
            (Family::Js, "new_expression") => {
                // The arguments are still walked.
                js_new_worker(node, out);
                return Ok(false);
            }
            (Family::Js, "pair_pattern") => {
                // `const { require: r } = module`, `{ ["require"]: r }`.
                if let Some(key) = node.child_by_field_name("key") {
                    out.dynamic |= js_key(key, out.content).may_load();
                }
                return Ok(false);
            }
            (Family::Js, "variable_declarator" | "assignment_expression") => {
                // `const { [name]: r } = module`. Looked at here, once,
                // and not at each key of the pattern.
                out.dynamic |= js_takes_any_of_module(node, out.content);
                return Ok(false);
            }
            (Family::Js, "subscript_expression") => {
                // `module["require"]`, `module[name]`.
                let object = node.child_by_field_name("object").ok_or(Unread)?;
                let index = node.child_by_field_name("index").ok_or(Unread)?;
                let key = js_key(index, out.content);
                out.dynamic |= key.may_load()
                    || (matches!(key, Key::Computed) && text(object, out.content) == b"module");
                return Ok(false);
            }
            (Family::Js, "comment") => {
                js_comment(node, out);
                return Ok(false);
            }
            (Family::Rust, "use_declaration") => rust_use(node, out),
            (Family::Rust, "extern_crate_declaration") => rust_extern_crate(node, out),
            (Family::Rust, "macro_invocation" | "macro_definition") => {
                // Not descended into: its tokens are looked at here.
                out.dynamic |= rust_macro_can_import(node, out.content);
                Ok(())
            }
            (Family::Rust, "source_file" | "declaration_list") => {
                out.dynamic |= rust_has_item_macro(node);
                return Ok(false);
            }
            (Family::C | Family::Cpp, "preproc_include") => c_include(node, out),
            (
                Family::C | Family::Cpp,
                "comment" | "string_literal" | "raw_string_literal" | "char_literal"
                | "system_lib_string",
            ) => {
                // A directive spelled in here is text.
                out.directives.seen_in(node.start_byte(), node.end_byte());
                return Ok(false);
            }
            _ => return Ok(false),
        }
        .map(|()| true)
    }
}

fn go_spec(node: Node<'_>, out: &mut Out<'_>) -> Result<(), Unread> {
    let path = node.child_by_field_name("path").ok_or(Unread)?;
    let module = out.unquoted(path)?;
    let local = match node.child_by_field_name("name") {
        None => Local::Implicit,
        Some(n) => match n.kind() {
            "dot" => Local::Wildcard,
            "blank_identifier" => Local::Unbound,
            "package_identifier" => Local::Named(span_of(n)?),
            _ => return Err(Unread),
        },
    };
    out.push(module, None, local);
    Ok(())
}

fn java_import(node: Node<'_>, out: &mut Out<'_>) -> Result<(), Unread> {
    let wildcard = has_child(node, "asterisk");
    let mut names = named_children(node)
        .into_iter()
        .map(|(_, n)| n)
        .filter(|n| matches!(n.kind(), "scoped_identifier" | "identifier"));
    let (Some(name), None) = (names.next(), names.next()) else {
        return Err(Unread);
    };
    // The whole name, plainly written.
    dotted(name, out)?;
    if wildcard {
        out.push(span_of(name)?, None, Local::Wildcard);
        return Ok(());
    }
    match name.kind() {
        // `import a.b.C;`: C of a.b.
        "scoped_identifier" => {
            let scope = name.child_by_field_name("scope").ok_or(Unread)?;
            let last = name.child_by_field_name("name").ok_or(Unread)?;
            let last = span_of(last)?;
            out.push(span_of(scope)?, Some(last), Local::Named(last));
        }
        // `import Top;`: a class of the unnamed package.
        _ => {
            let s = span_of(name)?;
            out.push(s, None, Local::Named(s));
        }
    }
    Ok(())
}

/// `name` or `name as alias` in a Python import list: the name and what
/// it is bound to.
fn python_name(node: Node<'_>, out: &Out<'_>) -> Result<(Span, Span), Unread> {
    match node.kind() {
        "dotted_name" => {
            let s = dotted(node, out)?;
            Ok((s, s))
        }
        "aliased_import" => {
            let name = node.child_by_field_name("name").ok_or(Unread)?;
            let alias = node.child_by_field_name("alias").ok_or(Unread)?;
            Ok((dotted(name, out)?, span_of(alias)?))
        }
        _ => Err(Unread),
    }
}

fn python_import(node: Node<'_>, out: &mut Out<'_>) -> Result<(), Unread> {
    let mut any = false;
    for (field, child) in named_children(node) {
        if field == Some("name") {
            let (module, local) = python_name(child, out)?;
            out.push(module, None, Local::Named(local));
            any = true;
        } else if !matches!(child.kind(), "comment" | "line_continuation") {
            return Err(Unread);
        }
    }
    if any { Ok(()) } else { Err(Unread) }
}

/// `from module import names`; `future` is the module of a
/// `from __future__ import`, which has no `module_name` field.
fn python_from(node: Node<'_>, out: &mut Out<'_>, future: Option<Span>) -> Result<(), Unread> {
    let module = match future {
        Some(m) => m,
        None => dotted(node.child_by_field_name("module_name").ok_or(Unread)?, out)?,
    };
    let mut any = false;
    for (field, child) in named_children(node) {
        match (field, child.kind()) {
            (Some("module_name"), _) | (None, "comment" | "line_continuation") => {}
            (Some("name"), _) => {
                let (member, local) = python_name(child, out)?;
                // `from importlib import import_module as im`.
                out.dynamic |= PYTHON_LOADERS.contains(&member.of(out.content));
                out.push(module, Some(member), Local::Named(local));
                any = true;
            }
            (None, "wildcard_import") => {
                out.push(module, None, Local::Wildcard);
                any = true;
            }
            _ => return Err(Unread),
        }
    }
    if any { Ok(()) } else { Err(Unread) }
}

fn js_import(node: Node<'_>, out: &mut Out<'_>) -> Result<(), Unread> {
    let mut module = None;
    let mut clauses = Vec::new();
    for (field, child) in named_children(node) {
        match (field, child.kind()) {
            (Some("source"), "string") => module = Some(out.unquoted(child)?),
            (None, "import_clause" | "import_require_clause") => clauses.push(child),
            // `with { type: "json" }` and comments say nothing about names.
            (None, "import_attribute" | "comment") => {}
            _ => return Err(Unread),
        }
    }
    let before = out.items.len();
    for clause in &clauses {
        if clause.kind() == "import_require_clause" {
            // TypeScript `import x = require("m")`.
            let mut local = None;
            for (field, child) in named_children(*clause) {
                match (field, child.kind()) {
                    (Some("source"), "string") => module = Some(out.unquoted(child)?),
                    (None, "identifier") => local = Some(span_of(child)?),
                    _ => return Err(Unread),
                }
            }
            let (Some(module), Some(local)) = (module, local) else {
                return Err(Unread);
            };
            out.push(module, None, Local::Named(local));
            continue;
        }
        let module = module.ok_or(Unread)?;
        for (_, child) in named_children(*clause) {
            match child.kind() {
                // The default export, bound to this name.
                "identifier" => out.push(module, None, Local::Named(span_of(child)?)),
                "namespace_import" => {
                    let mut ids = named_children(child)
                        .into_iter()
                        .filter(|(_, n)| n.kind() == "identifier");
                    let (Some((_, id)), None) = (ids.next(), ids.next()) else {
                        return Err(Unread);
                    };
                    out.push(module, None, Local::Named(span_of(id)?));
                }
                "named_imports" => {
                    for (_, spec) in named_children(child) {
                        match spec.kind() {
                            "import_specifier" => {
                                let name = spec.child_by_field_name("name").ok_or(Unread)?;
                                let local = spec.child_by_field_name("alias").unwrap_or(name);
                                if !matches!(
                                    name.kind(),
                                    "identifier" | "type_identifier" | "default"
                                ) || !matches!(local.kind(), "identifier" | "type_identifier")
                                {
                                    // `import { "a b" as c }`: a string name.
                                    return Err(Unread);
                                }
                                // `import { createRequire as r }`.
                                // A `Worker` under its own name is seen
                                // where it is used.
                                let named = text(name, out.content);
                                out.dynamic |= JS_LOADERS.contains(&named)
                                    || (JS_WORKERS.contains(&named)
                                        && text(local, out.content) != named);
                                out.push(
                                    module,
                                    Some(span_of(name)?),
                                    Local::Named(span_of(local)?),
                                );
                            }
                            "comment" => {}
                            _ => return Err(Unread),
                        }
                    }
                }
                "comment" => {}
                _ => return Err(Unread),
            }
        }
    }
    if clauses.is_empty() {
        // `import "m"`: loaded for its effects.
        out.push(module.ok_or(Unread)?, None, Local::Unbound);
    } else if out.items.len() == before && out.items.len() <= MAX_IMPORTS {
        // `import {} from "m"` binds nothing.
        out.push(module.ok_or(Unread)?, None, Local::Unbound);
    }
    Ok(())
}

/// The value of a JavaScript string literal between its quotes; none when
/// an escape in it is not one that is read here.
fn js_unescape(t: &[u8]) -> Option<Cow<'_, [u8]>> {
    if !t.contains(&b'\\') {
        return Some(Cow::Borrowed(t));
    }
    let hex = |d: &[u8]| {
        let d = std::str::from_utf8(d).ok()?;
        d.bytes()
            .all(|b| b.is_ascii_hexdigit())
            .then(|| u32::from_str_radix(d, 16).ok())?
    };
    let mut out = Vec::with_capacity(t.len());
    let mut rest = t;
    while let Some((&b, after)) = rest.split_first() {
        rest = after;
        if b != b'\\' {
            out.push(b);
            continue;
        }
        let (&e, after) = rest.split_first()?;
        rest = after;
        let code = match e {
            b'n' => 0x0a,
            b't' => 0x09,
            b'r' => 0x0d,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'v' => 0x0b,
            b'x' => {
                let code = hex(rest.get(..2)?)?;
                rest = &rest[2..];
                code
            }
            b'u' if rest.first() == Some(&b'{') => {
                // At most six digits say a code point; more are zeros.
                let end = rest.iter().take(10).position(|b| *b == b'}')?;
                let code = hex(&rest[1..end])?;
                rest = &rest[end + 1..];
                code
            }
            b'u' => {
                let code = hex(rest.get(..4)?)?;
                rest = &rest[4..];
                code
            }
            // `\0`, and the old octal form: at most `\377`.
            b'0'..=b'7' => {
                let mut code = u32::from(e - b'0');
                while let Some((d @ b'0'..=b'7', after)) = rest.split_first()
                    && code * 8 + u32::from(d - b'0') <= 0o377
                {
                    code = code * 8 + u32::from(d - b'0');
                    rest = after;
                }
                code
            }
            // A line continuation.
            b'\n' => continue,
            b'\r' => {
                rest = rest.strip_prefix(b"\n").unwrap_or(rest);
                continue;
            }
            // Any other character is itself (U+2028 continues the line: no
            // name asked for holds one).
            _ => {
                out.push(e);
                continue;
            }
        };
        // Half of a surrogate pair is no part of a name asked for.
        let c = char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER);
        out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
    }
    Some(Cow::Owned(out))
}

/// What a key of a pattern or the index of a subscript takes.
enum Key<'a> {
    /// The property of this name (`a`, `"a"`, `["a"]`, `` `a` ``, `1`).
    Name(Cow<'a, [u8]>),
    /// What an expression gives.
    Computed,
    /// A name written with an escape that is not read.
    Unread,
}

impl Key<'_> {
    /// Whether the property it names loads modules, or may.
    fn may_load(&self) -> bool {
        match self {
            Key::Name(n) => JS_LOADERS.contains(&n.as_ref()) || JS_WORKERS.contains(&n.as_ref()),
            Key::Computed => false,
            Key::Unread => true,
        }
    }

    /// Whether it takes a property of `import.meta` that loads nothing.
    fn plain_of_meta(&self) -> bool {
        matches!(self, Key::Name(n) if !n.starts_with(b"glob")) && !self.may_load()
    }
}

fn js_key<'a>(node: Node<'_>, content: &'a [u8]) -> Key<'a> {
    let node = if node.kind() == "computed_property_name" {
        let mut inner = named_children(node);
        inner.retain(|(_, n)| n.kind() != "comment");
        match inner[..] {
            [(_, n)] => n,
            _ => return Key::Computed,
        }
    } else {
        node
    };
    let t = text(node, content);
    let name = match node.kind() {
        "string" => &t[1..t.len().max(2) - 1],
        "template_string" if !has_child(node, "template_substitution") => &t[1..t.len().max(2) - 1],
        // `requ\u0069re` is `require`.
        "property_identifier" | "private_property_identifier" | "number" => t,
        _ => return Key::Computed,
    };
    js_unescape(name).map_or(Key::Unread, Key::Name)
}

/// Whether `node`, a declarator or an assignment, takes a property of
/// `module` by a key that is computed: `const { [name]: r } = module`.
fn js_takes_any_of_module(node: Node<'_>, content: &[u8]) -> bool {
    let (to, from) = if node.kind() == "variable_declarator" {
        ("name", "value")
    } else {
        ("left", "right")
    };
    let field = |f: &str| node.child_by_field_name(f);
    let (Some(to), Some(from)) = (field(to), field(from)) else {
        return false;
    };
    to.kind() == "object_pattern"
        && text(from, content) == b"module"
        && named_children(to).into_iter().any(|(_, n)| {
            n.kind() == "pair_pattern"
                && n.child_by_field_name("key")
                    .is_some_and(|k| matches!(js_key(k, content), Key::Computed))
        })
}

/// Whether an `import.meta` whose ancestors are `up` is used where the file shows what it
/// takes of it: a property ([`Family::read`] looks at its name), an
/// index that is a plain name, or names in a pattern, none of them a
/// loader's (`import.meta.glob`). Anywhere else it may be given another
/// name.
fn js_plain_meta(up: &[Node<'_>], content: &[u8]) -> bool {
    let Some(p) = up.last() else {
        return false;
    };
    let plain = |key: Node<'_>| js_key(key, content).plain_of_meta();
    let pattern = match p.kind() {
        "member_expression" => return true,
        "subscript_expression" => return p.child_by_field_name("index").is_some_and(plain),
        "variable_declarator" => p.child_by_field_name("name"),
        // The value of the assignment is `import.meta`: only where nothing
        // takes it, `({ env } = import.meta);`.
        "assignment_expression"
            if matches!(up, [.., s, e, _] if s.kind() == "expression_statement"
                && e.kind() == "parenthesized_expression") =>
        {
            p.child_by_field_name("left")
        }
        _ => None,
    };
    let Some(pattern) = pattern.filter(|n| n.kind() == "object_pattern") else {
        return false;
    };
    let short = |n: Node<'_>| {
        let name = text(n, content);
        n.kind() == "shorthand_property_identifier_pattern"
            && !name.starts_with(b"glob")
            && !name.contains(&b'\\')
    };
    named_children(pattern)
        .into_iter()
        .all(|(_, n)| match n.kind() {
            "comment" => true,
            // `{ env = 1 }`.
            "object_assignment_pattern" => n.child_by_field_name("left").is_some_and(short),
            "pair_pattern" => n.child_by_field_name("key").is_some_and(plain),
            _ => short(n),
        })
}

/// Whether the name `define` at `node` is used where it loads nothing by
/// itself: called ([`js_call`] reads that), asked for with `typeof`, or
/// with a property taken (`define.amd`). Anywhere else it may be given
/// another name.
fn js_plain_define(node: Node<'_>, up: &[Node<'_>]) -> bool {
    let Some(p) = up.last() else {
        return false;
    };
    match p.kind() {
        "call_expression" => is_field(*p, "function", node),
        "member_expression" => is_field(*p, "object", node),
        "unary_expression" => child_of_kind(*p, "typeof").is_some(),
        _ => false,
    }
}

/// Whether `node` is what `parent` has in `field`.
fn is_field(parent: Node<'_>, field: &str, node: Node<'_>) -> bool {
    parent
        .child_by_field_name(field)
        .is_some_and(|c| c.id() == node.id())
}

/// Whether `Worker` at `node` (the name, or `threads.Worker`) is used
/// where it loads nothing by itself: constructed ([`js_new_worker`] reads
/// that), asked about, exported, a JSX element, or the name being bound
/// here, whose uses are seen as uses of `Worker`. Anywhere else it may be
/// given another name (`const W = Worker`, `class W extends Worker`).
fn js_plain_worker(node: Node<'_>, up: &[Node<'_>]) -> bool {
    if node.kind() == "shorthand_property_identifier_pattern" {
        // `const { Worker } = threads`.
        return true;
    }
    let Some(p) = up.last() else {
        return false;
    };
    match p.kind() {
        "new_expression" => is_field(*p, "constructor", node),
        "unary_expression" => child_of_kind(*p, "typeof").is_some(),
        "binary_expression" => {
            is_field(*p, "right", node) && child_of_kind(*p, "instanceof").is_some()
        }
        "class_declaration"
        | "class"
        | "function_declaration"
        | "function_expression"
        | "variable_declarator" => is_field(*p, "name", node),
        "formal_parameters" | "export_specifier" | "type_query" => true,
        "required_parameter" | "optional_parameter" => is_field(*p, "pattern", node),
        "jsx_opening_element" | "jsx_closing_element" | "jsx_self_closing_element" => {
            is_field(*p, "name", node)
        }
        _ => false,
    }
}

/// `new Worker("./w.js")` loads the script it names. A plain literal that
/// is a path or a URL is listed, as an import of it would be; another one
/// may be the name of a queue or a pool as well, and is not. What is no
/// plain literal makes the table partial.
fn js_new_worker(node: Node<'_>, out: &mut Out<'_>) {
    let Some(made) = node.child_by_field_name("constructor") else {
        return;
    };
    let name = match made.kind() {
        "member_expression" => made.child_by_field_name("property"),
        _ => Some(made),
    };
    if !name.is_some_and(|n| JS_WORKERS.contains(&text(n, out.content))) {
        return;
    }
    let first = node.child_by_field_name("arguments").and_then(|args| {
        named_children(args)
            .into_iter()
            .map(|(_, n)| n)
            .find(|n| n.kind() != "comment")
    });
    // `new Worker()` names nothing.
    let Some(first) = first else {
        return;
    };
    if first.kind() != "string" {
        out.dynamic = true;
        return;
    }
    if first.end_byte() - first.start_byte() == 2 {
        return;
    }
    match out.unquoted(first) {
        Ok(module) => {
            let t = module.of(out.content);
            if matches!(t[0], b'.' | b'/') || t.contains(&b':') {
                out.push(module, None, Local::Unbound);
            }
        }
        Err(Unread) => out.dynamic = true,
    }
}

/// The calls that load what an array names: AMD's
/// `define([name,] ["a", "b"], factory)` and `require(["a"], callback)`.
/// The specifiers are listed; one that is not a plain string makes the
/// table partial, as does a list that is not written there. Only the bare
/// names and those of `window` and `globalThis` are the loader: `define`
/// of another object (`registry.define(["title"])`,
/// `customElements.define`) names no module, and one of an object that
/// may be the global one makes the table partial. SystemJS's loads are
/// not read.
fn js_call(node: Node<'_>, out: &mut Out<'_>) -> Result<(), Unread> {
    let function = node.child_by_field_name("function").ok_or(Unread)?;
    let mut name = text(function, out.content);
    let mut plain = true;
    if function.kind() == "member_expression" {
        let object = function.child_by_field_name("object").ok_or(Unread)?;
        let property = function.child_by_field_name("property").ok_or(Unread)?;
        name = text(property, out.content);
        let object_name = text(object, out.content);
        plain = matches!(object_name, b"window" | b"globalThis");
        if !plain && name == b"define" {
            out.dynamic |= matches!(object_name, b"self" | b"global" | b"root");
            return Ok(());
        }
        if object_name.ends_with(b"System")
            && matches!(name, b"import" | b"register" | b"registerDynamic")
        {
            out.dynamic = true;
            return Ok(());
        }
    }
    let define = name == b"define";
    if !define && !matches!(name, b"require" | b"requirejs") {
        return Ok(());
    }
    let Some(args) = node.child_by_field_name("arguments") else {
        return Ok(());
    };
    let mut args = named_children(args);
    args.retain(|(_, n)| n.kind() != "comment");
    let mut args = args.into_iter().map(|(_, n)| n).peekable();
    if define && args.peek().is_some_and(|n| n.kind() == "string") {
        args.next();
    }
    let Some(first) = args.next() else {
        return Ok(());
    };
    if first.kind() != "array" {
        // `define(factory)` lists nothing; `define(deps, factory)` and
        // `define(...args)` list what is not written here.
        out.dynamic |= define && (args.next().is_some() || first.kind() == "spread_element");
        return Ok(());
    }
    if !plain {
        // `loader.require(["a"])`: the property's name says a loader is
        // here, not which.
        out.dynamic = true;
        return Ok(());
    }
    for (_, item) in named_children(first) {
        match item.kind() {
            "comment" => {}
            // The loader's own names are no modules; `require` is a way
            // to load others.
            "string" => match text(item, out.content) {
                b"\"exports\"" | b"'exports'" | b"\"module\"" | b"'module'" => {}
                b"\"require\"" | b"'require'" => out.dynamic = true,
                _ => match out.unquoted(item) {
                    Ok(module) => out.push(module, None, Local::Unbound),
                    Err(Unread) => out.dynamic = true,
                },
            },
            _ => out.dynamic = true,
        }
    }
    Ok(())
}

/// The comments that load a module: TypeScript's
/// `/// <reference types="m" />`, whose name is listed, and
/// `/// <reference path="a.d.ts" />`, a file relative to this one without
/// a mark that says so; an AMD dependency; the module a JSX pragma names.
fn js_comment(node: Node<'_>, out: &mut Out<'_>) {
    let t = text(node, out.content);
    if t.windows(b"@jsxImportSource".len())
        .any(|w| w == b"@jsxImportSource")
    {
        out.dynamic = true;
        return;
    }
    let Some(tag) = t.strip_prefix(b"///") else {
        return;
    };
    let tag = tag.trim_ascii();
    if tag.starts_with(b"<amd-dependency") {
        out.dynamic = true;
        return;
    }
    let Some(attrs) = tag.strip_prefix(b"<reference") else {
        return;
    };
    let attrs = attrs.trim_ascii();
    // The standard library is no module.
    if attrs.starts_with(b"lib") || attrs.starts_with(b"no-default-lib") {
        out.dynamic |= attrs.windows(5).any(|w| w == b"types" || w == b"path=");
        return;
    }
    // `types="m"` and nothing before it.
    let quoted = attrs.strip_prefix(b"types").and_then(|v| {
        let v = v.trim_ascii_start().strip_prefix(b"=")?.trim_ascii_start();
        let (quote, v) = v.split_first()?;
        let end = v.iter().position(|b| b == quote)?;
        let plain = matches!(quote, b'"' | b'\'')
            && !v[..end].iter().any(|b| b.is_ascii_whitespace() || *b == b'\\')
            // One attribute, `/>`.
            && v[end + 1..].trim_ascii() == b"/>";
        plain.then_some(&v[..end])
    });
    let listed = quoted.and_then(|name| {
        let start = name.as_ptr() as usize - out.content.as_ptr() as usize;
        span(start, start + name.len()).ok()
    });
    match listed {
        Some(module) => out.push(module, None, Local::Unbound),
        None => out.dynamic = true,
    }
}

/// The calls that load a class by its name: `Class.forName("a.b.C")`,
/// whose class is listed as `C` of `a.b` when a plain literal names it,
/// and a class loader's own methods. `forName` of another class
/// (`Charset.forName`) is none.
fn java_call(node: Node<'_>, out: &mut Out<'_>) {
    let Some(name) = node.child_by_field_name("name") else {
        return;
    };
    match text(name, out.content) {
        b"loadClass" | b"findClass" | b"defineClass" => {
            out.dynamic = true;
            return;
        }
        b"forName" => {}
        _ => return,
    }
    // Without an object the name is imported.
    if let Some(object) = node.child_by_field_name("object")
        && !text(object, out.content).ends_with(b"Class")
    {
        return;
    }
    let listed = node.child_by_field_name("arguments").and_then(|args| {
        let first = named_children(args)
            .into_iter()
            .map(|(_, n)| n)
            .find(|n| !matches!(n.kind(), "line_comment" | "block_comment"))?;
        if first.kind() != "string_literal" {
            return None;
        }
        let class = out.unquoted(first).ok()?;
        let t = class.of(out.content);
        let plain =
            |p: &[u8]| !p.is_empty() && p.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_');
        if !t.split(|b| *b == b'.').all(plain) {
            return None;
        }
        let dot = t.iter().rposition(|b| *b == b'.')?;
        let start = class.start as usize;
        let member = span(start + dot + 1, start + t.len()).ok()?;
        Some((span(start, start + dot).ok()?, member))
    });
    match listed {
        Some((module, member)) => out.push(module, Some(member), Local::Unbound),
        None => out.dynamic = true,
    }
}

// ---- Rust ----

/// One name of a path: its range.
#[derive(Clone, Copy)]
struct Seg {
    start: usize,
    end: usize,
}

/// Append the names of the path `node` to `segs`, in order. A path is
/// names joined by `::`; `rooted` allows a leading `::`.
fn rust_path_segs(mut node: Node<'_>, rooted: bool, segs: &mut Vec<Seg>) -> Result<(), Unread> {
    let base = segs.len();
    loop {
        match node.kind() {
            "identifier" | "crate" | "self" | "super" => {
                segs.push(Seg {
                    start: node.start_byte(),
                    end: node.end_byte(),
                });
                break;
            }
            "scoped_identifier" => {
                let name = node.child_by_field_name("name").ok_or(Unread)?;
                if !matches!(name.kind(), "identifier" | "super") {
                    return Err(Unread);
                }
                segs.push(Seg {
                    start: name.start_byte(),
                    end: name.end_byte(),
                });
                match node.child_by_field_name("path") {
                    Some(path) => node = path,
                    // `::a`.
                    None if rooted => break,
                    None => return Err(Unread),
                }
            }
            // A metavariable, a type in brackets, generic arguments.
            _ => return Err(Unread),
        }
    }
    segs[base..].reverse();
    Ok(())
}

/// The named children of `node` that are not comments.
fn rust_children<'t>(node: Node<'t>) -> Vec<(Option<&'t str>, Node<'t>)> {
    let mut v = named_children(node);
    v.retain(|(_, n)| !matches!(n.kind(), "line_comment" | "block_comment"));
    v
}

fn rust_use(node: Node<'_>, out: &mut Out<'_>) -> Result<(), Unread> {
    let root = node.child_by_field_name("argument").ok_or(Unread)?;
    let root_start = root.start_byte();
    // The names of the path down to the tree at hand, and the trees still
    // to read, each with how many of those names are its group's. No
    // recursion: a group nests as deep as the file likes.
    let mut segs: Vec<Seg> = Vec::new();
    let mut todo: Vec<(Node<'_>, Option<usize>)> = vec![(root, None)];
    let mut expect = Vec::new();
    let mut got = Vec::new();
    while let Some((tree, group)) = todo.pop() {
        segs.truncate(group.unwrap_or(0));
        let rooted = group.is_none();
        // What the tree binds, once `segs` is its whole path.
        let (alias, local) = match tree.kind() {
            "use_list" | "scoped_use_list" => {
                let list = if tree.kind() == "use_list" {
                    tree
                } else {
                    let mut list = None;
                    for (field, child) in rust_children(tree) {
                        match field {
                            Some("path") => rust_path_segs(child, rooted, &mut segs)?,
                            Some("list") if child.kind() == "use_list" => list = Some(child),
                            _ => return Err(Unread),
                        }
                    }
                    list.ok_or(Unread)?
                };
                let items = rust_children(list);
                if items.is_empty() {
                    // `use a::{};` binds nothing.
                    if let Some(last) = segs.last() {
                        let module = span(root_start, last.end)?;
                        rust_push(
                            out,
                            &segs,
                            module,
                            None,
                            Local::Unbound,
                            &mut expect,
                            &mut got,
                        )?;
                    }
                }
                let base = segs.len();
                todo.extend(items.into_iter().rev().map(|(_, n)| (n, Some(base))));
                continue;
            }
            "use_wildcard" => {
                let mut paths = rust_children(tree).into_iter();
                match (paths.next(), paths.next()) {
                    (Some((_, path)), None) => rust_path_segs(path, rooted, &mut segs)?,
                    (None, _) => {}
                    _ => return Err(Unread),
                }
                // `use *;` names no module.
                let last = segs.last().ok_or(Unread)?;
                let module = span(root_start, last.end)?;
                rust_push(
                    out,
                    &segs,
                    module,
                    None,
                    Local::Wildcard,
                    &mut expect,
                    &mut got,
                )?;
                continue;
            }
            "use_as_clause" => {
                let path = tree.child_by_field_name("path").ok_or(Unread)?;
                let alias = tree.child_by_field_name("alias").ok_or(Unread)?;
                if alias.kind() != "identifier" || rust_children(tree).len() != 2 {
                    return Err(Unread);
                }
                (Some(alias), path)
            }
            _ => (None, tree),
        };
        // `self` alone in a group is the group's path; elsewhere a path.
        if !(local.kind() == "self" && group.is_some()) {
            rust_path_segs(local, rooted, &mut segs)?;
        }
        // `use {self};` names nothing.
        let (Some(last), n) = (segs.last().copied(), segs.len()) else {
            return Err(Unread);
        };
        let name = span(last.start, last.end)?;
        let bound = match alias {
            None => Local::Named(name),
            Some(a) if &out.content[a.start_byte()..a.end_byte()] == b"_" => Local::Unbound,
            Some(a) => Local::Named(span_of(a)?),
        };
        if n == 1 {
            let module = span(root_start, last.end)?;
            rust_push(out, &segs, module, None, bound, &mut expect, &mut got)?;
        } else {
            let module = span(root_start, segs[n - 2].end)?;
            rust_push(
                out,
                &segs[..n - 1],
                module,
                Some(name),
                bound,
                &mut expect,
                &mut got,
            )?;
        }
    }
    Ok(())
}

/// Push one Rust import whose module is the names `segs`, spelled by the
/// range `module`: only if [`rust_path`] reads the range as those names.
fn rust_push(
    out: &mut Out<'_>,
    segs: &[Seg],
    module: Span,
    member: Option<Span>,
    local: Local,
    expect: &mut Vec<u8>,
    got: &mut Vec<u8>,
) -> Result<(), Unread> {
    if out.items.len() > MAX_IMPORTS {
        // Already too many: `collect` drops them all.
        return Ok(());
    }
    out.rust_bytes += module.len as usize;
    if out.rust_bytes > MAX_RUST_MODULE_BYTES {
        return Err(Unread);
    }
    expect.clear();
    for s in segs {
        if !expect.is_empty() {
            expect.extend_from_slice(b"::");
        }
        expect.extend_from_slice(&out.content[s.start..s.end]);
    }
    if !rust_path(module.of(out.content), got) || got != expect {
        return Err(Unread);
    }
    out.push(module, member, local);
    Ok(())
}

fn rust_extern_crate(node: Node<'_>, out: &mut Out<'_>) -> Result<(), Unread> {
    let name = node.child_by_field_name("name").ok_or(Unread)?;
    if !matches!(name.kind(), "identifier" | "self") {
        return Err(Unread);
    }
    let module = span_of(name)?;
    let local = match node.child_by_field_name("alias") {
        None => Local::Named(module),
        Some(a) if &out.content[a.start_byte()..a.end_byte()] == b"_" => Local::Unbound,
        Some(a) => Local::Named(span_of(a)?),
    };
    out.push(module, None, local);
    Ok(())
}

/// Whether a macro definition or call can import by what is written in
/// it: a `use` or `extern` token anywhere inside, or a call of
/// `include!`.
fn rust_macro_can_import(node: Node<'_>, content: &[u8]) -> bool {
    if node.kind() == "macro_invocation" {
        let name = match node.child_by_field_name("macro") {
            Some(m) if m.kind() == "scoped_identifier" => m.child_by_field_name("name"),
            m => m,
        };
        match name {
            Some(n) if &content[n.start_byte()..n.end_byte()] != b"include" => {}
            // `include!`, or a name that was not read.
            _ => return true,
        }
    }
    let mut c = node.walk();
    loop {
        let n = c.node();
        // A token of the macro, whatever kind the tree gives it; not the
        // text of a string or a comment, which is never a whole token.
        // `include` is the name of a call nested in this one.
        if n.child_count() == 0
            && !matches!(
                n.kind(),
                "string_content" | "line_comment" | "block_comment"
            )
            && matches!(
                &content[n.start_byte()..n.end_byte()],
                b"use" | b"extern" | b"include"
            )
        {
            return true;
        }
        if c.goto_first_child() {
            continue;
        }
        loop {
            if c.node().id() == node.id() {
                return false;
            }
            if c.goto_next_sibling() {
                break;
            }
            if !c.goto_parent() {
                return false;
            }
        }
    }
}

/// Whether a macro is called where items go: directly in the file or a
/// module body. What it expands to is items of the file, not read.
fn rust_has_item_macro(node: Node<'_>) -> bool {
    let mut c = node.walk();
    if !c.goto_first_child() {
        return false;
    }
    loop {
        let n = c.node();
        let call = match n.kind() {
            "macro_invocation" => true,
            // `m!();` at item level.
            "expression_statement" => n
                .named_child(0)
                .is_some_and(|e| e.kind() == "macro_invocation"),
            _ => false,
        };
        if call {
            return true;
        }
        if !c.goto_next_sibling() {
            return false;
        }
    }
}

/// The path a Rust module range spells, into `out` as names joined by
/// `::` (module doc, "Rust"): `false` if the range is not one. A group's
/// earlier items, aliases, globs, blanks and comments are passed over,
/// and a leading `::` is dropped.
///
/// This is the one reading of such a range. The extraction keeps an
/// import only when this gives the path the syntax tree has, so a reader
/// of a stored table gets that path or, on other bytes, `false`.
pub fn rust_path(text: &[u8], out: &mut Vec<u8>) -> bool {
    out.clear();
    // The length of `out` at each open group: its prefix.
    let mut groups: Vec<usize> = Vec::new();
    let mut alias = false;
    let mut i = 0;
    while i < text.len() {
        match text[i] {
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b'/' => match text.get(i + 1) {
                Some(b'/') => {
                    i = text[i..]
                        .iter()
                        .position(|&b| b == b'\n')
                        .map_or(text.len(), |n| i + n + 1);
                }
                Some(b'*') => {
                    // Block comments nest.
                    let mut depth = 1usize;
                    i += 2;
                    while depth > 0 {
                        match (text.get(i), text.get(i + 1)) {
                            (Some(b'/'), Some(b'*')) => (depth, i) = (depth + 1, i + 2),
                            (Some(b'*'), Some(b'/')) => (depth, i) = (depth - 1, i + 2),
                            (Some(_), _) => i += 1,
                            (None, _) => return false,
                        }
                    }
                }
                _ => return false,
            },
            b':' => {
                if text.get(i + 1) != Some(&b':') {
                    return false;
                }
                i += 2;
            }
            b'{' => {
                groups.push(out.len());
                i += 1;
            }
            b'}' => {
                if groups.pop().is_none() {
                    return false;
                }
                i += 1;
            }
            b',' => {
                let Some(&prefix) = groups.last() else {
                    return false;
                };
                out.truncate(prefix);
                i += 1;
            }
            b'*' => i += 1,
            _ => {
                let end = text[i..]
                    .iter()
                    .position(|b| b" \t\n\r/:{},*".contains(b))
                    .map_or(text.len(), |n| i + n);
                let name = &text[i..end];
                i = end;
                if alias {
                    // The name after `as` is not part of a path.
                    alias = false;
                } else if name == b"as" {
                    alias = true;
                } else {
                    if !out.is_empty() {
                        out.extend_from_slice(b"::");
                    }
                    out.extend_from_slice(name);
                }
            }
        }
    }
    !out.is_empty()
}

// ---- C and C++ ----

fn c_include(node: Node<'_>, out: &mut Out<'_>) -> Result<(), Unread> {
    let path = node.child_by_field_name("path").ok_or(Unread)?;
    let (start, end) = (path.start_byte(), path.end_byte());
    let text = &out.content[start..end];
    let close = match path.kind() {
        "system_lib_string" => b'>',
        "string_literal" => b'"',
        // `#include MACRO`, `#include PATH(x)`: a path that is not
        // written here. The directive stays unseen, so the table is
        // `Dynamic`.
        _ => {
            out.dynamic = true;
            return Ok(());
        }
    };
    let open = if close == b'>' { b'<' } else { b'"' };
    if text.len() < 3 || text[0] != open || text[text.len() - 1] != close {
        // `L"a.h"`, `""`.
        return Err(Unread);
    }
    let inner = &text[1..text.len() - 1];
    if inner
        .iter()
        .any(|&b| b == close || b == b'\n' || b == b'\r')
    {
        return Err(Unread);
    }
    out.push(span(start + 1, end - 1)?, None, Local::Unbound);
    // The directive is read, and so is the rest of its line (a comment
    // after the path).
    out.directives.seen_at(node.start_byte());
    out.directives
        .seen_in(node.start_byte() + 1, node.end_byte());
    Ok(())
}

/// How far a look for a C++ module declaration goes, each way. What is
/// further is not looked into, and counts as one.
const MODULE_LOOK: usize = 256;

/// Whether the word at `start..end`, `import` or `module`, is where a C++
/// module declaration has it: first on its line, after `export` or a
/// comment at most, and followed by a name, `<`, `"`, `:` or `;`, with
/// blanks, comments, line breaks and line splices between. A variable or a
/// field of that name is not.
fn c_module_line(content: &[u8], start: usize, end: usize) -> bool {
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    if content.get(end).is_some_and(|b| ident(*b)) {
        return false;
    }
    let mut at = end;
    let after = loop {
        if at - end > MODULE_LOOK {
            return true;
        }
        let rest = &content[at..];
        let skip = match rest {
            [b' ' | b'\t' | 0x0b | 0x0c | b'\r' | b'\n', ..] => 1,
            [b'\\', b'\n', ..] => 2,
            [b'\\', b'\r', b'\n', ..] => 3,
            [b'/', b'/' | b'*', ..] => {
                let close: &[u8] = if rest[1] == b'/' { b"\n" } else { b"*/" };
                let look = &rest[2..rest.len().min(2 + MODULE_LOOK)];
                match look.windows(close.len()).position(|w| w == close) {
                    Some(n) => 2 + n + close.len(),
                    None => return true,
                }
            }
            _ => break rest.first(),
        };
        at += skip;
    };
    if !after.is_some_and(|&b| b.is_ascii_alphabetic() || b >= 0x80 || b"_<\":;".contains(&b)) {
        return false;
    }
    let from = start.saturating_sub(MODULE_LOOK);
    let before = &content[from..start];
    let line = match before.iter().rposition(|&b| b == b'\n') {
        Some(n) => &before[n + 1..],
        None if from == 0 => before,
        None => return true,
    };
    let line = line.trim_ascii();
    // A UTF-8 mark may start the file.
    let line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
    line.is_empty() || line == b"export" || line.ends_with(b"*/")
}

/// The include directives and C++ module declarations a scan of the bytes
/// finds, whatever the parser made of them (a header of C++ may be parsed
/// as C, and a module declaration is a plain name or a label there): each
/// must turn out to be an include the tree has and read, or to be inside a
/// comment or a string.
#[derive(Default)]
struct Directives {
    /// Where each starts (its `#`, or its `import` or `module`), ascending.
    at: Vec<usize>,
    seen: Vec<bool>,
}

impl Directives {
    /// Every `#`, `%:` or `??=` followed by `include`, `include_next` or
    /// `import`, with only blanks and line splices between and inside; or
    /// followed by a comment, which may hide the name. Not anchored to
    /// the start of a line: a hit too many only makes a table `Dynamic`.
    fn scan(content: &[u8]) -> Self {
        let mut at = Vec::new();
        let mut i = 0;
        while i < content.len() {
            let intro = match content[i] {
                b'#' => 1,
                b'%' if content.get(i + 1) == Some(&b':') => 2,
                b'?' if content[i..].starts_with(b"??=") => 3,
                b'i' | b'm' => {
                    let word = &content[i..];
                    let start = i == 0
                        || !(content[i - 1].is_ascii_alphanumeric() || content[i - 1] == b'_');
                    if start
                        && (word.starts_with(b"import") || word.starts_with(b"module"))
                        && c_module_line(content, i, i + 6)
                    {
                        at.push(i);
                    }
                    0
                }
                _ => 0,
            };
            if intro == 0 {
                i += 1;
                continue;
            }
            let start = i;
            i += intro;
            // The directive's name: at most the longest one, joined
            // across splices.
            let mut name = [0u8; 13];
            let mut n = 0;
            loop {
                let rest = &content[i..];
                let splice = [&b"\\\n"[..], b"\\\r\n", b"??/\n", b"??/\r\n"]
                    .into_iter()
                    .find(|s| rest.starts_with(s));
                match (splice, rest.first()) {
                    (Some(s), _) => i += s.len(),
                    (None, Some(b' ' | b'\t' | 0x0b | 0x0c)) if n == 0 => i += 1,
                    (None, Some(&b)) if (b.is_ascii_alphanumeric() || b == b'_') && n < 13 => {
                        name[n] = b;
                        n += 1;
                        i += 1;
                    }
                    _ => break,
                }
            }
            let comment = n == 0 && content[i..].starts_with(b"/*");
            if comment || matches!(&name[..n], b"include" | b"include_next" | b"import") {
                at.push(start);
            }
        }
        let seen = vec![false; at.len()];
        Directives { at, seen }
    }

    /// The directive starting at `start` is an include that was read.
    fn seen_at(&mut self, start: usize) {
        if let Ok(k) = self.at.binary_search(&start) {
            self.seen[k] = true;
        }
    }

    /// The directives starting in `start..end` are text, not directives.
    fn seen_in(&mut self, start: usize, end: usize) {
        let from = self.at.partition_point(|&a| a < start);
        let to = self.at.partition_point(|&a| a < end);
        self.seen[from..to].fill(true);
    }

    fn any_unseen(&self) -> bool {
        self.seen.contains(&false)
    }
}
