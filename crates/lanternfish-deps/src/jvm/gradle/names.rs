//! What a settings script does to the names of its projects.
//!
//! A project has the last part of its path for a name, unless the settings
//! give it another one. `project(":a").name = "b"` is read when it runs
//! whatever happens. With any other way, such as a loop over
//! `rootProject.children`, no name of the build is known. The name of the root
//! project is no part of this.

use super::rule::{View, assigns};
use super::{Kind, logical_end, values};
use crate::work::step;
use std::cmp::Ordering;

/// The statements of a settings script that give projects other names.
#[derive(Debug, Default)]
pub(super) struct Renames {
    /// There is one.
    pub(super) any: bool,
    /// The first line with one that is not read.
    pub(super) unread: Option<u32>,
}

/// Blocks in which a name is that of something else.
const OTHERS: &[&str] = &[
    "buildCache",
    "buildScan",
    "buildscript",
    "dependencyResolutionManagement",
    "develocity",
    "exclusiveContent",
    "gradleEnterprise",
    "includeBuild",
    "ivy",
    "maven",
    "pluginManagement",
    "plugins",
    "repositories",
    "sourceControl",
    "toolchainManagement",
    "versionCatalogs",
];

impl Renames {
    pub(super) fn of(v: &View<'_>) -> Self {
        let mut out = Renames::default();
        // `def name = ...`, `String name = ...`: then `name = x` sets that.
        let own = (1..v.toks.len()).any(|i| v.id(i, "name") && is_defined(v, i));
        // Whether each block that is open is for something else.
        let mut open: Vec<bool> = Vec::new();
        let mut branch = 0usize;
        // A `return` at the top: the rest need not run.
        let mut left = false;
        for (i, t) in v.toks.iter().enumerate() {
            step(1);
            if t.is_p('{') {
                let within = open.last() == Some(&true);
                open.push(within || for_others(v, i));
                continue;
            }
            if t.is_p('}') {
                open.pop();
                continue;
            }
            if i >= branch {
                branch = values::branch_end(v, i).unwrap_or(branch);
            }
            left |= t.is_id("return");
            if open.last() == Some(&true) || !names(v, i, own, !open.is_empty()) || keeps(v, i) {
                continue;
            }
            out.any = true;
            if !(open.is_empty() && i >= branch && !left && is_read(v, i)) {
                out.unread.get_or_insert(t.line);
            }
        }
        out
    }
}

/// Whether the word at `i` is what is defined there, with or without a type.
fn is_defined(v: &View<'_>, i: usize) -> bool {
    let typed = v.back(i, 1).is_some_and(|b| {
        let word = b.kind == Kind::Ident && !super::rule::is_keyword(&b.text);
        word && v.toks.get(i).is_some_and(|t| t.line == b.line)
    });
    v.defined_here(i) || typed
}

/// Whether the block at `i` is for something that is no project, or for the
/// root project.
fn for_others(v: &View<'_>, i: usize) -> bool {
    // `x(...) {`: what is called.
    let close = i.checked_sub(1).filter(|&c| v.p(c, ')'));
    let open = close.and_then(|c| v.pair(c));
    let Some(k) = open.unwrap_or(i).checked_sub(1) else {
        return false;
    };
    let of = open.map_or(k, |o| o + 1);
    // `rootProject {`, `with(rootProject) {`, `rootProject.apply {`.
    let root = v.id(of, "rootProject") && close.is_none_or(|c| c == of + 1);
    let member = open.is_none() && k > 1 && v.p(k - 1, '.') && v.id(k - 2, "rootProject");
    let member = member && ["apply", "also", "run", "with"].iter().any(|w| v.id(k, w));
    root || member || OTHERS.iter().any(|w| v.id(k, w))
}

