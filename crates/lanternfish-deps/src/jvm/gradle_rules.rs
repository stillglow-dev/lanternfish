//! What a Gradle build says of the version of a package, beside the version
//! in the notation: the closure of a declaration, and all that the scripts of
//! one project state of the same package.
//!
//! Nothing is evaluated. What stands under a condition may hold or not, and
//! both are kept: a version text has ` | ` between what the build can come to
//! mean ([`WAYS`]).

use std::collections::BTreeSet;

use super::gradle::{Kind, NO_MATCH, Tok, logical_end, matching};
use crate::model::Scope;
use crate::version::{Together, WAYS};

/// Callees whose block runs only sometimes, or once per element.
const BRANCHES: &[&str] = &[
    "if",
    "else",
    "when",
    "switch",
    "for",
    "while",
    "catch",
    "each",
    "forEach",
    "let",
    "takeIf",
    "withId",
    "withPlugin",
    "withType",
];

/// For each token, whether a condition decides if it is run: it is in the
/// block or the statement of a branch, or behind a `return`.
pub(crate) fn conditions(toks: &[Tok], m: &[usize]) -> Vec<bool> {
    let mut out = vec![false; toks.len()];
    // For each open block, whether it is a branch, and whether something in
    // it may already have left it.
    let mut open: Vec<(bool, bool)> = vec![(false, false)];
    let mut until = 0;
    for (i, t) in toks.iter().enumerate() {
        if t.is_p('{') {
            let sometimes = open.last().is_some_and(|(b, r)| *b || *r) || i < until;
            open.push((sometimes || is_branch(toks, m, i), false));
        } else if t.is_p('}') {
            if open.len() > 1 {
                let ended = open.pop();
                // To leave a branch is to leave what it is in.
                if let (Some((true, true)), Some(outer)) = (ended, open.last_mut()) {
                    outer.1 = true;
                }
            }
        } else if t.is_id("return") {
            if let Some(block) = open.last_mut() {
                block.1 = true;
            }
        }
        // `if (x) strictly("1.5")`: a branch without a block.
        let head_ends = t.is_id("else") || (t.is_p(')') && is_branch(toks, m, i + 1));
        let next = toks.get(i + 1);
        if head_ends && i + 1 >= until && next.is_some_and(|n| !n.is_p('{') && !n.is_id("if")) {
            until = logical_end(toks, m, i + 1, false);
        }
        let by_operator = i
            .checked_sub(1)
            .and_then(|k| toks.get(k))
            .is_some_and(|p| ['?', '&', '|', ':'].iter().any(|c| p.is_p(*c)));
        if let Some(o) = out.get_mut(i) {
            *o = i < until || by_operator || open.last().is_some_and(|(b, r)| *b || *r);
        }
    }
    out
}

/// Whether the block that opens at `open` is that of a branch: `if (x) {`,
/// `else {`, and `x -> {` of a `when`.
fn is_branch(toks: &[Tok], m: &[usize], open: usize) -> bool {
    let Some(last) = open.checked_sub(1) else {
        return false;
    };
    let callee = match toks.get(last) {
        Some(t) if t.is_p('>') => return true,
        Some(t) if t.is_p(')') => match m.get(last) {
            Some(&o) if o != NO_MATCH => o.checked_sub(1),
            _ => None,
        },
        _ => Some(last),
    };
    callee
        .and_then(|k| toks.get(k))
        .is_some_and(|t| t.kind == Kind::Ident && BRANCHES.contains(&t.text.as_str()))
}

/// One call of a closure that has to do with the version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rule {
    pub key: &'static str,
    /// The value, if it is one literal; `?` if not.
    pub value: String,
    /// The text of the first argument, if it is a string at all.
    pub text: Option<String>,
    pub line: u32,
    /// Whether a condition decides if it is called.
    pub sometimes: bool,
}

