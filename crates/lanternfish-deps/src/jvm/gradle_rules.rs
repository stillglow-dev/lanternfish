//! What a Gradle build says of the version of a package, beside the version
//! in the notation: the closure of a declaration, and all that the scripts of
//! one project state of the same package.
//!
//! Nothing is evaluated. What stands under a condition may hold or not, and
//! both are kept: a version text has ` | ` between what the build can come to
//! mean ([`WAYS`]).

use std::collections::{BTreeSet, HashMap};

use super::gradle::{Kind, NO_MATCH, Tok, call_args, logical_end, matching};
use super::gradle_scripts::{Extends, chain_start, is_kept};
use crate::model::Scope;
use crate::version::{Together, WAYS, is_strict_range};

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
    "doFirst",
    "doLast",
];

/// For each token, whether a condition decides if it is run: it is in the
/// block or the statement of a branch, or behind a `return`.
pub(crate) fn conditions(toks: &[Tok], m: &[usize]) -> Vec<bool> {
    let mut out = vec![false; toks.len()];
    // For each open block, whether it is a branch, whether something in it may
    // already have left it, and whether that leaves the block around it too.
    let mut open: Vec<(bool, bool, bool)> = vec![(false, false, false)];
    let mut until = 0;
    for (i, t) in toks.iter().enumerate() {
        if t.is_p('{') {
            let sometimes = open.last().is_some_and(|(b, r, _)| *b || *r) || i < until;
            let branch = sometimes || is_branch(toks, m, i);
            open.push((branch, false, is_statement(toks, m, i)));
        } else if t.is_p('}') {
            if open.len() > 1 {
                let ended = open.pop();
                // To leave a branch is to leave what it is in.
                if let (Some((true, true, true)), Some(outer)) = (ended, open.last_mut()) {
                    outer.1 = true;
                }
            }
        } else if t.is_id("return") {
            if let Some(block) = open.last_mut() {
                block.1 = true;
            }
        }
        // `if (x) strictly("1.5")`: a branch without a block.
        let head_ends = t.is_id("else") || (t.is_p(')') && is_head(toks, m, i));
        let next = toks.get(i + 1);
        if head_ends && i + 1 >= until && next.is_some_and(|n| !n.is_p('{') && !n.is_id("if")) {
            until = logical_end(toks, m, i + 1, false);
        }
        let by_operator = i
            .checked_sub(1)
            .and_then(|k| toks.get(k))
            .is_some_and(|p| ['?', '&', '|', ':'].iter().any(|c| p.is_p(*c)));
        if let Some(o) = out.get_mut(i) {
            *o = i < until || by_operator || open.last().is_some_and(|(b, r, _)| *b || *r);
        }
    }
    out
}

/// Whether the `)` at `end` ends the head of a branch, whose statement may
/// have no block.
fn is_head(toks: &[Tok], m: &[usize], end: usize) -> bool {
    let open = m.get(end).copied().filter(|o| *o != NO_MATCH);
    let callee = open.and_then(|o| toks.get(o.checked_sub(1)?));
    callee.is_some_and(|t| t.is_id("if") || t.is_id("for") || t.is_id("while"))
}

/// Whether the block that opens at `open` is that of a statement, and no
/// closure or function, which a `return` leaves alone.
fn is_statement(toks: &[Tok], m: &[usize], open: usize) -> bool {
    const STATEMENTS: &[&str] = &[
        "if", "else", "when", "switch", "for", "while", "try", "catch",
    ];
    let Some(last) = open.checked_sub(1) else {
        return false;
    };
    let name = match toks.get(last) {
        Some(t) if t.is_p('>') => return true,
        Some(t) if t.is_p(')') => (m.get(last).copied())
            .filter(|o| *o != NO_MATCH)
            .and_then(|o| o.checked_sub(1)),
        _ => Some(last),
    };
    name.and_then(|k| toks.get(k))
        .is_some_and(|t| STATEMENTS.contains(&t.text.as_str()))
}

