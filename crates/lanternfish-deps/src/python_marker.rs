//! Whether a requirement is for versions of Python that its project leaves
//! out.
//!
//! `left<2; python_version < "3.10"` in a project with `requires-python =
//! ">=3.11"` is installed by no tool: uv, Poetry and pip drop it. Only what a
//! marker says of the version of Python is looked at. The rest of it (the
//! platform, an extra) counts as true, and so does what is not understood, so
//! that the answer is "left out" only when it is certain. A lockfile needs the
//! rest too: [`crate::python_env`] looks at all of a marker.

use std::collections::HashMap;

use crate::model::Ecosystem;
use crate::version::{Range, Version, parse_range};

/// A longer marker is not looked at.
pub(crate) const MAX_MARKER: usize = 512;
/// Most brackets around a part of a marker.
const MAX_DEPTH: usize = 16;
/// What an operator starts with, and no version or name of a platform does.
pub(crate) const OPERATORS: [char; 5] = ['<', '>', '=', '!', '~'];
/// The last minor version of Python 3 that is tried beside those that a text
/// names, and one patch version that is later than every real one.
const LAST_MINOR: u32 = 40;
const LAST_PATCH: u32 = 99;

/// The versions of Python that a project is for.
#[derive(Debug, Default)]
pub(crate) struct Pythons {
    /// `None`: any, or what the project says is not understood.
    allowed: Option<Range>,
    /// Those of [`usual`], and of the ones that `allowed` names, that it has.
    some: Vec<Python>,
    /// What was found of each marker.
    known: HashMap<String, bool>,
}

impl Pythons {
    /// Those of `requires-python`, `python_requires` or Poetry's `python`.
    pub(crate) fn new(requires: Option<&str>) -> Self {
        let text = requires.unwrap_or_default().trim();
        let allowed = match text.len() <= MAX_MARKER {
            true => parse_range(Ecosystem::Pypi, text),
            false => None,
        };
        let all = usual().chain(named(text)).filter_map(Python::read);
        let some = match &allowed {
            Some(allowed) => all.filter(|v| v.is_in(allowed)).collect(),
            None => Vec::new(),
        };
        Pythons {
            allowed,
            some,
            known: HashMap::new(),
        }
    }

    /// Whether the project is for no version of Python at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.allowed.is_some() && self.some.is_empty()
    }

    /// Whether none of them meets `marker` and is in `python`, a range as
    /// Poetry writes it.
    pub(crate) fn leave_out(&mut self, marker: Option<&str>, python: Option<&str>) -> bool {
        let Some(allowed) = &self.allowed else {
            return false;
        };
        let marker = marker.unwrap_or_default();
        let python = python.unwrap_or_default();
        if marker.len().max(python.len()) > MAX_MARKER {
            return false;
        }
        let key = format!("{marker}\n{python}");
        if let Some(known) = self.known.get(&key) {
            return *known;
        }
        let what = match marker.trim().is_empty() {
            true => Marker::Other,
            false => Reader::read(marker).unwrap_or(Marker::Other),
        };
        let own = parse_range(Ecosystem::Pypi, python);
        let named = named(marker).chain(named(python));
        let named: Vec<Python> = named
            .filter_map(Python::read)
            .filter(|v| v.is_in(allowed))
            .collect();
        // Without a word on the version of Python nothing is left out.
        let out = (own.is_some() || what.is_of_python())
            && !self.some.iter().chain(&named).any(|v| {
                crate::work::step(1);
                own.as_ref().is_none_or(|own| v.is_in(own)) && what.may_hold(v)
            });
        self.known.insert(key, out);
        out
    }
}

/// A version of Python.
#[derive(Debug)]
pub(crate) struct Python {
    minor: Version,
    full: Version,
}

impl Python {
    pub(crate) fn read((major, minor, patch): (u32, u32, u32)) -> Option<Python> {
        let version = |text: String| Version::parse(Ecosystem::Pypi, &text);
        Some(Python {
            minor: version(format!("{major}.{minor}"))?,
            full: version(format!("{major}.{minor}.{patch}"))?,
        })
    }

    pub(crate) fn is_in(&self, range: &Range) -> bool {
        range.admits(&self.full) != Some(false)
    }

    /// Whether `range` has it, or with `full` not set its minor version.
    pub(crate) fn meets(&self, full: bool, range: &Range) -> Option<bool> {
        range.admits(if full { &self.full } else { &self.minor })
    }
}

/// The first and the last patch version of a minor one.
fn ends(major: u32, minor: u32) -> [(u32, u32, u32); 2] {
    [(major, minor, 0), (major, minor, LAST_PATCH)]
}