/// The rules in a closure in their order: `version { strictly("1.5") }`,
/// `isForce = true`.
pub(crate) fn closure_rules(toks: &[Tok]) -> Vec<Rule> {
    let key = |t: &Tok| {
        Some(match t.text.as_str() {
            _ if t.kind != Kind::Ident => return None,
            "strictly" => "strictly",
            "require" => "require",
            "prefer" => "prefer",
            "reject" | "rejectAll" => "reject",
            "force" | "isForce" => "force",
            _ => return None,
        })
    };
    if !toks.iter().any(|t| key(t).is_some()) {
        return Vec::new();
    }
    let sometimes = conditions(toks, &matching(toks));
    let mut out = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        let Some(key) = key(t) else {
            continue;
        };
        let mut after = toks
            .iter()
            .skip(i + 1)
            .filter(|t| !t.is_p('(') && !t.is_p('='));
        let value = after.next();
        // Nothing is done with the value: `"1." + x`, `true && x`.
        let alone = |v: &Tok| {
            after.clone().next().is_none_or(|t| match t.kind {
                Kind::Punct => [')', '}', ';', ','].iter().any(|c| t.is_p(*c)),
                _ => t.line > v.line,
            })
        };
        let known = match (key, value.filter(|v| alone(v))) {
            ("force", Some(v)) if v.is_id("false") || v.is_id("true") => v.text.clone(),
            ("force", _) => "?".to_string(),
            (_, Some(v)) if v.kind == Kind::Str && !v.text.contains('$') => v.text.clone(),
            _ => "?".to_string(),
        };
        out.push(Rule {
            key,
            value: known,
            text: value
                .filter(|v| v.kind == Kind::Str && alone(v))
                .map(|v| v.text.clone()),
            line: t.line,
            sometimes: sometimes.get(i).copied().unwrap_or(true),
        });
    }
    out
}

/// The version of one declaration, as its rules leave it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Rich {
    pub strictly: Option<String>,
    pub require: Option<String>,
    pub prefer: Option<String>,
    pub reject: Option<String>,
    /// `force=1.5` of an enforced platform.
    enforced: Option<String>,
    /// `isForce`: `true`, or `?`.
    forced: Option<String>,
}

impl Rich {
    /// Read what [`Rich::raw`] and the parsers write.
    pub(crate) fn read(raw: &str) -> Rich {
        let mut rich = Rich::default();
        for part in raw.split(';') {
            let (key, value) = part.split_once('=').unwrap_or(("require", part));
            let slot = match key {
                "strictly" => &mut rich.strictly,
                "prefer" => &mut rich.prefer,
                "reject" => &mut rich.reject,
                "force" => &mut rich.enforced,
                "require" => &mut rich.require,
                // Not of the parsers: a text with a `=` in it.
                _ => {
                    return Rich {
                        require: Some(raw.to_string()),
                        ..Rich::default()
                    };
                }
            };
            *slot = Some(value.to_string());
        }
        if let Some(only) = raw.strip_suffix("!!").filter(|v| !v.contains('=')) {
            rich.strictly = Some(only.to_string());
            rich.require = None;
        }
        rich
    }

    /// `strictly` and `require` replace each other, and they and `prefer`
    /// take back what was rejected before.
    fn apply(&mut self, rule: &Rule) {
        let value = Some(rule.value.clone());
        match rule.key {
            "strictly" => {
                self.strictly = value;
                (self.require, self.enforced, self.reject) = (None, None, None);
            }
            "require" => {
                self.require = value;
                (self.strictly, self.enforced, self.reject) = (None, None, None);
            }
            "prefer" => {
                self.prefer = value;
                self.reject = None;
            }
            "reject" => self.reject = value,
            _ => self.forced = value.filter(|v| v != "false"),
        }
    }

    /// The version that counts, before what is preferred.
    pub(crate) fn principal(&self) -> Option<&str> {
        self.strictly
            .as_deref()
            .or(self.enforced.as_deref())
            .or(self.require.as_deref())
    }

    /// As one text: `strictly=1.5;reject=1.6`, or `1.5` where it only says
    /// `require`.
    pub(crate) fn raw(&self) -> String {
        let forced = match self.forced.as_deref() {
            Some("true") => Some(self.principal().unwrap_or("?")),
            other => other,
        };
        let force = forced.or(self.enforced.as_deref());
        let or_else = |v: &Option<String>| force.is_none().then(|| v.clone()).flatten();
        let parts: Vec<(&str, String)> = [
            ("strictly", or_else(&self.strictly)),
            ("force", force.map(str::to_string)),
            ("require", or_else(&self.require)),
            ("prefer", self.prefer.clone()),
            ("reject", self.reject.clone()),
        ]
        .into_iter()
        .filter_map(|(k, v)| Some((k, v?)))
        .collect();
        match &parts[..] {
            [("require", v)] => v.clone(),
            _ => parts
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(";"),
        }
    }
}

