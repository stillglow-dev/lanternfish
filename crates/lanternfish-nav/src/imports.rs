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
//! | Python `from __future__ import a` | `__future__` | `a` | `a` |
//!
//! A module range excludes the quotes of a string. The Go package name of
//! an import without an alias is not in the file, so its local name is
//! [`Local::Implicit`]: a reader derives it from the path or the package.
//!
//! Not complete, so never a ground for "this file does not import it":
//! a file with parse errors or an import statement of a form that is not
//! read, more than [`MAX_IMPORTS`] imports, a grammar
//! without import extraction (Rust, C, C++), a JavaScript or TypeScript
//! file that uses `require`, `import(` or `importScripts`, and a Python
//! file that uses `__import__` or `import_module`, whose modules are not
//! listed here. A name that is not written plainly (an escape in a
//! string, a space or a comment inside a dotted name) is a form that is
//! not read: its bytes would not be the module's name.

use tree_sitter::Node;

use crate::lang::Grammar;

/// Most imports of one file; a file with more has no table
/// ([`ImportStatus::TooMany`]), never a cut one.
pub const MAX_IMPORTS: usize = 4096;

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
    /// The grammar has no import extraction.
    Unsupported,
    /// The file did not parse, parsed with errors, or has an import
    /// statement of a form that is not read.
    Unreadable,
    /// More than [`MAX_IMPORTS`] imports.
    TooMany,
    /// The file also loads modules in a way that is not listed
    /// (`require(`, `import(`).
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
        Grammar::Rust | Grammar::C | Grammar::Cpp => {
            return ImportTable::unknown(ImportStatus::Unsupported);
        }
    };
    if has_errors {
        return ImportTable::unknown(ImportStatus::Unreadable);
    }
    let mut out = Out {
        content,
        items: Vec::new(),
        dynamic: false,
    };
    // Iterative pre-order walk: nesting depth cannot overflow our stack.
    // An import statement is read and not descended into.
    let mut cursor = root.walk();
    'walk: loop {
        let node = cursor.node();
        let read = match family.read(node, &mut out) {
            Ok(read) => read,
            Err(Unread) => return ImportTable::unknown(ImportStatus::Unreadable),
        };
        if out.items.len() > MAX_IMPORTS {
            return ImportTable::unknown(ImportStatus::TooMany);
        }
        if !read && cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                continue 'walk;
            }
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
    // The record stores modules in file order; a tree that gave another
    // order is not one this module understands.
    if !out.items.is_sorted_by_key(|i| i.module.start) {
        return ImportTable::unknown(ImportStatus::Unreadable);
    }
    ImportTable {
        status: if out.dynamic {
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

#[derive(Clone, Copy)]
enum Family {
    Go,
    Java,
    Python,
    Js,
}

impl Family {
    /// Read `node` if it is an import statement: `Ok(true)` when it was
    /// one (the walk does not descend into it).
    fn read(self, node: Node<'_>, out: &mut Out<'_>) -> Result<bool, Unread> {
        match (self, node.kind()) {
            (Family::Go, "import_spec") => go_spec(node, out),
            (Family::Java, "import_declaration") => java_import(node, out),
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
                let text = &out.content[node.start_byte()..node.end_byte()];
                if text == b"__import__" || text == b"import_module" {
                    out.dynamic = true;
                }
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
                // `import(...)` loads a module that is not listed. The
                // arguments are still walked.
                if node
                    .child_by_field_name("function")
                    .is_some_and(|f| f.kind() == "import")
                {
                    out.dynamic = true;
                }
                return Ok(false);
            }
            (Family::Js, "identifier") => {
                // `require` however it is used (called, passed on, made
                // with `createRequire`) and `importScripts` load modules
                // that are not listed.
                let text = &out.content[node.start_byte()..node.end_byte()];
                if text == b"require" || text == b"importScripts" {
                    out.dynamic = true;
                }
                return Ok(false);
            }
            (Family::Js, "member_expression") => {
                // `module.require(...)`.
                if let Some(p) = node.child_by_field_name("property")
                    && &out.content[p.start_byte()..p.end_byte()] == b"require"
                {
                    out.dynamic = true;
                }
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