/// Whether the word at `i` gives a project a name. `own`: the script has a
/// variable `name`; `inside`: it is in a block.
fn names(v: &View<'_>, i: usize, own: bool, inside: bool) -> bool {
    let Some(t) = v.toks.get(i) else { return false };
    let member = i > 0 && v.p(i - 1, '.');
    let set = v.p(i + 1, '=') && assigns(v, i + 1);
    let gives = match (t.kind, t.text.as_str()) {
        (Kind::Ident, "setName") => v.called(i) && !v.defined_here(i),
        (Kind::Ident, "name") if member => set,
        // An argument of Kotlin has a comma or a bracket in front.
        (Kind::Ident, "name") => set && inside && !own && v.begins(i),
        // `setProperty("name", x)`, `p["name"] = x`.
        (Kind::Str, "name") => {
            let by_set = v.p(i + 1, ',') && i > 1 && v.id(i - 2, "setProperty");
            let by_index = i > 0 && v.p(i - 1, '[') && v.p(i + 1, ']') && v.p(i + 2, '=');
            by_set || (by_index && assigns(v, i + 2))
        }
        _ => false,
    };
    gives && !(member && i > 1 && v.id(i - 2, "rootProject"))
}

/// Whether the word at `i` gives a project the name that it has:
/// `findProject(":x:a")?.name = "a"`, as an IDE writes it.
fn keeps(v: &View<'_>, i: usize) -> bool {
    let plain = |k: usize| v.toks.get(k).and_then(super::plain_str);
    let mut k = i;
    while k > 0 && ['.', '?', '!'].iter().any(|&c| v.p(k - 1, c)) {
        k -= 1;
    }
    let Some(open) = k
        .checked_sub(3)
        .filter(|&o| o > 0 && v.p(o, '(') && v.p(k - 1, ')'))
    else {
        return false;
    };
    let of = ["findProject", "project"].iter().any(|w| v.id(open - 1, w));
    let (Some(path), Some(name)) = (plain(open + 1), plain(i + 2)) else {
        return false;
    };
    let same = path.rsplit(':').next() == Some(name.as_str());
    of && same && v.id(i, "name") && logical_end(v.toks, v.m, i + 2, false) == i + 3
}

/// Whether the word at `i` is that of `project(":a").name = "b"`, and this is
/// a statement.
fn is_read(v: &View<'_>, i: usize) -> bool {
    let Some(at) = i.checked_sub(5) else {
        return false;
    };
    let plain = |k: usize| {
        let t = v.toks.get(k).filter(|t| t.kind == Kind::Str);
        t.is_some_and(|t| !t.text.contains(['$', super::ESCAPED_DOLLAR]))
    };
    v.id(at, "project")
        && v.p(at + 1, '(')
        && plain(at + 2)
        && v.p(at + 3, ')')
        && v.begins(at)
        && !v.after_head(at.wrapping_sub(1))
        && v.id(i, "name")
        && plain(i + 2)
        && logical_end(v.toks, v.m, i + 2, false) == i + 3
}

/// Which of two projects of a build Gradle configures first, by their paths: the one
/// that is less deep, and then by each part of the path, first without a look at
/// small and capital letters. Gradle 7.6, 8.14 and 9.2 all do it like this.
pub(super) fn by_turn(a: &str, b: &str) -> Ordering {
    let parts = |p: &'_ str| -> usize { p.trim_start_matches(':').split(':').count() };
    let deep = |p: &str| if p == ":" { 0 } else { parts(p) };
    let small = |s: &str| -> Vec<char> {
        let one = |c: char| c.to_uppercase().next().unwrap_or(c);
        let two = |c: char| c.to_lowercase().next().unwrap_or(c);
        s.chars().map(|c| two(one(c))).collect()
    };
    let part = |(x, y): (&str, &str)| {
        step(1);
        match x == y {
            true => Ordering::Equal,
            false => small(x).cmp(&small(y)).then_with(|| x.cmp(y)),
        }
    };
    let (x, y) = (a.split(':'), b.split(':'));
    let first = x.zip(y).map(part).find(|o| o.is_ne());
    deep(a).cmp(&deep(b)).then(first.unwrap_or(Ordering::Equal))
}