/// Most ways one declaration is followed through, most rules in it, and the
/// longest version text that is kept for each of them.
const MAX_WAYS: usize = 8;
const MAX_RULES: usize = 64;
const MAX_TEXT: usize = 256;

/// All that a declaration of `own` can come to mean by `rules`: one way, or
/// more where a condition decides. `None`: too many.
pub(crate) fn ways(own: Option<&str>, rules: &[Rule]) -> Option<Vec<Rich>> {
    let long = |v: &String| v.len() > MAX_TEXT;
    if rules.len() > MAX_RULES
        || rules.iter().any(|r| long(&r.value))
        || own.is_some_and(|own| own.len() > MAX_WAYS * MAX_TEXT)
    {
        return None;
    }
    let mut all: Vec<Rich> = Vec::new();
    for raw in own.unwrap_or_default().split(WAYS) {
        all.push(if own.is_some() {
            Rich::read(raw)
        } else {
            Rich::default()
        });
    }
    for rule in rules {
        let mut after = Vec::new();
        for way in all {
            let mut with = way.clone();
            with.apply(rule);
            if rule.sometimes && !after.contains(&way) {
                after.push(way);
            }
            if !after.contains(&with) {
                after.push(with);
            }
        }
        all = after;
        if all.len() > MAX_WAYS {
            return None;
        }
    }
    Some(all)
}

/// The classpaths of a project that a configuration is part of. Those of the
/// Java plugins are known; what any other configuration is part of is not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Paths {
    Known(u8),
    Other(String),
}

const COMPILE: u8 = 1;
const RUNTIME: u8 = 2;
const TEST_COMPILE: u8 = 4;
const TEST_RUNTIME: u8 = 8;
const PROCESSOR: u8 = 16;
const BUILDSCRIPT: u8 = 32;

impl Paths {
    /// `place` names the source set of a `dependencies` block that is not the
    /// project's own.
    pub(crate) fn of(config: &str, buildscript: bool, place: Option<&str>) -> Paths {
        if buildscript {
            return Paths::Known(BUILDSCRIPT);
        }
        if let Some(place) = place {
            return Paths::Other(format!("{place}.{config}"));
        }
        Paths::Known(match config {
            "api" | "implementation" | "compile" => COMPILE | RUNTIME | TEST_COMPILE | TEST_RUNTIME,
            "compileOnly" | "compileOnlyApi" => COMPILE,
            "runtimeOnly" | "runtime" => RUNTIME | TEST_RUNTIME,
            "testImplementation" | "testCompile" => TEST_COMPILE | TEST_RUNTIME,
            "testCompileOnly" => TEST_COMPILE,
            "testRuntimeOnly" | "testRuntime" => TEST_RUNTIME,
            "annotationProcessor" => PROCESSOR,
            other => return Paths::Other(other.to_string()),
        })
    }

    /// Whether what is declared for `self` counts in all classpaths that a
    /// dependency of `scope` is for; `None`: in some of them.
    pub(crate) fn counts_for(&self, scope: Scope) -> Option<bool> {
        let of = match scope {
            Scope::Compile => COMPILE | RUNTIME,
            Scope::Provided => COMPILE,
            Scope::Runtime => RUNTIME,
            Scope::Test => TEST_COMPILE | TEST_RUNTIME,
            _ => return Some(true),
        };
        match self {
            Paths::Known(set) if set & of == of => Some(true),
            Paths::Known(set) if set & of == 0 => Some(false),
            Paths::Known(_) => None,
            Paths::Other(_) => Some(true),
        }
    }

    /// Each classpath of its own.
    fn each(&self) -> Vec<Paths> {
        match self {
            Paths::Known(set) => (0..8)
                .map(|bit| 1 << bit)
                .filter(|bit| set & bit != 0)
                .map(Paths::Known)
                .collect(),
            other => vec![other.clone()],
        }
    }