/// Whether the block that opens at `open` may not run: `if (x) {`, `else {`,
/// `x -> {` of a `when`, `x?.run {`, `x && f {`, and the body of a function or
/// a closure that is only kept.
fn is_branch(toks: &[Tok], m: &[usize], open: usize) -> bool {
    let Some(last) = open.checked_sub(1) else {
        return false;
    };
    let callee = match toks.get(last) {
        Some(t) if t.is_p('>') || t.is_p('=') => return true,
        Some(t) if t.is_p(')') => match m.get(last) {
            Some(&o) if o != NO_MATCH => o.checked_sub(1),
            _ => None,
        },
        _ => Some(last),
    };
    let named = callee.and_then(|k| toks.get(k).map(|t| (k, t)));
    let Some((k, name)) = named.filter(|(_, t)| t.kind == Kind::Ident) else {
        return false;
    };
    if BRANCHES.contains(&name.text.as_str()) || is_kept(toks, m, open) {
        return true;
    }
    let (start, safe) = chain_start(toks, m, k);
    let before = start.checked_sub(1).and_then(|k| toks.get(k));
    safe || before.is_some_and(|p| ['?', '&', '|', ':'].iter().any(|c| p.is_p(*c)))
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
    let m = &matching(toks)[..];
    let sometimes = conditions(toks, m);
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
            ("reject", _) => rejected(toks, m, i).unwrap_or_else(|| "?".to_string()),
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

/// The versions of `reject("1.6", "1.7")` as `1.6,1.7`, and `+` for
/// `rejectAll()`. `None`: they are not all literals.
fn rejected(toks: &[Tok], m: &[usize], i: usize) -> Option<String> {
    let name = toks.get(i)?;
    let (args, _) = call_args(toks, m, i)?;
    if name.is_id("rejectAll") {
        return args.is_empty().then(|| "+".to_string());
    }
    let texts: Option<Vec<&str>> = (args.iter())
        .map(|a| match &a[..] {
            [t] if t.kind == Kind::Str && !t.text.contains(['$', ',']) => Some(&t.text[..]),
            _ => None,
        })
        .collect();
    texts.filter(|t| !t.is_empty()).map(|t| t.join(","))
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

/// The classpaths that a configuration is a part of: those of the Java
/// plugins, and by name those of the build's own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Paths {
    known: u16,
    /// Those it may be a part of.
    maybe: u16,
    /// Those that have it through the project itself or its test fixtures,
    /// beside what they say themselves.
    through: u16,
    named: Vec<String>,
    /// Whether any other may have it too, but that of the build script.
    open: bool,
}

/// One classpath.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Classpath {
    Known(u16),
    /// By name, and whether a plugin may make it a part of others.
    Named(String, bool),
}

impl Classpath {
    pub(crate) const COMPILE: Classpath = Classpath::Known(COMPILE);
    pub(crate) const RUNTIME: Classpath = Classpath::Known(RUNTIME);
    pub(crate) const TEST_COMPILE: Classpath = Classpath::Known(TEST_COMPILE);
    pub(crate) const TEST_RUNTIME: Classpath = Classpath::Known(TEST_RUNTIME);

    pub(crate) fn is_of_the_build_script(&self) -> bool {
        *self == Classpath::Known(BUILDSCRIPT)
    }
}

const COMPILE: u16 = 1;
const RUNTIME: u16 = 2;
const TEST_COMPILE: u16 = 4;
const TEST_RUNTIME: u16 = 8;
const PROCESSOR: u16 = 16;
const TEST_PROCESSOR: u16 = 32;
const BUILDSCRIPT: u16 = 64;
const FIXTURES_COMPILE: u16 = 128;
const FIXTURES_RUNTIME: u16 = 256;

/// The classpaths of a configuration that a Java plugin makes: those it is a
/// part of, and those that have it through the project's own artifacts.
fn of_java(config: &str) -> Option<(u16, u16)> {
    const MAIN: u16 = COMPILE | RUNTIME | TEST_COMPILE | TEST_RUNTIME;
    const FIXTURES: u16 = FIXTURES_COMPILE | FIXTURES_RUNTIME;
    const TESTS: u16 = TEST_COMPILE | TEST_RUNTIME;
    Some(match config {
        "api" => (MAIN, FIXTURES),
        "implementation" | "compile" => (MAIN, FIXTURES_RUNTIME),
        "compileOnly" => (COMPILE, 0),
        "compileOnlyApi" => (COMPILE | TEST_COMPILE, FIXTURES),
        "runtimeOnly" | "runtime" => (RUNTIME | TEST_RUNTIME, FIXTURES_RUNTIME),
        "testImplementation" | "testCompile" => (TESTS, 0),
        "testCompileOnly" | "testCompileClasspath" => (TEST_COMPILE, 0),
        "testRuntimeOnly" | "testRuntime" | "testRuntimeClasspath" => (TEST_RUNTIME, 0),
        "annotationProcessor" => (PROCESSOR, 0),
        "testAnnotationProcessor" => (TEST_PROCESSOR, 0),
        "compileClasspath" => (COMPILE, 0),
        "runtimeClasspath" => (RUNTIME, 0),
        "testFixturesApi" => (FIXTURES, TESTS),
        "testFixturesImplementation" => (FIXTURES, TEST_RUNTIME),
        "testFixturesCompileOnly" | "testFixturesCompileClasspath" => (FIXTURES_COMPILE, 0),
        "testFixturesCompileOnlyApi" => (FIXTURES_COMPILE, TEST_COMPILE),
        "testFixturesRuntimeOnly" => (FIXTURES_RUNTIME, TEST_RUNTIME),
        "testFixturesRuntimeClasspath" => (FIXTURES_RUNTIME, 0),
        _ => return None,
    })
}