/// Versions of Python that real projects tell apart.
pub(crate) fn usual() -> impl Iterator<Item = (u32, u32, u32)> {
    let three = (0..=LAST_MINOR).map(|m| (3, m));
    let all = [(2, 6), (2, 7)].into_iter().chain(three).chain([(4, 0)]);
    all.flat_map(|(major, minor)| ends(major, minor))
}

/// The versions that `text` names, and those beside them. With [`usual`] one of
/// them is in every set that `text` can describe, when that is not empty.
pub(crate) fn named(text: &str) -> impl Iterator<Item = (u32, u32, u32)> {
    let words = text.split(|c: char| !(c.is_ascii_digit() || c == '.'));
    words.flat_map(|word| {
        let mut n = word.split('.').map(|n| n.parse::<u32>().ok());
        let mut next = || n.next().flatten();
        let mut out = Vec::new();
        if let (Some(major), Some(minor)) = (next(), next()) {
            let after = minor.saturating_add(1);
            if minor >= LAST_MINOR {
                out.extend(ends(major, minor).into_iter().chain(ends(major, after)));
            }
            if let Some(p) = next() {
                let beside = [p.saturating_sub(1), p, p.saturating_add(1)];
                out.extend(beside.map(|p| (major, minor, p)));
            }
        }
        out
    })
}

/// What a marker says.
#[derive(Debug, PartialEq)]
pub(crate) enum Marker {
    All(Vec<Marker>),
    Any(Vec<Marker>),
    /// `python_version`, or with `true` `python_full_version`.
    Python(bool, Range),
    /// Of the platform or the implementation of Python.
    Place(Key, Test, String),
    /// `implementation_version`: whether it is compared by its order, and the
    /// versions that are meant.
    Implementation(bool, Range),
    /// That this extra is asked for, or with `false` that it is not.
    Extra(bool, String),
    /// Of something else, or not understood.
    Other,
}

/// What of a platform, or of an implementation of Python, a marker names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    Sys,
    System,
    Os,
    Machine,
    Implementation,
    ImplementationName,
    Release,
    Version,
    /// `implementation_version`, compared with what is no version.
    ImplementationVersion,
}

/// How a marker compares a value with its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Test {
    Is,
    IsNot,
    /// The text has the value in it.
    In,
    NotIn,
    /// The value has the text in it.
    Has,
    HasNot,
    /// The value comes before the text, or after it.
    Below,
    AtMost,
    Above,
    AtLeast,
}

impl Test {
    /// Whether it asks for the order of the value and the text.
    pub(crate) fn is_of_order(self) -> bool {
        matches!(
            self,
            Test::Below | Test::AtMost | Test::Above | Test::AtLeast
        )
    }
}

impl Key {
    fn read(name: &str) -> Option<Key> {
        Some(match name {
            "sys_platform" | "sys.platform" => Key::Sys,
            "platform_system" => Key::System,
            "os_name" | "os.name" => Key::Os,
            "platform_machine" | "platform.machine" => Key::Machine,
            "platform_python_implementation"
            | "platform.python_implementation"
            | "python_implementation" => Key::Implementation,
            "implementation_name" => Key::ImplementationName,
            "platform_release" => Key::Release,
            "platform_version" | "platform.version" => Key::Version,
            _ => return None,
        })
    }
}

impl Marker {
    /// A comparison of texts.
    fn of_text(name: &str, op: &str, value: &str) -> Marker {
        let test = match op {
            "==" | "===" => Test::Is,
            "!=" => Test::IsNot,
            "in" => Test::In,
            "not" => Test::NotIn,
            "<" => Test::Below,
            "<=" => Test::AtMost,
            ">" => Test::Above,
            ">=" => Test::AtLeast,
            _ => return Marker::Other,
        };
        match (Key::read(name), test) {
            (Some(key), _) => Marker::Place(key, test, value.to_string()),
            (None, Test::Is | Test::IsNot) if name == "extra" => {
                Marker::Extra(test == Test::Is, value.to_string())
            }
            _ => Marker::Other,
        }
    }

    fn is_of_python(&self) -> bool {
        match self {
            Marker::All(of) | Marker::Any(of) => of.iter().any(Marker::is_of_python),
            Marker::Python(..) => true,
            Marker::Place(..) | Marker::Implementation(..) | Marker::Extra(..) | Marker::Other => {
                false
            }
        }
    }

    fn may_hold(&self, v: &Python) -> bool {
        match self {
            Marker::All(of) => of.iter().all(|m| m.may_hold(v)),
            Marker::Any(of) => of.iter().any(|m| m.may_hold(v)),
            Marker::Python(full, range) => v.meets(*full, range) != Some(false),
            Marker::Place(..) | Marker::Implementation(..) | Marker::Extra(..) | Marker::Other => {
                true
            }
        }
    }
}

