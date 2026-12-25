//! A function of a settings script that makes a project from its folder:
//!
//! ```kotlin
//! fun module(path: String) {
//!     val name = path.substringAfterLast("/")
//!     include(name)
//!     project(":$name").projectDir = file(path)
//! }
//! module("integration/guava")
//! ```
//!
//! It is read only when its body is this and nothing else, and when all that
//! the script does with it is to call it with one plain string. Any other one
//! is code that moves projects in a way that is not read.

use super::rule::View;
use super::{Kind, logical_end};
use crate::work::step;

/// Such a function.
pub(super) struct Helper<'t> {
    name: &'t str,
    /// Where it starts and ends.
    from: usize,
    end: usize,
}

/// The two ways to write what is behind the last `/`. `P` is the parameter,
/// `N` the name of the project, and `I` a place in `P`.
const NAMES: [&[&str]; 2] = [
    &[
        "val",
        "N",
        "=",
        "P",
        ".",
        "substringAfterLast",
        "(",
        "'/'",
        ")",
    ],
    &[
        "val",
        "I",
        "=",
        "P",
        ".",
        "lastIndexOf",
        "(",
        "'/'",
        ")",
        "val",
        "N",
        "=",
        "P",
        ".",
        "substring",
        "(",
        "I",
        "+",
        "1",
        ")",
    ],
];

/// What follows.
const MAKES: &[&str] = &[
    "include",
    "(",
    "N",
    ")",
    "project",
    "(",
    "':N'",
    ")",
    ".",
    "projectDir",
    "=",
    "file",
    "(",
    "P",
    ")",
];

/// The functions of Gradle that it calls.
const GRADLE: [&str; 3] = ["include", "project", "file"];

/// Whether the word at `i`, one of [`GRADLE`], is a call, and not the name of
/// what the script defines or imports: `fun Settings.include(x: String)`,
/// `val include = ...`, `import x.include`.
fn is_gradle(v: &View<'_>, i: usize) -> bool {
    // The receiver and the types of a function.
    let mut k = i;
    while let Some(b) = v.back(k, 1) {
        step(1);
        let part = ['.', '<', '>', ',', '?', ':', '`']
            .iter()
            .any(|&c| b.is_p(c));
        if b.is_id("fun") || i > k + MAX_RECEIVER {
            return false;
        }
        if !part && (b.kind != Kind::Ident || super::rule::is_keyword(&b.text)) {
            break;
        }
        k -= 1;
    }
    v.p(i + 1, '(') && !v.defined_here(i)
}

/// Most tokens between `fun` and the name of a function.
const MAX_RECEIVER: usize = 32;

/// Whether the tokens from `from` to `to` are `want`, with `p` as `P`.
fn is_body(v: &View<'_>, from: usize, to: usize, p: &str, want: &[&str]) -> bool {
    if to.checked_sub(from) != Some(want.len()) {
        return false;
    }
    // The names that the script has for `I` and `N`.
    let (mut place, mut name) = (None, None);
    for (k, w) in want.iter().enumerate() {
        let Some(t) = v.toks.get(from + k) else {
            return false;
        };
        let text = t.text.as_str();
        let word = t.kind == Kind::Ident;
        let ok = match *w {
            "P" => word && text == p,
            "I" => word && *place.get_or_insert(text) == text,
            "N" => word && *name.get_or_insert(text) == text,
            "'/'" => t.kind == Kind::Str && text == "/",
            "':N'" => {
                let of = text.strip_prefix(":$").filter(|_| t.interp);
                let bare = of.map(|s| {
                    let inner = s.strip_prefix('{').and_then(|s| s.strip_suffix('}'));
                    inner.unwrap_or(s)
                });
                t.kind == Kind::Str && bare.is_some() && bare == name
            }
            w => t.kind != Kind::Str && text == w,
        };
        if !ok {
            return false;
        }
    }
    place != name && place != Some(p) && name != Some(p)
}

impl<'t> Helper<'t> {
    /// The first function of the script that is one, when each use of it is
    /// read.
    pub(super) fn of(v: &View<'t>) -> Option<Self> {
        if !v.kotlin {
            return None;
        }
        let mut open = 0usize;
        let mut found = None;
        for (i, t) in v.toks.iter().enumerate() {
            step(1);
            if t.is_p('{') {
                open += 1;
            } else if t.is_p('}') {
                open = open.saturating_sub(1);
            }
            if found.is_none() && open == 0 && t.is_id("fun") && v.begins(i) {
                found = Self::at(v, i);
            }
        }
        let of = found?;
        let good = v.toks.iter().enumerate().all(|(i, t)| {
            step(1);
            // Another thing than that of Gradle.
            if GRADLE.iter().any(|w| t.is_id(w)) && !is_gradle(v, i) {
                return false;
            }
            // `"${module("x")}"`.
            if t.kind == Kind::Str {
                return !(t.interp && t.text.contains("${") && t.text.contains(of.name));
            }
            let own = (of.from..of.end).contains(&i);
            own || t.text != of.name || of.folder(v, i).is_some()
        });
        good.then_some(of)
    }

    /// The function at `i`.
    fn at(v: &View<'t>, i: usize) -> Option<Self> {
        let name = v.toks.get(i + 1).filter(|t| t.kind == Kind::Ident)?;
        let p = v.toks.get(i + 3).filter(|t| t.kind == Kind::Ident)?;
        let head = v.p(i + 2, '(')
            && v.p(i + 4, ':')
            && v.id(i + 5, "String")
            && v.p(i + 6, ')')
            && v.p(i + 7, '{');
        let close = v.pair(i + 7).filter(|&c| head && c > i + 7)?;
        let is = |names: &&[&str]| is_body(v, i + 8, close, &p.text, &[*names, MAKES].concat());
        NAMES.iter().any(is).then_some(Helper {
            name: &name.text,
            from: i,
            end: close + 1,
        })
    }

    /// The end of the function, when it starts at `i`.
    pub(super) fn skip(&self, i: usize) -> Option<usize> {
        (i == self.from).then_some(self.end)
    }

    /// The name and the folder of the project that the call at `i` makes.
    pub(super) fn call(&self, v: &View<'t>, i: usize) -> Option<(&'t str, &'t str)> {
        let own = v.id(i, self.name) && !(self.from..self.end).contains(&i);
        let dir = self.folder(v, i).filter(|_| own)?;
        Some((dir.rsplit('/').next()?, dir))
    }

    /// The argument of the call at `i`, which is a whole statement.
    fn folder(&self, v: &View<'t>, i: usize) -> Option<&'t str> {
        let starts = v.begins(i) || (i > 0 && v.after_head(i - 1));
        let call = starts && v.p(i + 1, '(') && v.p(i + 3, ')');
        if !call || logical_end(v.toks, v.m, i, false) != i + 4 {
            return None;
        }
        let s = v.toks.get(i + 2).filter(|s| s.kind == Kind::Str)?;
        let dir = s.text.as_str();
        // A drive, an escape, a variable; and a path with `.` or an empty part.
        let odd = ['\\', ':', '$', super::ESCAPED_DOLLAR];
        let part = |p: &str| !matches!(p, "" | "." | "..");
        (!dir.contains(odd) && dir.split('/').all(part)).then_some(dir)
    }
}