/// Configurations that stand for themselves: those of tools.
fn is_of_a_tool(config: &str) -> bool {
    const TOOLS: &[&str] = &[
        "checkstyle",
        "pmd",
        "codenarc",
        "spotbugs",
        "ktlint",
        "detektPlugins",
    ];
    let named = |prefix: &str| {
        (config.strip_prefix(prefix))
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_lowercase()))
    };
    TOOLS.contains(&config) || named("kapt") || named("ksp") || named("jacoco")
}

/// Which configuration is a part of which, for one project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Configurations {
    /// The configurations that extend each one, and whether a condition
    /// decides on it.
    subs: HashMap<String, Vec<(String, bool)>>,
    made: BTreeSet<String>,
    sets: BTreeSet<String>,
    unread: bool,
    /// Whether the project has test fixtures.
    pub fixtures: bool,
}

/// Most steps from one configuration to those that extend it.
const MAX_EXTENDS: usize = 64;

impl Configurations {
    /// Add what a script says. Beside what a script of the project itself
    /// says, nothing is certain.
    pub(crate) fn add(&mut self, more: &Extends, certain: bool) {
        for (sub, sup, sometimes) in &more.pairs {
            let subs = self.subs.entry(sup.clone()).or_default();
            subs.push((sub.clone(), *sometimes || !certain));
        }
        self.made.extend(more.made.iter().cloned());
        self.sets.extend(more.sets.iter().cloned());
        self.unread |= more.unread;
    }

    /// The classpaths of the source set that `config` belongs to.
    fn of_a_set(&self, config: &str) -> Option<Vec<String>> {
        const PARTS: &[(&str, bool, bool)] = &[
            ("Implementation", true, true),
            ("CompileOnlyApi", true, false),
            ("CompileOnly", true, false),
            ("RuntimeOnly", false, true),
            ("CompileClasspath", true, false),
            ("RuntimeClasspath", false, true),
            ("AnnotationProcessor", false, false),
            ("Api", true, true),
        ];
        let (set, compile, runtime) = PARTS
            .iter()
            .find_map(|(part, c, r)| Some((config.strip_suffix(part)?, *c, *r)))?;
        if !self.sets.contains(set) {
            return None;
        }
        let mut out = Vec::new();
        if compile {
            out.push(format!("{set}CompileClasspath"));
        }
        if runtime {
            out.push(format!("{set}RuntimeClasspath"));
        }
        if out.is_empty() {
            out.push(config.to_string());
        }
        Some(out)
    }

    fn alone(&self, config: &str) -> Paths {
        if let Some((known, maybe)) = of_java(config) {
            // The fixtures have what the module itself needs, and its tests
            // what the fixtures need.
            let through = self.fixtures || config.starts_with("testFixtures");
            return Paths {
                known,
                maybe,
                through: if through { maybe } else { 0 },
                ..Paths::default()
            };
        }
        if let Some(named) = self.of_a_set(config) {
            return Paths {
                named,
                ..Paths::default()
            };
        }
        Paths {
            named: vec![config.to_string()],
            open: !self.made.contains(config) && !is_of_a_tool(config),
            ..Paths::default()
        }
    }

    /// The classpaths that have what is declared for `config`. `place` names
    /// the source set of a `dependencies` block that is not the project's own.
    pub(crate) fn paths(&self, config: &str, buildscript: bool, place: Option<&str>) -> Paths {
        if buildscript {
            return Paths::buildscript();
        }
        if let Some(place) = place {
            return Paths {
                named: vec![format!("{place}.{config}")],
                open: true,
                ..Paths::default()
            };
        }
        let mut out = self.alone(config);
        out.open |= self.unread;
        // Those that extend it, and those that extend them.
        let mut seen = vec![(config.to_string(), true)];
        let mut next = 0;
        while let Some((sup, certain)) = seen.get(next).cloned() {
            next += 1;
            for (sub, sometimes) in self.subs.get(&sup).into_iter().flatten() {
                let certain = certain && !sometimes;
                let known = |(name, c): &(String, bool)| name == sub && (*c || !certain);
                if seen.iter().any(known) {
                    continue;
                }
                if seen.len() == MAX_EXTENDS {
                    out.open = true;
                    return out;
                }
                seen.push((sub.clone(), certain));
                let more = self.alone(sub);
                out.maybe |= more.maybe;
                out.through |= more.through;
                if certain {
                    out.known |= more.known;
                    out.named.extend(more.named);
                    out.open |= more.open;
                } else {
                    out.maybe |= more.known;
                    out.open |= more.open || !more.named.is_empty();
                }
            }
        }
        out.named.sort();
        out.named.dedup();
        out
    }