/// One side of a comparison.
#[derive(Debug, PartialEq)]
enum Side<'t> {
    Text(&'t str),
    Name(&'t str),
}

pub(crate) struct Reader<'t> {
    rest: &'t str,
}

impl<'t> Reader<'t> {
    pub(crate) fn read(text: &'t str) -> Option<Marker> {
        let mut r = Reader { rest: text };
        let all = r.any(0)?;
        r.rest.trim().is_empty().then_some(all)
    }

    fn word(&mut self, word: &str) -> bool {
        let rest = self.rest.trim_start();
        let Some(after) = rest.strip_prefix(word) else {
            return false;
        };
        let inside = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
        if word.ends_with(inside) && after.starts_with(inside) {
            return false;
        }
        self.rest = after;
        true
    }

    fn any(&mut self, depth: usize) -> Option<Marker> {
        let mut of = vec![self.all(depth)?];
        while self.word("or") {
            of.push(self.all(depth)?);
        }
        Some(Marker::Any(of))
    }

    fn all(&mut self, depth: usize) -> Option<Marker> {
        let mut of = vec![self.one(depth)?];
        while self.word("and") {
            of.push(self.one(depth)?);
        }
        Some(Marker::All(of))
    }

    fn one(&mut self, depth: usize) -> Option<Marker> {
        if self.word("(") {
            let inner = (depth < MAX_DEPTH).then(|| self.any(depth + 1))??;
            return self.word(")").then_some(inner);
        }
        let left = self.side()?;
        const OPS: [&str; 10] = ["===", "~=", "==", "!=", "<=", ">=", "<", ">", "in", "not"];
        let op = OPS.into_iter().find(|op| self.word(op))?;
        if op == "not" && !self.word("in") {
            return None;
        }
        let right = self.side()?;
        let (name, op, value) = match (left, right) {
            (Side::Name(n), Side::Text(v)) => (n, op, v),
            (Side::Text(v), Side::Name(n)) if matches!(op, "in" | "not") => {
                let test = if op == "in" { Test::Has } else { Test::HasNot };
                let place = Key::read(n).map(|key| Marker::Place(key, test, v.to_string()));
                return Some(place.unwrap_or(Marker::Other));
            }
            (Side::Text(v), Side::Name(n)) => {
                let turned = match op {
                    "<" => ">",
                    ">" => "<",
                    "<=" => ">=",
                    ">=" => "<=",
                    "==" | "!=" | "===" => op,
                    _ => return Some(Marker::Other),
                };
                (n, turned, v)
            }
            _ => return Some(Marker::Other),
        };
        let full = match name {
            "python_version" => false,
            "python_full_version" | "implementation_version" => true,
            _ => return Some(Marker::of_text(name, op, value)),
        };
        if name == "implementation_version" && value.starts_with(OPERATORS) {
            let place = |test| Marker::Place(Key::ImplementationVersion, test, value.to_string());
            return Some(match op {
                "==" => place(Test::Is),
                "!=" => place(Test::IsNot),
                _ => Marker::Other,
            });
        }
        // `in` compares texts.
        let range = match op {
            "in" | "not" => None,
            op => parse_range(Ecosystem::Pypi, &format!("{op}{}", value.trim())),
        };
        let of_python = name != "implementation_version";
        Some(match range {
            None => Marker::Other,
            Some(r) if of_python => Marker::Python(full, r),
            Some(r) => Marker::Implementation(!matches!(op, "==" | "===" | "!="), r),
        })
    }