    /// Whether what is declared for `self` is in the classpath `one`; `None`
    /// where that is not known.
    fn has(&self, one: &Paths) -> Option<bool> {
        match (self, one) {
            (Paths::Known(set), Paths::Known(bit)) => Some(set & bit != 0),
            // The build script has a world of its own.
            (Paths::Known(BUILDSCRIPT), _) | (_, Paths::Known(BUILDSCRIPT)) => Some(false),
            (Paths::Other(a), Paths::Other(b)) if a == b => Some(true),
            _ => None,
        }
    }
}

/// What one statement of a build says of the version of a package.
#[derive(Debug, Clone)]
pub(super) struct Stated {
    /// `None`: no version.
    pub raw: Option<String>,
    /// `None`: everywhere but in the build script.
    pub on: Option<Paths>,
    pub sometimes: bool,
    /// Whether it brings the package in, which a constraint does not.
    pub dependency: bool,
}

impl Stated {
    fn has(&self, one: &Paths) -> Option<bool> {
        match &self.on {
            Some(on) => on.has(one),
            None => Some(*one != Paths::Known(BUILDSCRIPT)),
        }
    }
}

/// Most statements of one package that are taken together, and most text of
/// what they come to.
const MAX_STATED: usize = 32;
const MAX_TOGETHER: usize = 16 * 1024;

/// What a project says of one package, for each classpath that has it.
/// `None`: the rows say the same, each on its own.
pub(super) fn together(stated: &[Stated]) -> Option<Vec<Together>> {
    let mut distinct: Vec<&Stated> = Vec::new();
    for s in stated {
        let known = distinct.iter().any(|d| {
            (&d.raw, &d.on, d.sometimes, d.dependency) == (&s.raw, &s.on, s.sometimes, s.dependency)
        });
        if known {
            continue;
        }
        let long = s
            .raw
            .as_ref()
            .is_some_and(|raw| raw.len() > MAX_WAYS * MAX_TEXT);
        if distinct.len() == MAX_STATED || long {
            return Some(vec![Together::unknown()]);
        }
        distinct.push(s);
    }
    let mut paths: Vec<Paths> = Vec::new();
    for s in distinct.iter().filter(|s| s.dependency) {
        for one in s.on.iter().flat_map(Paths::each) {
            if !paths.contains(&one) {
                paths.push(one);
            }
        }
    }
    let mut out: Vec<Together> = Vec::new();
    let mut size = 0;
    for one in &paths {
        let certain = |s: &&&Stated| s.has(one) == Some(true) && !s.sometimes;
        let possible = |s: &&&Stated| s.has(one) != Some(false);
        // Without a declaration that always holds, it is any one of the
        // others that brings the package in.
        let brought = distinct.iter().any(|s| s.dependency && certain(&s));
        let first: Vec<Option<&Stated>> = if brought {
            vec![None]
        } else {
            let alone = |s: &&&Stated| s.dependency && s.has(one) == Some(true);
            distinct.iter().filter(alone).map(|s| Some(*s)).collect()
        };
        for first in first {
            let texts = |of: &dyn Fn(&&&Stated) -> bool| -> BTreeSet<String> {
                let of = distinct.iter().filter(|s| of(s));
                of.filter_map(|s| s.raw.clone()).collect()
            };
            let mut all = texts(&certain);
            all.extend(first.and_then(|s| s.raw.clone()));
            let maybe: BTreeSet<String> = texts(&possible).difference(&all).cloned().collect();
            let way = Together {
                all: all.into_iter().collect(),
                maybe: maybe.into_iter().collect(),
            };
            if out.contains(&way) {
                continue;
            }
            let texts = way.all.iter().chain(&way.maybe);
            size += 1 + texts.map(String::len).sum::<usize>();
            if size > MAX_TOGETHER {
                return Some(vec![Together::unknown()]);
            }
            out.push(way);
        }
    }
    // No version at all is stated.
    if (out.iter()).all(|w| w.all.is_empty() && w.maybe.is_empty()) {
        return None;
    }
    let of_the_rows = match &out[..] {
        [Together { all, maybe }] => {
            let [one] = &all[..] else {
                return Some(out);
            };
            maybe.is_empty()
                && (distinct.iter()).any(|s| s.dependency && s.raw.as_ref() == Some(one))
        }
        _ => false,
    };
    (!of_the_rows).then_some(out)
}