    /// The classpath of the name, for a rule that is for one configuration
    /// only. It says nothing of those that extend it.
    pub(crate) fn only(&self, config: &str) -> Paths {
        let known = if config.ends_with("Classpath") || config.ends_with("nnotationProcessor") {
            of_java(config).map_or(0, |(known, _)| known)
        } else {
            0
        };
        Paths {
            known,
            named: vec![config.to_string()],
            ..Paths::default()
        }
    }
}

impl Paths {
    pub(crate) fn buildscript() -> Paths {
        Paths {
            known: BUILDSCRIPT,
            ..Paths::default()
        }
    }

    /// The classpaths that a dependency of `scope` declared for `self` is
    /// meant for.
    pub(crate) fn meant_by(&self, scope: Scope) -> Vec<Classpath> {
        const TESTS: u16 =
            TEST_COMPILE | TEST_RUNTIME | TEST_PROCESSOR | FIXTURES_COMPILE | FIXTURES_RUNTIME;
        let of = match scope {
            Scope::Compile => COMPILE | RUNTIME,
            Scope::Provided => COMPILE,
            Scope::Runtime => RUNTIME,
            Scope::Test => TESTS,
            Scope::Build => PROCESSOR | BUILDSCRIPT,
            _ => 0,
        };
        let own = |c: &Classpath| match c {
            Classpath::Known(bit) => of == 0 || of & bit != 0,
            Classpath::Named(..) => true,
        };
        self.each().into_iter().filter(own).collect()
    }

    /// Each classpath of its own.
    pub(crate) fn each(&self) -> Vec<Classpath> {
        let known = (0..16)
            .map(|bit| 1 << bit)
            .filter(|bit| (self.known | self.through) & bit != 0)
            .map(Classpath::Known);
        let named = self
            .named
            .iter()
            .map(|name| Classpath::Named(name.clone(), self.open));
        known.chain(named).collect()
    }

    /// Whether what is declared for `self` is in the classpath `one`; `None`
    /// where that is not known.
    pub(crate) fn has(&self, one: &Classpath) -> Option<bool> {
        let (certain, possible) = match one {
            Classpath::Known(BUILDSCRIPT) => (self.known & BUILDSCRIPT != 0, false),
            Classpath::Known(bit) => (self.known & bit != 0, self.maybe & bit != 0 || self.open),
            Classpath::Named(name, open) => (
                self.named.contains(name),
                (self.open || *open) && self.known & BUILDSCRIPT == 0,
            ),
        };
        match (certain, possible) {
            (true, _) => Some(true),
            (false, true) => None,
            (false, false) => Some(false),
        }
    }
}

/// What one statement of a build says of the version of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stated {
    /// `None`: no version.
    pub raw: Option<String>,
    /// `None`: everywhere but in the build script.
    pub on: Option<Paths>,
    pub sometimes: bool,
    /// Whether it brings the package in, which a constraint does not.
    pub dependency: bool,
}

impl Stated {
    /// Whether it can be what brings the package into the classpath `one`.
    fn may_bring(&self, one: &Classpath) -> bool {
        let through = |on: &Paths| matches!(one, Classpath::Known(bit) if on.through & bit != 0);
        self.has(one) == Some(true) || self.on.as_ref().is_some_and(through)
    }

    pub(crate) fn has(&self, one: &Classpath) -> Option<bool> {
        match &self.on {
            Some(on) => on.has(one),
            None => Some(*one != Classpath::Known(BUILDSCRIPT)),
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
    let mut paths: Vec<Classpath> = Vec::new();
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
            let alone = |s: &&&Stated| s.dependency && s.may_bring(one);
            distinct.iter().filter(alone).map(|s| Some(*s)).collect()
        };
        for first in first {
            let texts = |of: &dyn Fn(&&&Stated) -> bool| -> BTreeSet<String> {
                let of = distinct.iter().filter(|s| of(s));
                of.filter_map(|s| s.raw.clone()).collect()
            };
            let mut all = texts(&certain);
            // A strict range binds only the project that states it.
            let binds = |s: &&Stated| {
                let range = |raw: &String| raw.split(WAYS).any(is_strict_range);
                s.has(one) == Some(true) || !s.raw.as_ref().is_some_and(range)
            };
            all.extend(first.filter(binds).and_then(|s| s.raw.clone()));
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