    fn side(&mut self) -> Option<Side<'t>> {
        let rest = self.rest.trim_start();
        let quote = rest.chars().next()?;
        if matches!(quote, '\'' | '"') {
            let (text, after) = rest.get(1..)?.split_once(quote)?;
            self.rest = after;
            return Some(Side::Text(text));
        }
        let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'));
        let (name, after) = rest.split_at(end.unwrap_or(rest.len()));
        self.rest = after;
        (!name.is_empty()).then_some(Side::Name(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(requires: &str, marker: &str) -> bool {
        Pythons::new(Some(requires)).leave_out(Some(marker), None)
    }

    #[test]
    fn a_marker_for_other_versions_of_python_is_told() {
        for (requires, marker, want) in [
            (">=3.11", "python_version < '3.10'", true),
            (">=3.11", "python_version < \"3.11\"", true),
            (">=3.11", "python_version <= '3.11'", false),
            (">=3.11", "python_version < '3.12'", false),
            (">=3.11", "python_version == '3.10'", true),
            (">=3.11", "python_version == '3.11'", false),
            (">=3.11", "python_version == '3.11.*'", false),
            (">=3.11", "python_version != '3.11'", false),
            ("==3.11.*", "python_version != '3.11'", true),
            (">=3.11", "'3.10' > python_version", true),
            (">=3.11", "'3.12' > python_version", false),
            (">=3.11", "'3.10' < python_version", false),
            (">=3.9,<3.12", "'3.12' <= python_version", true),
            (">=3.9,<3.12", "'3.11' >= python_version", false),
            (">=3.9,<3.13", "'3.12' <= python_version", false),
            // The first patch version alone.
            (">=3.11", "python_full_version <= '3.11'", false),
            (">=3.9,<3.13", "python_version >= '3.13'", true),
            (">=3.9,<3.13", "python_version >= '3.12'", false),
            (">=3.9", "python_version > '3.8'", false),
            ("<3", "python_version >= '3'", true),
            (">=2.7", "python_version < '3'", false),
            (">=3.60", "python_version < '3.60'", true),
            (">=3.60", "python_version < '3.61'", false),
            // A patch version.
            (">=3.11.4", "python_full_version < '3.11.4'", true),
            (">=3.11.4", "python_full_version < '3.11.5'", false),
            (">=3.11.4", "python_full_version <= '3.11.4'", false),
            (">=3.11.4", "python_version < '3.12'", false),
            ("<3.11.4", "python_full_version >= '3.11.4'", true),
            // Parts of a marker.
            (
                ">=3.11",
                "python_version < '3.10' and sys_platform == 'linux'",
                true,
            ),
            (
                ">=3.11",
                "python_version < '3.10' or sys_platform == 'linux'",
                false,
            ),
            (
                ">=3.11",
                "sys_platform == 'linux' and (python_version < '3.10' or python_version == '3.10')",
                true,
            ),
            (
                ">=3.11",
                "(python_version < '3.10') or (python_version > '3.12')",
                false,
            ),
            (
                ">=3.8",
                "python_version < '3.10' and python_version > '3.11'",
                true,
            ),
            // Not about the version of Python, or not understood.
            (">=3.11", "sys_platform == 'win32'", false),
            (">=3.11", "extra == 'x'", false),
            (">=3.11", "python_version in '3.8 3.9'", false),
            (">=3.11", "python_version not in '3.11'", false),
            (">=3.11", "python_version < '3.10' and", false),
            (">=3.11", "python_version < '3.10' xor x == 'a'", false),
            (">=3.11", "(python_version < '3.10'", false),
            (">=3.11", "python_version < python_full_version", false),
            (">=3.11", "", false),
            ("", "python_version < '3.10'", false),
            ("what", "python_version < '3.10'", false),
        ] {
            assert_eq!(out(requires, marker), want, "{requires}: {marker}");
            // What was found is kept.
            let mut p = Pythons::new(Some(requires));
            p.leave_out(Some(marker), None);
            assert_eq!(p.leave_out(Some(marker), None), want);
        }
        assert!(!Pythons::new(None).leave_out(Some("python_version < '3'"), None));
    }

    #[test]
    fn poetry_says_it_with_a_range() {
        for (python, marker, want) in [
            ("<3.10", None, true),
            (">=3.10", None, false),
            ("~3.9", None, true),
            ("^3.9", None, false),
            ("<3.13", Some("python_version >= '3.13'"), true),
            ("<3.13", Some("python_version >= '3.12'"), false),
            ("what", None, false),
        ] {
            let mut p = Pythons::new(Some("^3.11"));
            assert_eq!(p.leave_out(marker, Some(python)), want, "{python}");
        }
    }

    /// Text from a repository is read in few steps, whatever it says.
    #[test]
    fn a_long_or_deep_marker_is_not_looked_at() {
        let long = format!("python_version < '3.10{}'", " ".repeat(MAX_MARKER));
        assert!(!out(">=3.11", &long));
        let deep = |n: usize| format!("{}python_version < '3.10'{}", "(".repeat(n), ")".repeat(n));
        assert!(out(">=3.11", &deep(MAX_DEPTH)));
        assert!(!out(">=3.11", &deep(MAX_DEPTH + 1)));
        assert!(!out(">=3.11", "python_version < '99999999999999.1'"));
        // Not one step for each version up to the one that is named.
        let steps = crate::work::steps_of(|| {
            assert!(!out(">=3.11", "python_version == '3.999999'"));
            assert!(out(
                ">=3.11",
                "python_version < '3.9' and python_version > '3.99999'"
            ));
        });
        assert!(steps < 400, "{steps}");
    }
}
