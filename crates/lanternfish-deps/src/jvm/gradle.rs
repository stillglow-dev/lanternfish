//! Gradle, statically: Groovy and Kotlin DSL scripts are tokenized and only
//! literal shapes are recognized, never evaluated.
//!
//! - `settings.gradle(.kts)`: `rootProject.name`, `include(...)`,
//!   `includeBuild(...)`, `project(":x").projectDir / .name`.
//! - Build scripts (`build.gradle(.kts)` or `<dir>/<dir>.gradle(.kts)`):
//!   `dependencies {}` blocks (string, map, `platform` / `enforcedPlatform`,
//!   `project(":x")`, `projects.x` accessors, `libs.*` catalog accessors and
//!   bundles, `kotlin("x")`), `plugins {}`, `group` / `version`,
//!   `archivesName`, publishing `artifactId` / `coordinates(...)`, simple
//!   `val` / `def` / `ext` string variables, and top-level string
//!   constants of build-logic Kotlin. `dependencies {}` inside the root's
//!   `allprojects {}` / `subprojects {}` / `configure(subprojects.filter
//!   { ... }) {}` land on the projects they configure (minus those the
//!   filter visibly rules out), cited in the root script.
//! - Precompiled convention plugins (`src/main/kotlin/<id>.gradle.kts`):
//!   their `group` / `version` flow into every project that applies them.
//! - `gradle.properties`: `GROUP`, `group`, `VERSION_NAME`, `version`,
//!   `POM_ARTIFACT_ID`, and every key as a variable.
//! - `gradle/<name>.versions.toml`: libraries, bundles, plugins, versions.
//! - `gradle.lockfile`: locked versions.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::gradle_forms::{Cond, Does, Holds, Of, Step, is_known_member, steps};
use super::gradle_layout::{Dir, Found, Layout, Projects, layout};
use super::gradle_receivers::{
    OF_THE_BUILD, Over, Place, Pred, Reader, Spread, Text, Thing, What, Which,
};
use super::gradle_rules::{
    Configurations, Paths, Rich, Rule, Stated, closure_rules, conditions, together, together_of,
    ways,
};
use super::gradle_scripts::{
    Extends, Package, Values, Vars, added_by, chain_start, concatenated, extends, of_a_map,
    property_name, vars,
};
use super::gradle_unroll::Scripts;
use super::{Out, at, dep, join, maven_coord, toml, version_constraint};
use crate::model::{
    BuildSystem, Confidence, Constraint, Coordinate, DepSource, DiagCode, Ecosystem, Module,
    ModuleIdx, ModuleRole, Provenance, Publication, Published, Resolution, Scope, Severity,
};
use crate::parser::{ParseInput, SourceFile, basename, classify_role, dirname};
use crate::version::{Together, WAYS};

/// Stands in for an escaped `\$` inside a string literal.
pub(super) const ESCAPED_DOLLAR: char = '\u{E000}';
pub(crate) const NO_MATCH: usize = usize::MAX;
/// Template expansions (references resolved) per top-level value.
const EXPANSION_BUDGET: usize = 10_000;
/// Longest expanded string.
const MAX_EXPANDED_LEN: usize = 64 * 1024;
/// Marker for a reference abandoned by the budget or length cap.
const EXPANSION_CAP: &str = "<expansion cap>";

// ---------------------------------------------------------------- lexer

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Ident,
    Str,
    Num,
    Punct,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tok {
    pub(crate) kind: Kind,
    pub(crate) text: String,
    pub(crate) line: u32,
    /// A double-quoted string (templates `$x` / `${x}` apply).
    pub(crate) interp: bool,
}

impl Tok {
    pub(crate) fn is_p(&self, c: char) -> bool {
        self.kind == Kind::Punct && self.text.len() == c.len_utf8() && self.text.starts_with(c)
    }

    pub(crate) fn is_id(&self, s: &str) -> bool {
        self.kind == Kind::Ident && self.text == s
    }

    fn is_open(&self) -> bool {
        self.is_p('(') || self.is_p('[') || self.is_p('{')
    }
}

pub(crate) fn lex(src: &str, kotlin: bool, max_nesting: usize) -> Vec<Tok> {
    let cs: Vec<char> = src.chars().collect();
    let at = |k: usize| cs.get(k).copied();
    let mut toks = Vec::new();
    let mut i = 0usize;
    let mut line = 1u32;
    while let Some(c) = at(i) {
        if c == '\n' {
            line = line.saturating_add(1);
            i += 1;
        } else if c.is_whitespace() {
            i += 1;
        } else if c == '/' && at(i + 1) == Some('/') {
            while at(i).is_some_and(|c| c != '\n') {
                i += 1;
            }
        } else if c == '/' && at(i + 1) == Some('*') {
            i += 2;
            let mut depth = 1usize;
            while let Some(c) = at(i) {
                if c == '\n' {
                    line = line.saturating_add(1);
                }
                if c == '*' && at(i + 1) == Some('/') {
                    i += 2;
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    continue;
                }
                if kotlin && c == '/' && at(i + 1) == Some('*') && depth < max_nesting {
                    depth += 1;
                    i += 2;
                    continue;
                }
                i += 1;
            }
        } else if c == '#' && i == 0 && at(1) == Some('!') {
            while at(i).is_some_and(|c| c != '\n') {
                i += 1;
            }
        } else if c == '"' || c == '\'' {
            let start_line = line;
            let triple = at(i + 1) == Some(c) && at(i + 2) == Some(c);
            let raw = triple && kotlin;
            i += if triple { 3 } else { 1 };
            let mut s = String::new();
            while let Some(d) = at(i) {
                if triple {
                    if d == c && at(i + 1) == Some(c) && at(i + 2) == Some(c) {
                        i += 3;
                        break;
                    }
                } else if d == c {
                    i += 1;
                    break;
                } else if d == '\n' {
                    break; // unterminated: stop at the line end
                }
                if d == '\\' && !raw {
                    if let Some((said, end)) = unicode_escape(&cs, i, kotlin) {
                        s.push(if said == '$' { ESCAPED_DOLLAR } else { said });
                        i = end;
                        continue;
                    }
                    match at(i + 1) {
                        Some('$') => s.push(ESCAPED_DOLLAR),
                        Some('n') => s.push('\n'),
                        Some('t') => s.push('\t'),
                        Some('r') => s.push('\r'),
                        Some('b') => s.push('\u{8}'),
                        Some('f') if !kotlin => s.push('\u{c}'),
                        Some('\n') => line = line.saturating_add(1),
                        Some(x) => s.push(x),
                        None => {}
                    }
                    i += 2;
                    continue;
                }
                if c == '"' && d == '$' && at(i + 1) == Some('{') {
                    // Copy a template verbatim, skipping nested strings.
                    s.push_str("${");
                    i += 2;
                    let mut depth = 1usize;
                    while let Some(e) = at(i) {
                        if e == '\n' {
                            line = line.saturating_add(1);
                        }
                        if e == '{' {
                            depth += 1;
                            if depth > max_nesting {
                                break;
                            }
                        } else if e == '}' {
                            depth -= 1;
                            if depth == 0 {
                                s.push('}');
                                i += 1;
                                break;
                            }
                        } else if e == '"' || e == '\'' {
                            s.push(e);
                            i += 1;
                            while let Some(g) = at(i) {
                                s.push(g);
                                i += 1;
                                if g == '\\' {
                                    if let Some(h) = at(i) {
                                        s.push(h);
                                        i += 1;
                                    }
                                    continue;
                                }
                                if g == e || g == '\n' {
                                    break;
                                }
                            }
                            continue;
                        }
                        s.push(e);
                        i += 1;
                    }
                    continue;
                }
                if d == '\n' {
                    line = line.saturating_add(1);
                }
                // `"$a.b"` is `${a}.b` in Kotlin, and `${a.b}` in Groovy.
                if kotlin && c == '"' && d == '$' {
                    let starts = |c: char| c.is_alphabetic() || c == '_';
                    let mut end = i + 1;
                    while at(end).is_some_and(|c| c.is_alphanumeric() || c == '_') {
                        end += 1;
                    }
                    if at(i + 1).is_some_and(starts)
                        && at(end) == Some('.')
                        && at(end + 1).is_some_and(starts)
                    {
                        s.push_str("${");
                        s.extend(cs.get(i + 1..end).unwrap_or_default());
                        s.push('}');
                        i = end;
                        continue;
                    }
                }
                s.push(d);
                i += 1;
            }
            toks.push(Tok {
                kind: Kind::Str,
                text: s,
                line: start_line,
                interp: c == '"',
            });
        } else if c == '`' {
            i += 1;
            let mut s = String::new();
            while let Some(d) = at(i) {
                i += 1;
                if d == '`' || d == '\n' {
                    break;
                }
                s.push(d);
            }
            toks.push(Tok {
                kind: Kind::Ident,
                text: s,
                line,
                interp: false,
            });
        } else if c.is_alphabetic() || c == '_' || c == '$' {
            let mut s = String::new();
            while let Some(d) = at(i).filter(|d| d.is_alphanumeric() || *d == '_' || *d == '$') {
                s.push(d);
                i += 1;
            }
            toks.push(Tok {
                kind: Kind::Ident,
                text: s,
                line,
                interp: false,
            });
        } else if c.is_ascii_digit() {
            let mut s = String::new();
            while let Some(d) =
                at(i).filter(|d| d.is_ascii_alphanumeric() || *d == '_' || *d == '.')
            {
                s.push(d);
                i += 1;
            }
            toks.push(Tok {
                kind: Kind::Num,
                text: s,
                line,
                interp: false,
            });
        } else {
            toks.push(Tok {
                kind: Kind::Punct,
                text: c.to_string(),
                line,
                interp: false,
            });
            i += 1;
        }
    }
    toks
}

/// The character that `\u002d` at `at` is, and where it ends. Groovy takes more
/// than one `u`, and up to three octal digits (`\55`) too.
fn unicode_escape(cs: &[char], at: usize, kotlin: bool) -> Option<(char, usize)> {
    let digits = |from: usize, most: usize, radix: u32| {
        let of = cs.get(from..).unwrap_or_default().iter().take(most);
        let all: Vec<u32> = of.map_while(|c| c.to_digit(radix)).collect();
        let value = all.iter().fold(0, |sum, digit| sum * radix + digit);
        (value, all.len())
    };
    let hex = |at: usize| {
        let us = cs.get(at + 1..)?.iter().take_while(|c| **c == 'u').count();
        let from = at + 1 + us;
        let is_one = cs.get(at) == Some(&'\\') && (us == 1 || (us > 1 && !kotlin));
        let (value, count) = digits(from, 4, 16);
        (is_one && count == 4).then_some((value, from + 4))
    };
    if let Some((high, end)) = hex(at) {
        // Two of them can be one character.
        let low = hex(end).filter(|(low, _)| (0xdc00..0xe000).contains(low));
        if let Some((low, end)) = low.filter(|_| (0xd800..0xdc00).contains(&high)) {
            let one = 0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00);
            return Some((char::from_u32(one)?, end));
        }
        return Some((
            char::from_u32(high).unwrap_or(char::REPLACEMENT_CHARACTER),
            end,
        ));
    }
    let most = match cs.get(at + 1)? {
        '0'..='3' => 3,
        '4'..='7' => 2,
        _ => return None,
    };
    let (value, count) = digits(at + 1, most, 8);
    (!kotlin).then_some((char::from_u32(value)?, at + 1 + count))
}

/// For each bracket token, the index of its partner (or [`NO_MATCH`]).
pub(crate) fn matching(toks: &[Tok]) -> Vec<usize> {
    let mut m = vec![NO_MATCH; toks.len()];
    let mut stack: Vec<(char, usize)> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if t.kind != Kind::Punct {
            continue;
        }
        let c = t.text.chars().next().unwrap_or(' ');
        let open = match c {
            '(' | '[' | '{' => {
                stack.push((c, i));
                continue;
            }
            ')' => '(',
            ']' => '[',
            '}' => '{',
            _ => continue,
        };
        if let Some(&(o, j)) = stack.last() {
            if o == open {
                stack.pop();
                if let Some(x) = m.get_mut(j) {
                    *x = i;
                }
                if let Some(x) = m.get_mut(i) {
                    *x = j;
                }
            }
        }
    }
    m
}

pub(super) fn text_of(toks: &[Tok]) -> String {
    let mut s = String::new();
    for t in toks {
        match t.kind {
            Kind::Str => {
                s.push('"');
                s.push_str(&t.text);
                s.push('"');
            }
            _ => s.push_str(&t.text),
        }
        if s.len() > 120 {
            s.push('…');
            break;
        }
    }
    s
}

/// Split on top-level commas.
pub(crate) fn split_commas(toks: &[Tok]) -> Vec<Vec<Tok>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut depth = 0usize;
    for t in toks {
        if t.is_open() {
            depth += 1;
        } else if t.is_p(')') || t.is_p(']') || t.is_p('}') {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && t.is_p(',') {
            out.push(std::mem::take(&mut cur));
            continue;
        }
        cur.push(t.clone());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// End (exclusive) of the logical line starting at `start`: brackets are
/// skipped whole; the line ends at a newline not preceded by a continuation
/// token, or at `;` / `}` / (when `stop_at_brace`) `{` at depth 0.
pub(super) fn logical_end(toks: &[Tok], m: &[usize], start: usize, stop_at_brace: bool) -> usize {
    let mut k = start;
    // `if (x) a else b`: `a` ends before `else`, and all of it does not.
    let mut ifs = 0usize;
    while let Some(t) = toks.get(k) {
        if k > start && (t.is_p(';') || t.is_p('}') || (stop_at_brace && t.is_p('{'))) {
            return k;
        }
        if t.is_id("if") {
            ifs += 1;
        } else if t.is_id("else") && k > start {
            match ifs.checked_sub(1) {
                Some(left) => ifs = left,
                None => return k,
            }
        }
        let mut last = k;
        if t.is_open() {
            match m.get(k).copied() {
                Some(c) if c != NO_MATCH && c > k => last = c,
                _ => return toks.len(),
            }
        }
        let Some(lt) = toks.get(last) else {
            return toks.len();
        };
        let Some(next) = toks.get(last + 1) else {
            return toks.len();
        };
        let cont = [',', '.', '=', '+', '?', ':', '-', '*', '&', '|']
            .iter()
            .any(|&c| lt.is_p(c))
            || next.is_p('.')
            || next.is_p('?');
        if next.line > lt.line && !cont {
            return last + 1;
        }
        k = last + 1;
    }
    toks.len()
}

/// Arguments of a call whose callee is at `i`: `callee(...)` or Groovy's
/// command form `callee a, b` on the same line. Returns the argument
/// expressions and the end index.
pub(crate) fn call_args(toks: &[Tok], m: &[usize], i: usize) -> Option<(Vec<Vec<Tok>>, usize)> {
    let callee = toks.get(i)?;
    let next = toks.get(i + 1)?;
    if next.is_p('(') {
        let close = *m.get(i + 1)?;
        if close == NO_MATCH || close <= i + 1 {
            return None;
        }
        let inner = toks.get(i + 2..close)?;
        return Some((split_commas(inner), close + 1));
    }
    if next.line != callee.line || !matches!(next.kind, Kind::Str | Kind::Ident | Kind::Num) {
        return None;
    }
    let end = logical_end(toks, m, i + 1, true);
    let inner = toks.get(i + 1..end)?;
    Some((split_commas(inner), end))
}

// ---------------------------------------------------------------- scan

/// A value assigned in a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Val {
    /// A string literal (templates expand when `interp`).
    Lit { text: String, interp: bool },
    /// An identifier chain such as `versions.okio`.
    Ref(String),
    /// Anything else, kept as text for the diagnostic.
    Computed(String),
}

pub(super) fn val_of(toks: &[Tok]) -> Val {
    match toks {
        [t] if t.kind == Kind::Str => Val::Lit {
            text: t.text.clone(),
            interp: t.interp,
        },
        _ if !toks.is_empty()
            && toks.iter().enumerate().all(|(k, t)| {
                if k % 2 == 0 {
                    t.kind == Kind::Ident
                } else {
                    t.is_p('.')
                }
            })
            && toks.len() % 2 == 1 =>
        {
            Val::Ref(toks.iter().map(|t| t.text.as_str()).collect())
        }
        _ => Val::Computed(text_of(toks)),
    }
}

#[derive(Debug, Clone)]
struct RawGradleDep {
    config: String,
    /// The arguments, and last the closure that follows the call, if any.
    args: Vec<Vec<Tok>>,
    line: u32,
    buildscript: bool,
    test_set: bool,
    /// Whether a condition decides if it is declared.
    sometimes: bool,
    /// The source set or the like whose `dependencies` it is in.
    place: Option<String>,
    /// Declared inside `allprojects {}` / `subprojects {}` /
    /// `configure(<subprojects|allprojects>...) {}`.
    spread: Option<Spread>,
    /// What the project whose script it is has to meet: `if (name == "x") {`.
    given: Vec<Pred>,
    /// The names in it are those of the project whose script it is, though it is
    /// declared for another one: `subprojects.each { p -> p.dependencies {`.
    of_the_script: bool,
}

/// What a `resolutionStrategy` says.
#[derive(Debug, Clone)]
struct Strategy {
    rule: StrategyRule,
    line: u32,
    buildscript: bool,
    /// The configuration it is for; `None`: all of them.
    only: Option<String>,
    /// It is for what is declared for that one, which those have too that
    /// extend it.
    declared: bool,
    /// It is only for the configurations that are made after the plugins'.
    later: bool,
    /// Whether it is for some configurations that are not known, or under a
    /// condition.
    sometimes: bool,
    /// It runs after the rest of the script.
    late: bool,
    spread: Option<Spread>,
    /// The projects of the block that it is in, where it is for another one.
    run_for: Option<Spread>,
    /// What the project whose script it is has to meet.
    given: Vec<Pred>,
}

#[derive(Debug, Clone)]
enum StrategyRule {
    /// The arguments of `force(...)`.
    Force(Vec<Vec<Tok>>),
    /// What the closure of `eachDependency` and the like does, all of it read.
    Steps(Vec<Step>),
    /// Rules that are not followed, which can replace the version of these
    /// packages; `None`: of anything.
    Free(Option<Vec<Package>>),
}

impl Strategy {
    /// More than is read: anything can hold.
    const UNREAD: &'static [Strategy] = &[Strategy::free(false), Strategy::free(true)];

    const fn free(buildscript: bool) -> Strategy {
        Strategy {
            rule: StrategyRule::Free(None),
            line: 0,
            buildscript,
            only: None,
            declared: false,
            later: false,
            sometimes: true,
            late: false,
            spread: None,
            run_for: None,
            given: Vec::new(),
        }
    }
}

/// `apply from: "x.gradle"`.
#[derive(Debug, Clone)]
struct ApplyFrom {
    /// What says where the script is.
    from: Vec<Tok>,
    /// With `to:` its path counts from the project that applies it, and else
    /// from the one that gets it.
    to: bool,
    sometimes: bool,
    spread: Option<Spread>,
}

/// A plugin that is applied.
#[derive(Debug, Clone)]
struct Plugged {
    by: PluginName,
    sometimes: bool,
    spread: Option<Spread>,
}

#[derive(Debug, Clone)]
enum PluginName {
    Id(String),
    /// `libs.plugins.x`, by the parts of it.
    Alias(Vec<String>),
    /// It cannot be read.
    Unread,
}

/// Most constraints, strategies and applied scripts that are read for the
/// projects of a snapshot in all.
const MAX_BESIDE: usize = 200_000;

/// Rules of a `resolutionStrategy` that can put any version in the place of
/// another, or refuse it.
const FREE_RULES: &[&str] = &[
    "dependencySubstitution",
    "componentSelection",
    "forcedModules",
    "setForcedModules",
    "failOnVersionConflict",
    "capabilitiesResolution",
];

/// Calls on a configuration that say something of its versions, and are not
/// followed: `api.withDependencies {`, `api.dependencyConstraints.add(...)`.
const ON_A_CONFIGURATION: &[&str] = &[
    "withDependencies",
    "defaultDependencies",
    "dependencyConstraints",
];

#[derive(Debug, Clone)]
struct PluginUse {
    id: Option<String>,
    /// `alias(libs.plugins.x)` accessor tokens.
    alias: Option<Vec<Tok>>,
    version: Option<Val>,
    line: u32,
}

/// What one script says, before cross-file resolution.
#[derive(Debug, Clone, Default)]
struct Facts {
    /// The targets that `kotlin {` has for certain: `jvm()`.
    targets: BTreeSet<String>,
    deps: Vec<RawGradleDep>,
    /// The entries of `constraints {}`.
    constraints: Vec<RawGradleDep>,
    strategies: Vec<Strategy>,
    /// Where in `deps`, `constraints` and `strategies` those are that a block
    /// for other projects has.
    for_others: [Vec<usize>; 3],
    /// Those are for projects that are not known, so whichever project gets
    /// the script they say the same.
    for_any: bool,
    plugins: Vec<PluginUse>,
    applied: Vec<String>,
    apply_from: Vec<ApplyFrom>,
    plugged: Vec<Plugged>,
    /// Where the plugin `io.spring.dependency-management` is used.
    managed: Vec<Option<Spread>>,
    vars: Vars,
    extends: Extends,
    /// What the script calls a group, that of a task among it.
    groups: Vec<Val>,
    group: Option<(Val, u32)>,
    version: Option<(Val, u32)>,
    all_group: Option<(Val, u32)>,
    all_version: Option<(Val, u32)>,
    pub_group: Option<(Val, u32)>,
    pub_artifact: Option<(Val, u32)>,
    pub_version: Option<(Val, u32)>,
    /// `coordinates(g, a, v)` were all literals.
    pub_exact: bool,
    archives_name: Option<(Val, u32)>,
    /// A `publishing {}` / `mavenPublishing {}` block.
    publishing_block: bool,
    /// Plugins applied inside `allprojects {}` / `subprojects {}` /
    /// `configure(...) {}`.
    all_applied: Vec<String>,
    /// A publishing block inside `allprojects {}` / `subprojects {}`.
    all_publishing: bool,
    /// A publishing block outside any `if` / `else` / `when` branch.
    uncond_publishing_block: bool,
    /// The condition of a publishing block inside a branch.
    cond_publishing: Option<String>,
    /// Plugins applied inside an `if` / `else` / `when` branch, with the
    /// branch condition as written.
    cond_applied: Vec<(String, String)>,
    /// Every `all_applied` plugin with the exclusions of its
    /// `configure(subprojects.filter { ... })` predicate (empty: none).
    all_applied_filters: Vec<(String, Vec<Excl>)>,
    // Settings only.
    root_name: Option<Val>,
    /// Line of the `rootProject.name = ...` assignment.
    root_name_line: Option<u32>,
    includes: Vec<(String, u32)>,
    include_builds: Vec<String>,
    /// Some build is included by a path that is not read.
    include_unread: bool,
    /// Settings only: the projects.
    layout: Layout,
    /// The word for an enforced platform is in it, and whether that is the
    /// argument of a declaration each time.
    enforces: bool,
    enforces_by_name: bool,
    /// `project(path).name = "x"`: (path, name, line).
    renames: Vec<(String, String, u32)>,
    helpers: Vec<(String, u32, usize)>,
    /// Boolean parameters (with defaults) of each include helper.
    helper_params: HashMap<String, Vec<(String, bool)>>,
    /// `helper("name", flag = true)` calls: project path, every boolean
    /// parameter's value (default unless passed), line.
    helper_calls: Vec<HelperCall>,
    /// `(line, message)` for constructs that need evaluation.
    notes: Vec<(u32, String)>,
}

#[derive(Debug, Clone)]
struct Block {
    name: String,
    /// `commonMain` in `commonMain.dependencies {`, or a `named("x")` /
    /// `val x by getting` label.
    label: Option<String>,
    pd: usize,
    test_set: bool,
    /// The parenthesized head of an `if (...)` / `configure(...)` block
    /// (capped), for conditional and filtered applications.
    head: Vec<Tok>,
    /// `dependencies` of a project that is named before it.
    of_a_project: bool,
}

/// Most head tokens kept per block.
const MAX_HEAD_TOKS: usize = 256;

/// A term of a `configure(subprojects.filter { ... })` predicate that rules
/// projects out. The predicate is a conjunction, so each such term excludes
/// on its own, whatever the other terms say.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Excl {
    /// `it.name != "x"`.
    Name(String),
    /// `it.name != x`, with `x` a constant of build-logic Kotlin.
    NameRef(String),
    /// `!s.contains(it.name)` / `it.name !in s`, with `s` a literal set of
    /// build-logic Kotlin.
    Set(String),
}

/// Plugins that publish a project's artifacts.
const PUBLISH_PLUGINS: &[&str] = &[
    "maven-publish",
    "ivy-publish",
    "com.vanniktech.maven.publish",
    "com.vanniktech.maven.publish.base",
    "com.gradle.plugin-publish",
];

/// A settings include-helper call: project path, the value of each of the
/// helper's Boolean parameters, line.
type HelperCall = (String, Vec<(String, bool)>, u32);

/// What [`Gradle::publishing_signal`] found for one project.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PubSignal {
    /// A publishing path reaches the project.
    publish: bool,
    /// The project is an application.
    app: bool,
    /// Why no path reaches it, when that is known (a filter or a condition
    /// settled false).
    reason: Option<String>,
}

/// The branch condition under which script facts `f` apply plugin `id`,
/// when every application of it is inside a branch.
fn own_cond(f: &Facts, id: &str) -> Option<String> {
    let all = f.applied.iter().filter(|a| *a == id).count();
    let conds: Vec<&String> = f
        .cond_applied
        .iter()
        .filter(|(a, _)| a == id)
        .map(|(_, c)| c)
        .collect();
    (all > 0 && conds.len() >= all).then(|| conds[0].clone())
}

/// A project name that names a test, docs, sample or benchmark project:
/// the whole name, or its last `-` / `_` / `.` segment, is one of a fixed
/// list. `-test` alone does not count (`kotlinx-coroutines-test` and
/// `tokio-test` are published test libraries); this is only a tie-breaker
/// for publishing applied under a condition that is not evaluated.
pub(crate) fn looks_unpublished(name: &str) -> bool {
    const WHOLE: &[&str] = &["test", "docs", "doc", "documentation", "site", "website"];
    const LAST: &[&str] = &[
        "tests",
        "docs",
        "documentation",
        "samples",
        "sample",
        "examples",
        "example",
        "demo",
        "demos",
        "benchmarks",
        "benchmark",
        "bench",
        "jmh",
        "e2e",
        "it",
    ];
    let n = name.to_lowercase();
    WHOLE.contains(&n.as_str())
        || n.rsplit(['-', '_', '.'])
            .next()
            .is_some_and(|last| LAST.contains(&last))
}

/// Plugins that make a project an application, not a library.
const APP_PLUGINS: &[&str] = &[
    "application",
    "com.android.application",
    "org.springframework.boot",
];

const TRANSPARENT: &[&str] = &[
    "<anon>",
    "if",
    "else",
    "for",
    "while",
    "when",
    "switch",
    "try",
    "catch",
    "finally",
    "forEach",
    "each",
    "forEachIndexed",
    "configureEach",
    "all",
    "let",
    "run",
    "also",
    "apply",
    "with",
    "afterEvaluate",
    "withId",
    "withPlugin",
    "withType",
];

const NOT_CONFIGS: &[&str] = &[
    "val",
    "var",
    "def",
    "if",
    "else",
    "for",
    "while",
    "when",
    "switch",
    "case",
    "default",
    "break",
    "continue",
    "return",
    "throw",
    "try",
    "constraints",
    "components",
    "modules",
    "attributesSchema",
    "exclude",
    "because",
    "version",
    "println",
    "print",
    "require",
    "check",
    "error",
    "listOf",
    "setOf",
    "mapOf",
    "arrayOf",
    "dependencies",
    "configurations",
    "apply",
    "fun",
    "import",
    "logger",
];

fn is_transparent(name: &str) -> bool {
    TRANSPARENT.contains(&name)
}

/// Blocks whose receiver is an element of a container (a task, a source
/// set, a configuration), not the project, although they are transparent
/// for dependency scoping: a `group` / `version` written inside one is the
/// element's (a task group such as `"Verification"`), never the project's
/// coordinate.
const ELEMENT_SCOPES: &[&str] = &[
    "configureEach",
    "withType",
    "all",
    "each",
    "forEach",
    "forEachIndexed",
    "matching",
];

/// Whether a `group = ...` / `version = ...` statement inside `blocks`
/// assigns the coordinate of a project: no enclosing block configures a
/// container element, and every enclosing `configure(...)` names projects
/// (`configure(subprojects.filter { ... })`, `configure(javaProjects)`), not
/// a task (`configure(checkstyleMain)`).
fn coord_scope_ok(blocks: &[Block]) -> bool {
    blocks.iter().all(|b| {
        if ELEMENT_SCOPES.contains(&b.name.as_str()) {
            return false;
        }
        if b.name == "configure" {
            return b
                .head
                .iter()
                .any(|t| t.kind == Kind::Ident && t.text.to_ascii_lowercase().contains("project"));
        }
        true
    })
}

/// The condition of the innermost enclosing `if` / `else` / `when` branch,
/// as written (`else` for an else branch).
fn branch_cond(blocks: &[Block]) -> Option<String> {
    blocks
        .iter()
        .rev()
        .find(|b| matches!(b.name.as_str(), "if" | "else" | "when"))
        .map(|b| {
            if b.name == "else" {
                "else".to_string()
            } else {
                text_of(&b.head)
            }
        })
}

/// The exclusions of a `configure(<x>.filter { <predicate> })` head. Only
/// a top-level conjunction is read; any `||` makes the filter opaque (no
/// exclusions).
fn filter_exclusions(head: &[Tok]) -> Vec<Excl> {
    let Some(f) = head
        .windows(2)
        .position(|w| w[0].is_id("filter") && w[1].is_p('{'))
    else {
        return Vec::new();
    };
    let body = &head[f + 2..];
    let mut depth = 0usize;
    let mut end = body.len();
    for (k, t) in body.iter().enumerate() {
        if t.is_p('{') || t.is_p('(') || t.is_p('[') {
            depth += 1;
        } else if t.is_p(')') || t.is_p(']') {
            depth = depth.saturating_sub(1);
        } else if t.is_p('}') {
            if depth == 0 {
                end = k;
                break;
            }
            depth -= 1;
        }
    }
    let body = &body[..end];
    if body.windows(2).any(|w| w[0].is_p('|') && w[1].is_p('|')) {
        return Vec::new();
    }
    let is_name =
        |t: &[Tok]| matches!(t, [a, d, n] if a.is_id("it") && d.is_p('.') && n.is_id("name"));
    let mut out = Vec::new();
    for term in body.split(|t| t.is_p('&')).filter(|t| !t.is_empty()) {
        match term {
            // !s.contains(it.name)
            [bang, s, d, c, o, rest @ .., cl]
                if bang.is_p('!')
                    && s.kind == Kind::Ident
                    && d.is_p('.')
                    && c.is_id("contains")
                    && o.is_p('(')
                    && cl.is_p(')')
                    && is_name(rest) =>
            {
                out.push(Excl::Set(s.text.clone()))
            }
            // it.name !in s
            [a, d, n, bang, kw, s]
                if is_name(&[a.clone(), d.clone(), n.clone()])
                    && bang.is_p('!')
                    && kw.is_id("in")
                    && s.kind == Kind::Ident =>
            {
                out.push(Excl::Set(s.text.clone()))
            }
            // it.name != "x" | it.name != x
            [a, d, n, bang, eq, v]
                if is_name(&[a.clone(), d.clone(), n.clone()])
                    && bang.is_p('!')
                    && eq.is_p('=') =>
            {
                if let Some(lit) = plain_str(v) {
                    out.push(Excl::Name(lit));
                } else if v.kind == Kind::Ident {
                    out.push(Excl::NameRef(v.text.clone()));
                }
            }
            _ => {}
        }
    }
    out
}

/// Literal name sets and string constants of a build-logic Kotlin file:
/// `val s = setOf("a", b)` (also `listOf` / `mutableSetOf` /
/// `mutableListOf` / `hashSetOf`) and `[const] val b = "x"`. Elements that
/// are identifiers stay names, resolved against the constants later. The
/// third map holds the constants declared at the top level of the file
/// (outside any `{}`), which build scripts can reference by name.
fn scan_name_sets(src: &str, max_nesting: usize) -> NameSets {
    let toks = lex(src, true, max_nesting);
    let m = matching(&toks);
    let mut sets = HashMap::new();
    let mut consts = HashMap::new();
    let mut top = HashMap::new();
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate() {
        if t.is_p('{') {
            depth += 1;
        } else if t.is_p('}') {
            depth = depth.saturating_sub(1);
        }
        if !t.is_id("val") {
            continue;
        }
        let (Some(n), Some(eq), Some(v)) = (toks.get(i + 1), toks.get(i + 2), toks.get(i + 3))
        else {
            continue;
        };
        if n.kind != Kind::Ident || !eq.is_p('=') {
            continue;
        }
        if let Some(lit) = plain_str(v) {
            // Only a whole-statement literal (`val x = "a" + y` is computed).
            if toks
                .get(i + 4)
                .is_none_or(|t| t.line != v.line || t.is_p(';'))
            {
                if depth == 0 {
                    top.entry(n.text.clone()).or_insert_with(|| lit.clone());
                }
                consts.entry(n.text.clone()).or_insert(lit);
            }
            continue;
        }
        let ctor = matches!(
            v.text.as_str(),
            "setOf" | "listOf" | "mutableSetOf" | "mutableListOf" | "hashSetOf"
        );
        if v.kind != Kind::Ident || !ctor || !toks.get(i + 4).is_some_and(|t| t.is_p('(')) {
            continue;
        }
        let Some(close) = m
            .get(i + 4)
            .copied()
            .filter(|&c| c != NO_MATCH && c > i + 4)
        else {
            continue;
        };
        let elems: Vec<Tok> = toks
            .get(i + 5..close)
            .unwrap_or(&[])
            .iter()
            .filter(|t| !t.is_p(','))
            .cloned()
            .collect();
        // Every element a plain literal or a bare identifier.
        if elems
            .iter()
            .all(|t| plain_str(t).is_some() || t.kind == Kind::Ident)
        {
            sets.entry(n.text.clone()).or_insert(elems);
        }
    }
    (sets, consts, top)
}

/// Name sets, all string constants, top-level string constants.
type NameSets = (
    HashMap<String, Vec<Tok>>,
    HashMap<String, String>,
    HashMap<String, String>,
);

fn block_info(toks: &[Tok], m: &[usize], i: usize, pd: usize, blocks: &[Block]) -> Block {
    let get = |k: Option<usize>| k.and_then(|k| toks.get(k));
    let mut name = "<anon>".to_string();
    let mut label = None;
    let mut head = Vec::new();
    match get(i.checked_sub(1)) {
        Some(p) if p.kind == Kind::Ident => {
            name = p.text.clone();
            if get(i.checked_sub(2)).is_some_and(|t| t.is_p('.')) {
                label = get(i.checked_sub(3))
                    .filter(|t| t.kind == Kind::Ident)
                    .map(|t| t.text.clone());
            } else if get(i.checked_sub(2)).is_some_and(|t| t.is_id("by")) {
                label = get(i.checked_sub(3))
                    .filter(|t| t.kind == Kind::Ident)
                    .map(|t| t.text.clone());
            }
        }
        Some(p) if p.is_p(')') => {
            if let Some(open) = m.get(i - 1).copied().filter(|&o| o != NO_MATCH && o < i) {
                name = "<call>".to_string();
                // Callee before `(`, skipping a generic `<...>` argument list.
                let mut k = open.checked_sub(1);
                if get(k).is_some_and(|t| t.is_p('>')) {
                    let mut depth = 0usize;
                    let stop = open.saturating_sub(32);
                    while let Some(j) = k.filter(|&j| j >= stop) {
                        let Some(t) = toks.get(j) else { break };
                        if t.is_p('>') {
                            depth += 1;
                        } else if t.is_p('<') {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                k = j.checked_sub(1);
                                break;
                            }
                        }
                        k = j.checked_sub(1);
                    }
                }
                if let Some(t) = get(k).filter(|t| t.kind == Kind::Ident) {
                    name = t.text.clone();
                }
                if matches!(name.as_str(), "if" | "configure" | "when" | "project") {
                    head = toks
                        .get(open + 1..i - 1)
                        .unwrap_or(&[])
                        .iter()
                        .take(MAX_HEAD_TOKS)
                        .cloned()
                        .collect();
                }
                label = get(Some(open + 1))
                    .filter(|t| t.kind == Kind::Str)
                    .map(|t| t.text.clone());
                if label.is_none() && get(open.checked_sub(2)).is_some_and(|t| t.is_p('.')) {
                    label = get(open.checked_sub(3))
                        .filter(|t| t.kind == Kind::Ident)
                        .map(|t| t.text.clone());
                }
            }
        }
        _ => {}
    }
    let enclosing = blocks.iter().rev().find(|b| !is_transparent(&b.name));
    let scope_name = label
        .clone()
        .or_else(|| enclosing.map(|b| b.label.clone().unwrap_or_else(|| b.name.clone())))
        .unwrap_or_default();
    let test_set = enclosing.is_some_and(|b| b.test_set)
        || (name == "dependencies" && scope_name.to_lowercase().contains("test"))
        || name.to_lowercase().contains("test")
        || label
            .as_deref()
            .is_some_and(|l| l.to_lowercase().contains("test"));
    Block {
        name,
        label,
        pd,
        test_set,
        head,
        of_a_project: false,
    }
}

pub(super) fn stmt_start(toks: &[Tok], i: usize) -> bool {
    let Some(t) = toks.get(i) else {
        return false;
    };
    let Some(prev) = i.checked_sub(1).and_then(|k| toks.get(k)) else {
        return true;
    };
    if prev.is_p('{') || prev.is_p('}') || prev.is_p(';') {
        return true;
    }
    if prev.line == t.line {
        return false;
    }
    ![
        '.', ',', '=', '+', '-', '*', '/', '(', '[', ':', '?', '&', '|', '!', '<',
    ]
    .iter()
    .any(|&c| prev.is_p(c))
}

struct Scanner<'t> {
    toks: &'t [Tok],
    m: Vec<usize>,
    settings: bool,
    kotlin: bool,
    f: Facts,
    /// What the names of the blocks around a statement stand for.
    reader: Reader<'t>,
    /// For each token, whether a condition decides if it is run.
    sometimes: Vec<bool>,
    /// Where the arguments of the last `apply` end.
    applied_to: usize,
    /// The current statement sits where `group` / `version` do not name
    /// the project's coordinate (see [`coord_scope_ok`]).
    not_coord_scope: bool,
}

impl Scanner<'_> {
    fn tok(&self, k: usize) -> Option<&Tok> {
        self.toks.get(k)
    }

    fn run(mut self, max_nesting: usize) -> Facts {
        let mut blocks: Vec<Block> = Vec::new();
        // The open brackets, and where in them each block starts.
        let mut brackets: Vec<usize> = Vec::new();
        let mut pd = 0usize;
        let mut skip_until = 0usize;
        let mut i = 0usize;
        while let Some(t) = self.toks.get(i) {
            self.reader.come_to(i);
            if t.kind == Kind::Punct {
                if t.is_p('(') || t.is_p('[') {
                    pd += 1;
                    brackets.push(i);
                } else if t.is_p(')') || t.is_p(']') {
                    pd = pd.saturating_sub(1);
                    brackets.pop();
                } else if t.is_p('{') {
                    let mut b = block_info(self.toks, &self.m, i, pd, &blocks);
                    if blocks.len() >= max_nesting.saturating_mul(4) {
                        self.f
                            .notes
                            .push((t.line, "block nesting cap hit; rest skipped".into()));
                        break;
                    }
                    if matches!(b.name.as_str(), "publishing" | "mavenPublishing") {
                        self.f.publishing_block = true;
                        match branch_cond(&blocks) {
                            Some(c) => {
                                self.f.cond_publishing.get_or_insert(c);
                            }
                            None => self.f.uncond_publishing_block = true,
                        }
                        if blocks.iter().any(|x| {
                            matches!(x.name.as_str(), "allprojects" | "subprojects" | "configure")
                        }) {
                            self.f.all_publishing = true;
                        }
                    }
                    let within = blocks.last().map_or(0, |b| b.pd);
                    let bracket = brackets.last().copied().filter(|_| pd > within);
                    b.of_a_project = self.of_a_project(i, &b);
                    self.reader.enter(i, bracket);
                    blocks.push(b);
                } else if t.is_p('}') {
                    if let Some(b) = blocks.pop() {
                        pd = b.pd;
                        brackets.truncate(pd);
                        self.reader.open.pop();
                    }
                }
                i += 1;
                continue;
            }
            let of_kotlin = blocks.last().is_some_and(|b| b.name == "kotlin");
            if of_kotlin
                && t.kind == Kind::Ident
                && stmt_start(self.toks, i)
                && !self.is_sometimes(i)
                && self.tok(i + 1).is_some_and(Tok::is_open)
            {
                self.f.targets.insert(t.text.clone());
            }
            self.strategy(i, &blocks);
            self.handed_on(i);
            self.managed(i);
            self.applied_scripts(i);
            self.on_the_handler(i, &blocks);
            let base_pd = blocks.last().map_or(0, |b| b.pd);
            let starts = stmt_start(self.toks, i)
                || self.after_branch(i, &blocks)
                || (self.settings && self.after_head(i, &blocks));
            // `x && includeBuild(y)`, `x.each(this.&includeBuild)`
            if self.settings && t.is_id("includeBuild") && !(pd == base_pd && starts) {
                self.f.include_unread = true;
            }
            if i >= skip_until && pd == base_pd && starts {
                if let Some(end) = self.statement(i, &blocks) {
                    skip_until = end;
                }
            }
            i += 1;
        }
        if let Some(line) = self.reader.capped.get() {
            const NOTE: &str = "more conditions in one another or in one block than are followed; for which projects what they decide on is counts as not known";
            self.f.notes.push((line, NOTE.into()));
        }
        let f = &self.f;
        let deps = f.deps.iter().chain(&f.constraints).map(|d| &d.spread);
        let mut spreads = (deps.chain(f.strategies.iter().map(|s| &s.spread)))
            .chain(f.apply_from.iter().map(|a| &a.spread))
            .chain(f.plugged.iter().map(|a| &a.spread));
        let for_any = |s: &Option<Spread>| s.as_ref().is_none_or(|s| s.over == Over::Any);
        self.f.for_any = spreads.all(for_any)
            && f.vars.cross.is_empty()
            && f.apply_from.iter().all(|a| a.spread.is_none())
            && f.plugged.iter().all(|a| a.spread.is_none())
            && f.managed.iter().all(Option::is_none);
        let of = |spreads: Vec<bool>| (0..spreads.len()).filter(|k| spreads[*k]).collect();
        self.f.for_others = [
            of(self.f.deps.iter().map(|d| d.spread.is_some()).collect()),
            of(self
                .f
                .constraints
                .iter()
                .map(|d| d.spread.is_some())
                .collect()),
            of(self
                .f
                .strategies
                .iter()
                .map(|d| d.spread.is_some())
                .collect()),
        ];
        self.f
    }

    /// Whether the block `b` at `i` is `p.dependencies {` of a project `p`.
    fn of_a_project(&self, i: usize, b: &Block) -> bool {
        let Some(name) = i.checked_sub(1).filter(|_| b.name == "dependencies") else {
            return false;
        };
        let (start, _) = chain_start(self.toks, &self.m, name);
        start < name
            && matches!(
                self.reader.on(start, name),
                Thing::Project(_) | Thing::Unknown
            )
    }

    /// Whether `i` starts the statement of a branch without a block, as
    /// `if (x) implementation "g:a:1.5"`, or the first one of a closure with
    /// parameters.
    fn after_head(&self, i: usize, blocks: &[Block]) -> bool {
        let of_branch = |k: usize| {
            let callee = self.m.get(k).and_then(|o| self.tok(o.checked_sub(1)?));
            callee.is_some_and(|t| t.is_id("if"))
        };
        let of_case = |k: usize| {
            let arrow = k.checked_sub(1).and_then(|k| self.tok(k));
            let of = |name: &str| blocks.last().is_some_and(|b| b.name == name);
            match self.tok(k) {
                Some(p) if p.is_p('>') => arrow.is_some_and(|t| t.is_p('-')),
                Some(p) if p.is_p(':') => of("switch"),
                _ => false,
            }
        };
        i.checked_sub(1).is_some_and(|k| {
            of_case(k)
                || self
                    .tok(k)
                    .is_some_and(|p| p.is_id("else") || (p.is_p(')') && of_branch(k)))
        })
    }

    /// The same among dependencies.
    fn after_branch(&self, i: usize, blocks: &[Block]) -> bool {
        self.after_head(i, blocks)
            && (blocks.iter().rev().find(|b| !is_transparent(&b.name)))
                .is_some_and(|b| matches!(b.name.as_str(), "dependencies" | "constraints"))
    }

    /// Keep what the token at `i` says of the versions of everything:
    /// `force("g:a:1.5")` and the rules of `eachDependency` and the like.
    fn strategy(&mut self, i: usize, blocks: &[Block]) {
        // `return@eachDependency` is none.
        let label = i > 0 && self.tok(i - 1).is_some_and(|t| t.is_p('@'));
        let Some(t) = self.tok(i).filter(|t| t.kind == Kind::Ident && !label) else {
            return;
        };
        let line = t.line;
        let rules: Vec<StrategyRule> = match t.text.as_str() {
            "force" => match call_args(self.toks, &self.m, i) {
                // Of a list that a function of the script makes nothing is known.
                Some((args, _))
                    if self.reader.is_own("listOf")
                        && args.iter().flatten().any(|t| t.is_id("listOf")) =>
                {
                    vec![StrategyRule::Free(None)]
                }
                Some((args, _)) => vec![StrategyRule::Force(args)],
                // `force *all`, `.each(strategy.&force)`, `::force`
                None if self.is_handed(i) => vec![StrategyRule::Free(None)],
                None => return,
            },
            "eachDependency" => vec![self.steps(i, Of::Requests)],
            "dependencySubstitution" => vec![self.steps(i, Of::Substitutions)],
            "componentSelection" => vec![self.steps(i, Of::Selections)],
            rule if FREE_RULES.contains(&rule) => vec![StrategyRule::Free(None)],
            call if ON_A_CONFIGURATION.contains(&call) => {
                // Else they are only read.
                let is = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
                let dot = i + 1 + usize::from(is(i + 1, '*'));
                let adds = call != "dependencyConstraints"
                    || (is(dot, '.')
                        && (self.tok(dot + 1)).is_some_and(|t| t.text.starts_with("add")))
                    || (is(i + 1, '<') && is(i + 2, '<'))
                    || (is(i + 1, '+') && is(i + 2, '='));
                if let Some((place, which)) = self.reader.of_configurations(i).filter(|_| adds) {
                    self.unread(i, place, which, None);
                }
                return;
            }
            _ => return,
        };
        let Some((place, which)) = self.reader.rule(i) else {
            return;
        };
        let place = self.placed(place, &which);
        let only: Vec<Option<String>> = match &which {
            Which::One(name) => vec![Some(name.clone())],
            Which::Each(names) => names.iter().cloned().map(Some).collect(),
            Which::All | Which::Later | Which::Some => vec![None],
        };
        let known = which != Which::Some;
        let of = |only: &Option<String>| rules.iter().cloned().map(|r| (r, only.clone())).collect();
        for (rule, only) in only.iter().flat_map(|only| -> Vec<_> { of(only) }) {
            self.f.strategies.push(Strategy {
                rule,
                line,
                buildscript: place.buildscript,
                only,
                declared: false,
                later: which == Which::Later,
                sometimes: self.is_sometimes(i) || !known,
                late: (blocks.iter()).any(|b| {
                    b.name.starts_with("after") || OF_THE_BUILD.contains(&b.name.as_str())
                }),
                spread: place.spread.clone(),
                run_for: self.reader.run_for(&place),
                given: self.reader.has_to_meet(&place),
            });
        }
    }

    /// Whether the method named at `i` is called with what is not read, or
    /// handed on itself.
    fn is_handed(&self, i: usize) -> bool {
        let is = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        let line = |k: usize| self.tok(k).map(|t| t.line);
        (is(i + 1, '*') && line(i) == line(i + 1))
            || i.checked_sub(1)
                .is_some_and(|k| is(k, '&') || (is(k, ':') && k > 0 && is(k - 1, ':')))
    }

    /// `place`, but in settings, which have no project of their own: what is
    /// said there without one may be for any. So may what is said in
    /// `buildscript {` of a configuration that a build script has not.
    fn placed(&self, place: Place, which: &Which) -> Place {
        let of_the_script = match which {
            Which::One(name) => name == "classpath",
            Which::Each(names) => names.iter().all(|name| name == "classpath"),
            _ => true,
        };
        if (self.settings && place == Place::own()) || (place.buildscript && !of_the_script) {
            Place::any()
        } else {
            place
        }
    }

    /// Keep for which projects a block or a class of the plugin
    /// `io.spring.dependency-management` at `i` is, which has a rule of its own
    /// for each version.
    fn managed(&mut self, i: usize) {
        let Some(t) = self.tok(i) else {
            return;
        };
        let used = |k: usize| {
            let next = self.tok(k + 1);
            next.is_some_and(|n| n.is_p('{') || n.is_p('.'))
        };
        let block = t.is_id("dependencyManagement") && used(i);
        let class =
            t.is_id("DependencyManagementPlugin") || t.is_id("DependencyManagementExtension");
        if !block && !class {
            return;
        }
        let line = (0..i)
            .rev()
            .map_while(|k| self.tok(k).filter(|o| o.line == t.line));
        let import = line.last().is_some_and(|first| first.is_id("import"));
        if block || (class && !import) {
            let place = self.placed(self.reader.place_at(i), &Which::All);
            self.f.managed.push(place.spread);
        }
    }

    /// Keep that a call at `i` which is not known may say anything of the
    /// configurations that the closure around it is run on or called with.
    fn handed_on(&mut self, i: usize) {
        let Some(t) = self.tok(i).filter(|t| t.kind == Kind::Ident) else {
            return;
        };
        let is = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        // A part of a chain, or a parameter with its type.
        let named = |k: usize| self.tok(k).is_some_and(|t| t.kind == Kind::Ident);
        if (i > 0 && is(i - 1, '.'))
            || is(i + 1, '-')
            || (t.text.starts_with(char::is_uppercase) && named(i + 1))
        {
            return;
        }
        let Some((place, which, of_a_strategy, names)) = self.reader.configured() else {
            return;
        };
        let calls = |k: usize| {
            let next = self.tok(k + 1);
            let with = |n: &Tok| {
                let between = ["in", "instanceof", "as", "is", "to", "by"];
                n.kind != Kind::Punct
                    && Some(n.line) == self.tok(k).map(|t| t.line)
                    && !between.contains(&n.text.as_str())
            };
            is(k + 1, '(')
                || is(k + 1, '{')
                || (!self.kotlin && stmt_start(self.toks, i) && next.is_some_and(with))
        };
        let member = |of_a_strategy: bool, k: usize| {
            let name = self.tok(k).map_or("", |t| t.text.as_str());
            !calls(k) || is_known_member(of_a_strategy, name)
        };
        // `x.resolutionStrategy.y(...)`
        let of_strategy = |k: usize| {
            !self.tok(k).is_some_and(|t| t.is_id("resolutionStrategy"))
                || !is(k + 1, '.')
                || member(true, k + 2)
        };
        let known = if names.contains(&t.text.as_str()) {
            if is(i + 1, '.') {
                member(of_a_strategy, i + 2) && of_strategy(i + 2)
            } else {
                // Handed on, but in `if (it) {` and the like.
                let to = i.checked_sub(1).filter(|k| is(*k, '('));
                let to = to.map_or(i.checked_sub(1), |k| k.checked_sub(1));
                to.and_then(|k| self.tok(k)).is_none_or(|to| {
                    to.kind != Kind::Ident || is_known_member(of_a_strategy, &to.text)
                })
            }
        } else {
            // What a class makes is no call on it, but for what it is given.
            // A rule is one of the strategy around it.
            let own = self.reader.kept.contains(t.text.as_str())
                || t.text.starts_with(char::is_uppercase);
            of_strategy(i) && (own || member(of_a_strategy, i) || member(true, i))
        };
        if known {
            return;
        }
        let only = match &which {
            Which::One(name) => Some(name.clone()),
            _ => None,
        };
        let place = self.placed(place, &which);
        let line = t.line;
        self.f.strategies.push(Strategy {
            only,
            later: which == Which::Later,
            spread: place.spread,
            line,
            ..Strategy::free(place.buildscript)
        });
    }

    /// The rule whose closure follows the name at `i`, or that is called on it.
    fn steps(&self, i: usize, of: Of) -> StrategyRule {
        let is = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        let close = |k: usize| self.m.get(k).copied().filter(|c| *c != NO_MATCH && *c > k);
        let body = if is(i + 1, '{') {
            close(i + 1).map(|end| (i + 2, end))
        } else if is(i + 1, '(') && is(i + 2, '{') {
            let end = close(i + 2);
            end.filter(|end| close(i + 1) == Some(end + 1))
                .map(|end| (i + 3, end))
        } else if is(i + 1, '.') && of != Of::Requests {
            Some((i + 2, logical_end(self.toks, &self.m, i + 2, false)))
        } else {
            None
        };
        let kotlin = self.kotlin;
        self.reader.place_at(i);
        let declared = |name: &str| self.reader.is_declared(name);
        let read = body.and_then(|body| steps(self.toks, &self.m, body, of, kotlin, &declared));
        read.map_or(StrategyRule::Free(None), StrategyRule::Steps)
    }

    /// Rules that are not followed, for the projects of `place` and what is
    /// declared for the configurations `which`. `of`: the packages that they
    /// are for, where that is known.
    fn unread(&mut self, i: usize, place: Place, which: Which, of: Option<Vec<Package>>) {
        let place = self.placed(place, &which);
        let only = match which {
            Which::One(name) => Some(name),
            _ => None,
        };
        self.f.strategies.push(Strategy {
            rule: StrategyRule::Free(of),
            only,
            declared: true,
            spread: place.spread,
            line: self.tok(i).map_or(0, |t| t.line),
            ..Strategy::free(place.buildscript)
        });
    }

    /// `dependencies.add("implementation", "g:a:1.5")` and the like at `i`,
    /// outside of the block of that name.
    fn on_the_handler(&mut self, i: usize, blocks: &[Block]) {
        let is = |k: usize, name: &str| self.tok(k).is_some_and(|t| t.is_id(name));
        if !is(i, "dependencies") {
            return;
        }
        // `dependencies.` and `dependencies*.`
        let starred = self.tok(i + 1).is_some_and(|t| t.is_p('*'));
        let dot = i + 1 + usize::from(starred);
        if !self.tok(dot).is_some_and(|t| t.is_p('.')) {
            return;
        }
        let (start, _) = chain_start(self.toks, &self.m, i);
        if !stmt_start(self.toks, start) && !self.after_head(start, blocks) {
            return;
        }
        let of = if start == i {
            Thing::Project(self.reader.place_at(i))
        } else {
            self.reader.on(start, i)
        };
        let constraints =
            is(dot + 1, "constraints") && self.tok(dot + 2).is_some_and(|t| t.is_p('.'));
        let name = if constraints { dot + 3 } else { dot + 1 };
        let added = ["add", "addAll", "addLater", "addAllLater", "addProvider"];
        let adds = self
            .tok(name)
            .is_some_and(|t| added.contains(&t.text.as_str()));
        let of_one = match &of {
            Thing::Configuration(place, which) => Some((place, which.clone())),
            Thing::Configurations(place) => Some((place, Which::Some)),
            _ => None,
        };
        if let Some((place, which)) = of_one {
            // `configurations.api.dependencies.add(...)`
            if adds {
                let of = call_args(self.toks, &self.m, name).and_then(|(args, _)| added_by(&args));
                self.unread(i, place.clone(), which, of);
            }
            return;
        }
        // Of `create(...)` and the like nothing is declared.
        const OTHERS: &[&str] = &[
            "create",
            "project",
            "platform",
            "enforcedPlatform",
            "testFixtures",
            "components",
            "modules",
            "module",
            "constraints",
            "extensions",
            "ext",
            "extra",
            "version",
            "gradleApi",
            // Of a collection of files, as the `dependencies` of a task, and
            // of any other.
            "from",
            "setFrom",
            "builtBy",
            "set",
            "get",
            "convention",
            "contains",
            "remove",
            "removeAll",
            "all",
            "each",
            "forEach",
            "configureEach",
            "matching",
            "withType",
            "find",
            "findAll",
            "filter",
            "any",
            "every",
            "collect",
            "map",
            "registerTransform",
        ];
        if (self.tok(name)).is_none_or(|t| OTHERS.contains(&t.text.as_str())) {
            return;
        }
        let place = match of {
            Thing::Project(place) => place,
            Thing::Unknown => Place::any(),
            _ => return,
        };
        if self.settings {
            let of = call_args(self.toks, &self.m, name).and_then(|(args, _)| added_by(&args));
            self.unread(i, place, Which::All, of);
            self.told_of(i);
        } else if let Some((dep, _)) = self.dep_statement(name, false, blocks, &place) {
            let into = if constraints {
                &mut self.f.constraints
            } else {
                &mut self.f.deps
            };
            into.extend(dep);
        }
    }

    /// Say that what settings declare for projects is no row of them.
    fn told_of(&mut self, i: usize) {
        const NOTE: &str = "the dependencies that settings declare for projects are not listed";
        let line = self.tok(i).map_or(0, |t| t.line);
        if !self.f.notes.iter().any(|(_, note)| note == NOTE) {
            self.f.notes.push((line, NOTE.to_string()));
        }
    }

    fn is_sometimes(&self, i: usize) -> bool {
        self.sometimes.get(i).copied().unwrap_or(true)
    }

    /// Handle a statement starting at `i`; returns the index to skip to.
    fn statement(&mut self, i: usize, blocks: &[Block]) -> Option<usize> {
        let inner = blocks.iter().rev().find(|b| !is_transparent(&b.name));
        let inner_name = inner.map_or("", |b| b.name.as_str());
        let any = |n: &str| blocks.iter().any(|b| b.name == n);
        if self.settings {
            // `gradle.allprojects { dependencies { ... } }`: not followed.
            if matches!(inner_name, "dependencies" | "constraints") {
                let place = self.reader.dependencies();
                // Not `constraints {` itself.
                let opens = self.tok(i + 1).is_some_and(|t| t.is_p('{'));
                if place.spread.is_some() && !opens {
                    let args = call_args(self.toks, &self.m, i);
                    let of = args.and_then(|(args, _)| added_by(&args));
                    self.unread(i, place, Which::All, of);
                    self.told_of(i);
                }
                return None;
            }
            return self.settings_statement(i, inner_name);
        }
        if inner_name == "plugins" && !any("pluginManagement") {
            return self.plugin_statement(i);
        }
        if inner_name == "dependencies" {
            let place = self.reader.dependencies();
            let test_set = inner.is_some_and(|b| b.test_set);
            let (dep, end) = self.dep_statement(i, test_set, blocks, &place)?;
            self.f.deps.extend(dep);
            return Some(end);
        }
        if inner_name == "constraints"
            && (any("dependencies")
                || inner.is_some_and(|b| b.label.as_deref() == Some("dependencies")))
        {
            let place = self.reader.dependencies();
            let (entry, end) = self.dep_statement(i, false, blocks, &place)?;
            self.f.constraints.extend(entry);
            return Some(end);
        }
        // Strip `project.` qualifiers.
        let mut h = i;
        while self.tok(h).is_some_and(|t| t.is_id("project"))
            && self.tok(h + 1).is_some_and(|t| t.is_p('.'))
        {
            h += 2;
        }
        let head = self.tok(h)?.clone();
        if head.is_id("apply")
            || (head.is_id("plugins")
                && self.tok(h + 1).is_some_and(|t| t.is_p('.'))
                && self.tok(h + 2).is_some_and(|t| t.is_id("apply")))
        {
            let a = if head.is_id("plugins") { h + 2 } else { h };
            let before = self.f.applied.len();
            let end = self.apply_statement(a);
            let added = self.f.applied.get(before..).unwrap_or(&[]).to_vec();
            if let Some(c) = branch_cond(blocks) {
                self.f
                    .cond_applied
                    .extend(added.iter().map(|id| (id.clone(), c.clone())));
            }
            // `configure(subprojects.filter { ... }) {}` applies to all
            // subprojects except those its predicate visibly rules out (a
            // literal name or a literal name set); the rest of the filter
            // is not evaluated.
            if any("allprojects") || any("subprojects") || any("configure") {
                let excl = blocks
                    .iter()
                    .rev()
                    .find(|b| b.name == "configure")
                    .map(|b| filter_exclusions(&b.head))
                    .unwrap_or_default();
                self.f
                    .all_applied_filters
                    .extend(added.iter().map(|id| (id.clone(), excl.clone())));
                self.f.all_applied.extend(added);
            }
            return end;
        }
        let publishing = any("publishing") || any("mavenPublishing") || any("publications");
        let top = inner.is_none() || inner_name == "buildscript";
        let all = matches!(inner_name, "allprojects" | "subprojects" | "configure");
        let ext = inner_name == "ext";
        if !(top || all || ext || publishing || inner_name == "base") {
            return None;
        }
        self.not_coord_scope = !coord_scope_ok(blocks);
        self.assignment(h, top, all, ext, publishing, inner_name == "base")
    }

    fn settings_statement(&mut self, i: usize, inner_name: &str) -> Option<usize> {
        let t = self.tok(i)?.clone();
        if t.is_id("include") {
            let (args, end) = call_args(self.toks, &self.m, i)?;
            for a in args {
                match a.as_slice() {
                    [s] if s.kind == Kind::Str && !s.text.contains('$') => {
                        let p = if s.text.starts_with(':') {
                            s.text.clone()
                        } else {
                            format!(":{}", s.text)
                        };
                        self.f.includes.push((p, s.line));
                    }
                    other => self.f.notes.push((
                        t.line,
                        format!("include({}) needs evaluation", text_of(other)),
                    )),
                }
            }
            return Some(end);
        }
        if t.is_id("includeBuild") {
            let (args, end) = call_args(self.toks, &self.m, i)?;
            if let Some([s]) = args.first().map(Vec::as_slice) {
                if s.kind == Kind::Str && !s.text.contains('$') {
                    self.f.include_builds.push(s.text.clone());
                } else {
                    self.f.include_unread = true;
                }
            } else {
                self.f.include_unread = true;
            }
            return Some(end);
        }
        if t.is_id("rootProject")
            && self.tok(i + 1).is_some_and(|t| t.is_p('.'))
            && self.tok(i + 2).is_some_and(|t| t.is_id("name"))
        {
            let mut k = i + 3;
            if self.tok(k).is_some_and(|t| t.is_p('=')) {
                k += 1;
            }
            let end = logical_end(self.toks, &self.m, k, true);
            self.f.root_name = Some(val_of(self.toks.get(k..end)?));
            self.f.root_name_line = Some(t.line);
            return Some(end);
        }
        if t.is_id("project") && self.tok(i + 1).is_some_and(|t| t.is_p('(')) {
            let close = self
                .m
                .get(i + 1)
                .copied()
                .filter(|&c| c != NO_MATCH && c > i)?;
            let path = self
                .tok(i + 2)
                .filter(|s| s.kind == Kind::Str && close == i + 3)?
                .text
                .clone();
            let prop = self.tok(close + 2)?.clone();
            if !self.tok(close + 1).is_some_and(|t| t.is_p('.'))
                || !self.tok(close + 3).is_some_and(|t| t.is_p('='))
            {
                return None;
            }
            let end = logical_end(self.toks, &self.m, close + 4, true);
            let rhs = self.toks.get(close + 4..end)?;
            let strs: Vec<&Tok> = rhs.iter().filter(|t| t.kind == Kind::Str).collect();
            let path = if path.starts_with(':') {
                path
            } else {
                format!(":{path}")
            };
            match (prop.text.as_str(), strs.as_slice()) {
                ("name", [s]) => self.f.renames.push((path, s.text.clone(), s.line)),
                ("projectDir", [_, ..]) => {}
                (p, _) => self.f.notes.push((
                    t.line,
                    format!("project({path}).{p} = {} needs evaluation", text_of(rhs)),
                )),
            }
            return Some(end);
        }
        if (t.is_id("fun") || t.is_id("def"))
            && self.tok(i + 1).is_some_and(|t| t.kind == Kind::Ident)
            && self.tok(i + 2).is_some_and(|t| t.is_p('('))
        {
            let name = self.tok(i + 1)?.text.clone();
            let close = self
                .m
                .get(i + 2)
                .copied()
                .filter(|&c| c != NO_MATCH && c > i)?;
            // The body is the next `{ ... }`.
            let body_open = (close.saturating_add(1)..self.toks.len().min(close + 8))
                .find(|&k| self.tok(k).is_some_and(|t| t.is_p('{')))?;
            let body_close = self
                .m
                .get(body_open)
                .copied()
                .filter(|&c| c != NO_MATCH && c > body_open)?;
            let includes = self
                .toks
                .get(body_open..body_close.min(self.toks.len()))
                .is_some_and(|b| b.iter().any(|t| t.is_id("include")));
            if includes {
                // `flag: Boolean = false` parameters.
                let params = self.toks.get(i + 3..close).unwrap_or(&[]);
                let flags: Vec<(String, bool)> = params
                    .windows(5)
                    .filter_map(|w| match w {
                        [n, c, ty, eq, v]
                            if n.kind == Kind::Ident
                                && c.is_p(':')
                                && ty.is_id("Boolean")
                                && eq.is_p('=')
                                && (v.is_id("true") || v.is_id("false")) =>
                        {
                            Some((n.text.clone(), v.is_id("true")))
                        }
                        _ => None,
                    })
                    .collect();
                self.f.helper_params.insert(name.clone(), flags);
                self.f.helpers.push((name, t.line, 0));
            }
            return Some(body_close.saturating_add(1));
        }
        if t.kind == Kind::Ident && inner_name.is_empty() {
            if let Some(h) = self.f.helpers.iter_mut().find(|h| h.0 == t.text) {
                h.2 += 1;
                let defaults = self
                    .f
                    .helper_params
                    .get(&t.text)
                    .cloned()
                    .unwrap_or_default();
                if self.tok(i + 1).is_some_and(|n| n.is_p('(')) {
                    let (args, end) = call_args(self.toks, &self.m, i)?;
                    let path = match args.first().map(Vec::as_slice) {
                        Some([s]) if s.kind == Kind::Str && !s.text.contains('$') => {
                            if s.text.starts_with(':') {
                                s.text.clone()
                            } else {
                                format!(":{}", s.text)
                            }
                        }
                        _ => return Some(end),
                    };
                    // Every later argument must be `flag = true|false` for a
                    // known flag; a positional or computed argument makes the
                    // call opaque (no settled flags), never a silent default.
                    let mut flags = defaults;
                    for a in args.iter().skip(1) {
                        let set = match a.as_slice() {
                            [k, eq, v] if eq.is_p('=') && (v.is_id("true") || v.is_id("false")) => {
                                flags
                                    .iter_mut()
                                    .find(|f| f.0 == k.text)
                                    .map(|f| f.1 = v.is_id("true"))
                            }
                            _ => None,
                        };
                        if set.is_none() {
                            return Some(end);
                        }
                    }
                    self.f.helper_calls.push((path, flags, t.line));
                    return Some(end);
                }
            }
        }
        None
    }

    fn plugin_statement(&mut self, i: usize) -> Option<usize> {
        let t = self.tok(i)?.clone();
        let end = logical_end(self.toks, &self.m, i, true);
        let line = self.toks.get(i..end)?;
        let version = line.iter().position(|t| t.is_id("version")).and_then(|v| {
            let rest = line.get(v + 1..)?;
            let rest = if rest.first().is_some_and(|t| t.is_p('(')) {
                let close = rest.iter().position(|t| t.is_p(')'))?;
                rest.get(1..close)?
            } else {
                let stop = rest
                    .iter()
                    .position(|t| t.is_id("apply"))
                    .unwrap_or(rest.len());
                rest.get(..stop)?
            };
            Some(val_of(rest))
        });
        let first_str = line
            .iter()
            .find(|t| t.kind == Kind::Str)
            .map(|t| t.text.clone());
        let mut u = PluginUse {
            id: None,
            alias: None,
            version,
            line: t.line,
        };
        if t.is_id("id") {
            u.id = first_str;
        } else if t.is_id("kotlin") {
            u.id = first_str.map(|s| format!("org.jetbrains.kotlin.{s}"));
        } else if t.is_id("alias") {
            let close = self
                .m
                .get(i + 1)
                .copied()
                .filter(|&c| c != NO_MATCH && c > i)?;
            u.alias = Some(self.toks.get(i + 2..close)?.to_vec());
        } else if t.kind == Kind::Ident {
            // `java`, `java-library`, `maven-publish`: core plugins, or
            // one of the build by a name in backticks.
            self.plugs(PluginName::Id(t.text.clone()), i, &Place::own());
            self.f.applied.push(t.text.clone());
            return Some(end);
        } else {
            return Some(end);
        }
        let by = match (&u.id, &u.alias) {
            (Some(id), _) => PluginName::Id(id.clone()),
            (None, Some(alias)) => PluginName::Alias(ident_chain(alias)),
            _ => PluginName::Unread,
        };
        // `apply false` only names the version for others.
        let applied = !(line.windows(2)).any(|w| w[0].is_id("apply") && w[1].is_id("false"))
            && !(line.windows(3)).any(|w| w[0].is_id("apply") && w[2].is_id("false"));
        if applied {
            self.plugs(by, i, &Place::own());
        }
        if let Some(id) = &u.id {
            self.f.applied.push(id.clone());
        }
        self.f.plugins.push(u);
        Some(end)
    }

    /// What the block of `apply { from("x.gradle"); plugin("y") }` applies.
    fn apply_block(&mut self, i: usize, place: &Place) {
        let Some(end) = self.m.get(i + 1).copied().filter(|c| *c != NO_MATCH) else {
            return;
        };
        let is = |k: usize, name: &str| self.tok(k).is_some_and(|t| t.is_id(name));
        // `to other`
        let to = (i + 2..end).any(|k| is(k, "to") && stmt_start(self.toks, k));
        let other = Place::any();
        let place = if to { &other } else { place };
        let inner = (i + 2..end).filter(|k| is(*k, "from") || is(*k, "plugin"));
        for k in inner.collect::<Vec<_>>() {
            if let Some((args, _)) = call_args(self.toks, &self.m, k) {
                let what = args.into_iter().next().unwrap_or_default();
                if self.tok(k).is_some_and(|t| t.is_id("from")) {
                    self.applies(what, k, place, to);
                } else {
                    self.plugs(plugin_name(&what), k, place);
                }
            }
        }
    }

    fn applies(&mut self, from: Vec<Tok>, i: usize, place: &Place, to: bool) {
        self.f.apply_from.push(ApplyFrom {
            from,
            to,
            sometimes: self.is_sometimes(i),
            spread: place.spread.clone(),
        });
    }

    fn plugs(&mut self, by: PluginName, i: usize, place: &Place) {
        self.f.plugged.push(Plugged {
            by,
            sometimes: self.is_sometimes(i),
            spread: place.spread.clone(),
        });
    }

    /// The scripts and the plugins that the `apply` at `i` applies.
    fn applied_scripts(&mut self, i: usize) {
        if i < self.applied_to || !self.tok(i).is_some_and(|t| t.is_id("apply")) {
            return;
        }
        let Some(place) = self.reader.statement(i) else {
            return;
        };
        if self.tok(i + 1).is_some_and(|t| t.is_p('{')) {
            self.apply_block(i, &place);
            return;
        }
        let (args, end) = call_args(self.toks, &self.m, i).unwrap_or_default();
        self.applied_to = end;
        // `to: project(":x")`
        let to = (i + 1..end).find(|k| {
            let sets = self.tok(k + 1).is_some_and(|t| t.is_p(':') || t.is_p('='));
            sets && self.tok(*k).is_some_and(|t| t.is_id("to"))
        });
        let place = match to {
            Some(k) => {
                let close = |t: &Tok| t.is_p(',') || t.is_p(')');
                let mut last = k + 2;
                while last < end && !self.tok(last).is_some_and(close) {
                    let inner = self.m.get(last).copied();
                    last = inner.filter(|c| *c != NO_MATCH).unwrap_or(last).max(last) + 1;
                }
                self.reader.projects(k + 2, last)
            }
            None => place,
        };
        for arg in args {
            match &arg[..] {
                [key, sep, what @ ..] if sep.is_p(':') || sep.is_p('=') => {
                    if key.is_id("from") {
                        self.applies(what.to_vec(), i, &place, to.is_some());
                    } else if key.is_id("plugin") {
                        self.plugs(plugin_name(what), i, &place);
                    }
                }
                // `plugins.apply("x")`
                what if i > 0 && self.tok(i - 1).is_some_and(|t| t.is_p('.')) => {
                    if let Some(place) = self.reader.of_plugins(i) {
                        self.plugs(plugin_name(what), i, &place);
                    }
                }
                _ => {}
            }
        }
    }

    fn apply_statement(&mut self, i: usize) -> Option<usize> {
        let (args, end) = call_args(self.toks, &self.m, i)?;
        for a in &args {
            match a.as_slice() {
                [s] if s.kind == Kind::Str => self.f.applied.push(s.text.clone()),
                [k, sep, rest @ ..]
                    if k.kind == Kind::Ident && (sep.is_p(':') || sep.is_p('=')) =>
                {
                    let s = rest.iter().find(|t| t.kind == Kind::Str);
                    if let Some(s) = s.filter(|_| k.is_id("plugin")) {
                        self.f.applied.push(s.text.clone());
                    }
                }
                _ => {}
            }
        }
        Some(end)
    }

    fn dep_statement(
        &self,
        i: usize,
        test_set: bool,
        blocks: &[Block],
        whose: &Place,
    ) -> Option<(Option<RawGradleDep>, usize)> {
        let t = self.tok(i)?.clone();
        let (config, args, end) = match t.kind {
            Kind::Ident
                if (t.text == "add" || t.text == "addProvider")
                    && self.tok(i + 1).is_some_and(|n| n.is_p('(')) =>
            {
                let (mut args, end) = call_args(self.toks, &self.m, i)?;
                let first = args.first()?.clone();
                args.remove(0);
                // A literal configuration name maps as usual; a computed one
                // (`add(runtimeOnly.name, ...)`) is kept with scope `other`
                // instead of dropping the dependency.
                match first.as_slice() {
                    [c] if c.kind == Kind::Str && !c.text.contains('$') => {
                        (c.text.clone(), args, end)
                    }
                    _ => (format!("<computed: {}>", text_of(&first)), args, end),
                }
            }
            Kind::Ident if NOT_CONFIGS.contains(&t.text.as_str()) => return None,
            Kind::Ident => {
                let (args, end) = call_args(self.toks, &self.m, i)?;
                (t.text.clone(), args, end)
            }
            Kind::Str if self.tok(i + 1).is_some_and(|n| n.is_p('(')) => {
                let (args, end) = call_args(self.toks, &self.m, i)?;
                (t.text.clone(), args, end)
            }
            _ => return None,
        };
        let dep = (!args.is_empty()).then(|| {
            // The notation's own line: in a call split over lines
            // (`api(\n  variantOf(libs.x) { ... })`) that is where the
            // coordinate is written, not the configuration name.
            let line = args
                .first()
                .and_then(|a| a.first())
                .map_or(t.line, |x| x.line);
            let mut args = args;
            let closure = (self.tok(end).filter(|t| t.is_p('{')))
                .and_then(|_| self.toks.get(end..*self.m.get(end)?));
            args.extend(closure.map(<[Tok]>::to_vec));
            // One of the project itself has no name before it, or that of the
            // project.
            let of = (blocks.iter().rev()).find(|b| b.name == "dependencies");
            let of = of.filter(|b| !b.of_a_project);
            let (names, sure) = self.reader.own_project();
            let names = self.reader.held(names);
            let mut given = self.reader.has_to_meet(whose);
            // They are of each of some others, and not of the one that has it.
            let another = names.spread.is_some() && names.spread != whose.spread;
            if another && sure && args.iter().any(|arg| self.reader.fills_in(arg)) {
                given.push(Pred::Unknown);
            }
            RawGradleDep {
                config,
                args,
                line,
                buildscript: whose.buildscript,
                test_set,
                sometimes: self.is_sometimes(i),
                place: of.and_then(|b| {
                    b.label
                        .clone()
                        .or_else(|| test_set.then(|| "test".to_string()))
                }),
                spread: whose.spread.clone(),
                given,
                of_the_script: names.spread.is_none() && whose.spread.is_some(),
            }
        });
        Some((dep, end))
    }

    /// Where the value ends that starts at `k`. What is in a closure that is
    /// kept counts, so that ends before it.
    fn end_of_value(&self, k: usize) -> usize {
        if self.tok(k).is_some_and(|t| t.is_p('{')) {
            return k;
        }
        logical_end(self.toks, &self.m, k, true)
    }

    fn assignment(
        &mut self,
        h: usize,
        top: bool,
        all: bool,
        ext: bool,
        publishing: bool,
        base: bool,
    ) -> Option<usize> {
        let t = self.tok(h)?.clone();
        let next = self.tok(h + 1)?.clone();
        // `val x = "..."`, `def x = '...'`, `String x = "..."`.
        if (t.is_id("val") || t.is_id("var") || t.is_id("def") || t.is_id("String"))
            && next.kind == Kind::Ident
        {
            let mut k = h + 2;
            if self.tok(k).is_some_and(|t| t.is_p(':')) {
                k += 2; // `: String`
            }
            if self.tok(k).is_some_and(|t| t.is_p('=')) {
                return Some(self.end_of_value(k + 1));
            }
            if self.tok(k).is_some_and(|t| t.is_id("by")) {
                // `val x by extra("...")`
                return Some(self.end_of_value(k + 1));
            }
            return None;
        }
        // `ext.x = ...`, `extra["x"] = ...`, `ext["x"] = ...`, `ext.set("x", ...)`.
        if t.is_id("ext") || t.is_id("extra") || (ext && t.is_id("set")) {
            let k = if next.is_p('.')
                && self
                    .tok(h + 2)
                    .is_some_and(|t| t.kind == Kind::Ident && t.text != "set")
            {
                h + 3
            } else if next.is_p('[')
                && self.tok(h + 2).is_some_and(|t| t.kind == Kind::Str)
                && self.tok(h + 3).is_some_and(|t| t.is_p(']'))
            {
                h + 4
            } else {
                let callee = if t.is_id("set") { h } else { h + 2 };
                if !self.tok(callee).is_some_and(|t| t.is_id("set")) {
                    return None;
                }
                return call_args(self.toks, &self.m, callee).map(|(_, end)| end);
            };
            if self.tok(k).is_some_and(|t| t.is_p('=')) {
                return Some(self.end_of_value(k + 1));
            }
            return None;
        }
        if t.kind != Kind::Ident {
            return None;
        }
        // `base.archivesName = ...`, `archivesName.set(...)`.
        let (name, mut k) = if t.is_id("base")
            && next.is_p('.')
            && self.tok(h + 2).is_some_and(|t| t.is_id("archivesName"))
        {
            ("archivesName".to_string(), h + 3)
        } else {
            (t.text.clone(), h + 1)
        };
        if name == "coordinates" && publishing {
            let (args, end) = call_args(self.toks, &self.m, h)?;
            let vals: Vec<Val> = args.iter().map(|a| val_of(a)).collect();
            let all_lit = vals.iter().all(|v| matches!(v, Val::Lit { .. }));
            let mut it = vals.into_iter();
            self.f.pub_group = it.next().map(|v| (v, t.line));
            self.f.pub_artifact = it.next().map(|v| (v, t.line));
            self.f.pub_version = it.next().map(|v| (v, t.line));
            self.f.pub_exact = all_lit && self.f.pub_artifact.is_some();
            return Some(end);
        }
        let rhs_start = if self.tok(k).is_some_and(|t| t.is_p('=')) {
            k + 1
        } else if self.tok(k).is_some_and(|t| t.is_p('.'))
            && self.tok(k + 1).is_some_and(|t| t.is_id("set"))
            && self.tok(k + 2).is_some_and(|t| t.is_p('('))
        {
            k += 2;
            let close = self.m.get(k).copied().filter(|&c| c != NO_MATCH && c > k)?;
            let v = val_of(self.toks.get(k + 1..close)?);
            self.set_field(&name, v, t.line, top, all, publishing, base);
            return Some(close + 1);
        } else if self
            .tok(k)
            .is_some_and(|n| n.kind == Kind::Str && n.line == t.line)
            && !ext
        {
            k // Groovy `group 'x'`
        } else if ext && self.tok(k).is_some_and(|t| t.is_p('=')) {
            k + 1
        } else {
            return None;
        };
        let end = self.end_of_value(rhs_start);
        let rhs = self.toks.get(rhs_start..end)?.to_vec();
        if !ext {
            self.set_field(&name, val_of(&rhs), t.line, top, all, publishing, base);
        }
        Some(end)
    }

    #[allow(clippy::too_many_arguments)]
    fn set_field(
        &mut self,
        name: &str,
        v: Val,
        line: u32,
        top: bool,
        all: bool,
        publishing: bool,
        base: bool,
    ) {
        // A task's or another element's `group` / `version` (`tasks.withType<T>()
        // .configureEach { group = "Verification" }`, `configure(checkstyleMain)
        // { ... }`) is not the project's coordinate.
        if self.not_coord_scope && matches!(name, "group" | "version") && (top || all) {
            return;
        }
        let f = &mut self.f;
        let slot = match name {
            "group" if top => &mut f.group,
            "version" if top => &mut f.version,
            "group" if all => &mut f.all_group,
            "version" if all => &mut f.all_version,
            "groupId" if publishing => &mut f.pub_group,
            "artifactId" if publishing => &mut f.pub_artifact,
            "version" if publishing => &mut f.pub_version,
            "archivesBaseName" if top => &mut f.archives_name,
            "archivesName" if top || base => &mut f.archives_name,
            _ => return,
        };
        if slot.is_none() {
            *slot = Some((v, line));
        }
    }
}

/// The plugin of `"x"`, `libs.plugins.x` and `libs.plugins.x.get().pluginId`.
fn plugin_name(toks: &[Tok]) -> PluginName {
    if let [id] = toks
        && let Some(id) = plain_str(id)
    {
        return PluginName::Id(id);
    }
    // `JavaPlugin`, `com.x.MyPlugin::class`: a class, whose code is not read.
    let class = |t: &Tok| t.kind == Kind::Ident && t.text.starts_with(char::is_uppercase);
    if toks.iter().any(class) {
        return PluginName::Id(String::new());
    }
    match &ident_chain(toks)[..] {
        [catalog, plugins, rest @ ..] if plugins == "plugins" && !rest.is_empty() => {
            let rest = rest
                .iter()
                .filter(|p| !["get", "asProvider"].contains(&p.as_str()));
            PluginName::Alias(
                [catalog, plugins]
                    .into_iter()
                    .chain(rest)
                    .cloned()
                    .collect(),
            )
        }
        _ => PluginName::Unread,
    }
}

/// Whether a word makes a platform an enforced one.
fn is_enforcing(t: &Tok) -> bool {
    match t.kind {
        Kind::Ident => ["enforcedPlatform", "ENFORCED_PLATFORM"].contains(&t.text.as_str()),
        Kind::Str => t.text == "enforced-platform",
        _ => false,
    }
}

/// Whether an enforced platform is a value, as `def bom = enforcedPlatform(x)`,
/// and no argument of a declaration as `api(enforcedPlatform(x))`.
fn enforces_by_name(toks: &[Tok]) -> bool {
    let named = |k: &usize| toks.get(*k).is_some_and(|t| t.is_id("enforcedPlatform"));
    (0..toks.len()).filter(named).any(|mut k| {
        // `project.dependencies.enforcedPlatform(x)`
        while k > 1 && toks.get(k - 1).is_some_and(|t| t.is_p('.')) {
            k -= 2;
        }
        let before = |back: usize| k.checked_sub(back).and_then(|k| toks.get(k));
        let line = toks.get(k).map(|t| t.line);
        let word = |t: &Tok| t.kind != Kind::Punct && !t.is_id("return") && Some(t.line) == line;
        let direct = before(1).is_some_and(|t| {
            word(t) || t.is_p(',') || (t.is_p('(') && before(2).is_some_and(word))
        });
        !direct
    })
}

/// Each value that a script gives a group: `group = "g"`, `group "g"`,
/// `setGroup("g")`. One of a task that Gradle or a plugin names is left out.
fn groups(toks: &[Tok], m: &[usize]) -> Vec<Val> {
    let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    let mut out: Vec<Val> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        let value = if t.is_id("group") && is(i + 1, '=') && !is(i + 2, '=') {
            toks.get(i + 2..logical_end(toks, m, i + 2, true))
        } else if t.is_id("setGroup") && is(i + 1, '(') {
            let close = m.get(i + 1).copied().filter(|c| *c != NO_MATCH);
            close.and_then(|close| toks.get(i + 2..close))
        } else if t.is_id("group") {
            let next = toks.get(i + 1..i + 2);
            next.filter(|n| n[0].kind == Kind::Str && n[0].line == t.line)
        } else {
            None
        };
        // In brackets it ends at the next argument.
        let value = value.map(|v| {
            let mut depth = 0i32;
            let end = v.iter().position(|t| {
                depth += i32::from(t.is_p('(')) - i32::from(t.is_p(')'));
                depth < 0 || (depth == 0 && t.is_p(','))
            });
            v.get(..end.unwrap_or(v.len())).unwrap_or_default()
        });
        let of_a_task = |v: &[Tok]| v.last().is_some_and(|t| t.text.ends_with("_GROUP"));
        // What starts with another group is looked for with that.
        let of_another = |v: &[Tok]| match v {
            [one] if one.kind == Kind::Str => {
                let starts = [
                    "$group",
                    "${group}",
                    "${project.group}",
                    "${rootProject.group}",
                ];
                one.interp && starts.iter().any(|s| one.text.starts_with(s))
            }
            [one] => one.is_id("group"),
            [first, dot, rest @ ..] => {
                (first.is_id("project") || first.is_id("rootProject"))
                    && dot.is_p('.')
                    && rest.first().is_some_and(|t| t.is_id("group"))
                    && !rest.iter().any(|t| t.is_p('+'))
            }
            _ => false,
        };
        let value = value.filter(|v| !of_another(v));
        if let Some(value) = value.filter(|v| !v.is_empty() && !(v.len() > 1 && of_a_task(v))) {
            let val = val_of(value);
            if !out.contains(&val) {
                out.push(val);
            }
        }
    }
    out
}

fn scan(src: &str, kotlin: bool, kind: ScriptKind, max_nesting: usize) -> Facts {
    let settings = kind == ScriptKind::Settings;
    let toks = lex(src, kotlin, max_nesting);
    let m = matching(&toks);
    let sometimes = conditions(&toks, &m, kotlin);
    let f = Facts {
        vars: vars(&toks, &m, &sometimes, kotlin),
        extends: extends(&toks, &m, &sometimes),
        groups: groups(&toks, &m),
        enforces: toks.iter().any(is_enforcing),
        enforces_by_name: enforces_by_name(&toks),
        layout: if settings {
            layout(&toks, kotlin)
        } else {
            Layout::default()
        },
        ..Facts::default()
    };
    Scanner {
        toks: &toks,
        reader: Reader::new(&toks, &m, kotlin),
        sometimes,
        applied_to: 0,
        m: m.clone(),
        settings,
        kotlin,
        f,
        not_coord_scope: false,
    }
    .run(max_nesting)
}

// ------------------------------------------------- build-logic name rules

/// One branch condition of a name rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NameCond {
    StartsWith(String),
    EndsWith(String),
    Equals(String),
}

/// A literal `when` table over a project's name, read from build-logic
/// Kotlin sources (`val Project.artifactGroup get() = toArtifactGroup(name)`
/// with `fun toArtifactGroup(name: String) = when { name.startsWith("x") ->
/// "g" ... else -> "g" }`). It is matched, never evaluated: any branch that
/// is not a literal condition with a literal result rejects the whole table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NameRule {
    branches: Vec<(Vec<NameCond>, String)>,
    default: Option<String>,
}

impl NameRule {
    pub(crate) fn apply(&self, name: &str) -> Option<String> {
        for (conds, v) in &self.branches {
            let hit = conds.iter().any(|c| match c {
                NameCond::StartsWith(s) => name.starts_with(s.as_str()),
                NameCond::EndsWith(s) => name.ends_with(s.as_str()),
                NameCond::Equals(s) => name == s,
            });
            if hit {
                return Some(v.clone());
            }
        }
        self.default.clone()
    }
}

/// Most branches in one `when` table.
const MAX_RULE_BRANCHES: usize = 64;

/// A plain string literal (no template).
fn plain_str(t: &Tok) -> Option<String> {
    (t.kind == Kind::Str && !(t.interp && t.text.contains('$'))).then(|| t.text.clone())
}

/// Parse `when { <cond> -> "lit" ... }` whose `{` is at `open`, with
/// conditions over `param`.
fn when_table(toks: &[Tok], m: &[usize], open: usize, param: &str) -> Option<NameRule> {
    let close = m
        .get(open)
        .copied()
        .filter(|&c| c != NO_MATCH && c > open)?;
    let body = toks.get(open + 1..close)?;
    let mut rule = NameRule::default();
    let mut k = 0usize;
    while k < body.len() {
        if rule.branches.len() > MAX_RULE_BRANCHES {
            return None;
        }
        // Conditions up to `->`.
        let mut conds = Vec::new();
        let mut is_else = false;
        loop {
            let t = body.get(k)?;
            if t.is_id("else") {
                is_else = true;
                k += 1;
            } else if t.is_id(param) {
                let next = body.get(k + 1)?;
                if next.is_p('=') && body.get(k + 2)?.is_p('=') {
                    conds.push(NameCond::Equals(plain_str(body.get(k + 3)?)?));
                    k += 4;
                } else if next.is_p('.')
                    && body.get(k + 3).is_some_and(|t| t.is_p('('))
                    && body.get(k + 5).is_some_and(|t| t.is_p(')'))
                {
                    let lit = plain_str(body.get(k + 4)?)?;
                    let f = body.get(k + 2)?;
                    conds.push(if f.is_id("startsWith") {
                        NameCond::StartsWith(lit)
                    } else if f.is_id("endsWith") {
                        NameCond::EndsWith(lit)
                    } else {
                        return None;
                    });
                    k += 6;
                } else {
                    return None;
                }
            } else {
                return None;
            }
            let t = body.get(k)?;
            if t.is_p('|') && body.get(k + 1).is_some_and(|t| t.is_p('|')) && !is_else {
                k += 2;
                continue;
            }
            if t.is_p('-') && body.get(k + 1).is_some_and(|t| t.is_p('>')) {
                k += 2;
                break;
            }
            return None;
        }
        let v = plain_str(body.get(k)?)?;
        k += 1;
        if is_else {
            rule.default = Some(v);
        } else {
            rule.branches.push((conds, v));
        }
    }
    (!rule.branches.is_empty()).then_some(rule)
}

/// The `when {` that a definition body starts with: `= when {` or
/// `{ return when {`, at or after `k`. Returns the index of its `{`.
fn when_at(toks: &[Tok], k: usize) -> Option<usize> {
    let mut k = k;
    if toks.get(k)?.is_p('{') && toks.get(k + 1)?.is_id("return") {
        k += 2;
    } else if toks.get(k)?.is_p('=') {
        k += 1;
    } else {
        return None;
    }
    (toks.get(k)?.is_id("when") && toks.get(k + 1)?.is_p('{')).then_some(k + 1)
}

/// Name rules of one build-logic Kotlin file: `Project` extension
/// properties that map the project name through a literal `when` table,
/// directly or through a one-argument function of the same file.
pub(crate) fn scan_name_rules(src: &str, max_nesting: usize) -> HashMap<String, NameRule> {
    let toks = lex(src, true, max_nesting);
    let m = matching(&toks);
    let mut funs: HashMap<String, NameRule> = HashMap::new();
    // property -> Ok(direct rule) | Err(function name)
    let mut props: Vec<(String, Result<NameRule, String>)> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if t.is_id("fun") {
            // fun <f>(<param>: String)[: String] = when { ... }
            let (Some(f), Some(open)) = (toks.get(i + 1), toks.get(i + 2)) else {
                continue;
            };
            if f.kind != Kind::Ident || !open.is_p('(') {
                continue;
            }
            let Some(param) = toks.get(i + 3).filter(|t| t.kind == Kind::Ident) else {
                continue;
            };
            let Some(close) = m.get(i + 2).copied().filter(|&c| c != NO_MATCH && c > i) else {
                continue;
            };
            // Exactly one parameter.
            if toks
                .get(i + 3..close)
                .is_none_or(|a| a.iter().any(|t| t.is_p(',')))
            {
                continue;
            }
            let mut k = close + 1;
            if toks.get(k).is_some_and(|t| t.is_p(':')) {
                k += 2;
            }
            if let Some(w) = when_at(&toks, k) {
                if let Some(r) = when_table(&toks, &m, w, &param.text) {
                    funs.entry(f.text.clone()).or_insert(r);
                }
            }
        } else if t.is_id("val")
            && toks.get(i + 1).is_some_and(|t| t.is_id("Project"))
            && toks.get(i + 2).is_some_and(|t| t.is_p('.'))
        {
            // val Project.<p>[: String] get() = when {...} | <f>(name)
            let Some(p) = toks.get(i + 3).filter(|t| t.kind == Kind::Ident) else {
                continue;
            };
            let mut k = i + 4;
            if toks.get(k).is_some_and(|t| t.is_p(':')) {
                k += 2;
            }
            let getter = toks.get(k).is_some_and(|t| t.is_id("get"))
                && toks.get(k + 1).is_some_and(|t| t.is_p('('))
                && toks.get(k + 2).is_some_and(|t| t.is_p(')'));
            if !getter {
                continue;
            }
            k += 3;
            if let Some(w) = when_at(&toks, k) {
                if let Some(r) = when_table(&toks, &m, w, "name") {
                    props.push((p.text.clone(), Ok(r)));
                }
                continue;
            }
            let call = toks.get(k).is_some_and(|t| t.is_p('='))
                && toks.get(k + 2).is_some_and(|t| t.is_p('('))
                && toks.get(k + 3).is_some_and(|t| t.is_id("name"))
                && toks.get(k + 4).is_some_and(|t| t.is_p(')'));
            if let (true, Some(f)) = (call, toks.get(k + 1).filter(|t| t.kind == Kind::Ident)) {
                props.push((p.text.clone(), Err(f.text.clone())));
            }
        }
    }
    let mut out = HashMap::new();
    for (p, r) in props {
        let rule = match r {
            Ok(r) => Some(r),
            Err(f) => funs.get(&f).cloned(),
        };
        if let Some(r) = rule {
            out.entry(p).or_insert(r);
        }
    }
    out
}

/// A build-logic Kotlin source that may define name rules: under
/// `src/main/kotlin/` inside `buildSrc/`, `build-logic/`,
/// `build-settings-logic/` or a top-level `gradle/` tree.
pub(crate) fn is_build_logic_kotlin(path: &str) -> bool {
    if !path.ends_with(".kt") || !format!("/{path}").contains("/src/main/kotlin/") {
        return false;
    }
    let mut segs = path.split('/');
    segs.next() == Some("gradle")
        || path
            .split('/')
            .any(|s| matches!(s, "buildSrc" | "build-logic" | "build-settings-logic"))
}

/// Identifiers (whole words) of an expression's text.
fn idents_of(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|s| {
            s.chars()
                .next()
                .is_some_and(|c| c.is_alphabetic() || c == '_')
        })
}

// ---------------------------------------------------------------- catalogs

#[derive(Debug, Clone)]
struct Versioned {
    raw: String,
    reason: Option<String>,
}

#[derive(Debug, Clone)]
struct CatLib {
    group: String,
    artifact: String,
    version: Option<Versioned>,
}

#[derive(Debug, Clone)]
struct CatPlugin {
    id: String,
    version: Option<Versioned>,
}

#[derive(Debug, Clone, Default)]
struct Catalog {
    name: String,
    /// Directory the catalog serves (the build root that owns `gradle/`).
    root: String,
    libs: HashMap<String, CatLib>,
    bundles: HashMap<String, Vec<String>>,
    plugins: HashMap<String, CatPlugin>,
    versions: HashMap<String, Versioned>,
}

/// `.`, `-` and `_` are one separator in accessors; case is compared loosely.
pub(crate) fn alias_key(s: &str) -> String {
    s.chars()
        .map(|c| if c == '-' || c == '_' { '.' } else { c })
        .collect::<String>()
        .to_lowercase()
}

/// A rich version as one text: `strictly=1.5;reject=1.6`, or `1.5` where it
/// only says `require`.
fn rich_raw(parts: &[(&str, &str)]) -> String {
    match parts {
        [("require", s)] => s.to_string(),
        _ => parts
            .iter()
            .map(|(k, s)| format!("{k}={s}"))
            .collect::<Vec<_>>()
            .join(";"),
    }
}

/// What `libs.versions.x.get()` gives for a rich version: the one that is
/// required, also where the catalog has it as strict, else the preferred one.
/// As a part of a notation it is a minimum.
fn as_text(raw: &str) -> Option<String> {
    let rich = Rich::read(raw);
    let text = rich.principal().or(rich.prefer.as_deref());
    // One that rejects everything has no version.
    text.filter(|_| rich.reject.as_deref() != Some("+"))
        .map(str::to_string)
}

/// The version of a declaration with what its closure says:
/// `{ version { strictly("1.5"); reject("1.6") } }` and `{ isForce = true }`.
/// A value that is not one literal is kept as `?`, and where a condition
/// decides, the text has each way it can go.
fn with_closure(version: Option<Versioned>, args: &[Vec<Tok>]) -> Option<Versioned> {
    let rules: Vec<Rule> = args
        .iter()
        .filter(|a| a.first().is_some_and(|t| t.is_p('{')))
        .flat_map(|a| closure_rules(a))
        .collect();
    if rules.is_empty() {
        return version;
    }
    let own = version.as_ref().map(|v| v.raw.clone());
    let Some(ways) = ways(own.as_deref(), &rules) else {
        return Some(Versioned {
            raw: "strictly=?".to_string(),
            reason: Some("the version depends on too many conditions".to_string()),
        });
    };
    let raws: Vec<String> = ways.iter().map(Rich::raw).collect();
    let reason = match &ways[..] {
        // What the notation says still counts.
        [one] if own.is_some() && one.principal() == own.as_deref() => {
            version.and_then(|v| v.reason)
        }
        [one] => (one.principal().or(one.prefer.as_deref())).and_then(|v| version_constraint(v).1),
        _ => Some("the version depends on a condition".to_string()),
    };
    // Nothing is said by `isForce = false` alone.
    let raw = raws.join(WAYS);
    (!raw.is_empty()).then_some(Versioned { raw, reason })
}

/// Longest list of rejected versions that is kept as it is written.
const MAX_REJECTED_LEN: usize = 256;

/// What a version of a catalog rejects: `reject = ["1.6", "1.7"]` as
/// `1.6,1.7`, and `rejectAll = true` as `+`, which is every version.
fn rejected(v: &toml::Value) -> Option<String> {
    let all = match v.get("rejectAll") {
        None => false,
        Some(toml::Value::Other(b)) => b != "false",
        Some(_) => true,
    };
    if all {
        return Some("+".to_string());
    }
    match v.get("reject")? {
        toml::Value::Array(list) if list.is_empty() => None,
        toml::Value::Array(list) => {
            let texts: Vec<&str> = list.iter().map(|r| r.as_str().unwrap_or("?")).collect();
            // Every library that refers to the version has a copy of it.
            let long = texts.iter().map(|t| t.len() + 1).sum::<usize>() > MAX_REJECTED_LEN;
            Some(if long { "?".into() } else { texts.join(",") })
        }
        one => Some(one.as_str().unwrap_or("?").to_string()),
    }
}

fn rich_version(v: &toml::Value, versions: &HashMap<String, Versioned>) -> Option<Versioned> {
    match v {
        toml::Value::Str(s) => {
            let (c, reason) = version_constraint(s);
            Some(Versioned { raw: c.raw, reason })
        }
        toml::Value::Table(_) => {
            if let Some(r) = v.get("ref").and_then(toml::Value::as_str) {
                return Some(versions.get(&alias_key(r)).cloned().unwrap_or(Versioned {
                    raw: format!("version.ref={r}"),
                    reason: Some(format!("version.ref {r:?} is not in [versions]")),
                }));
            }
            let rejected = rejected(v);
            let mut parts: Vec<(&str, &str)> = ["strictly", "require", "prefer"]
                .iter()
                .filter_map(|k| Some((*k, v.get(k)?.as_str()?)))
                .collect();
            let principal = parts.first()?.1;
            parts.extend(rejected.as_deref().map(|r| ("reject", r)));
            let raw = rich_raw(&parts);
            let (_, reason) = version_constraint(principal);
            Some(Versioned { raw, reason })
        }
        _ => None,
    }
}

fn parse_catalog(
    f: &SourceFile,
    text: &str,
    input: &ParseInput<'_>,
    out: &mut Out<'_>,
) -> Option<Catalog> {
    let doc = match toml::parse(
        text,
        input.limits.max_nesting,
        input.limits.max_facts_per_file,
    ) {
        Ok(d) => d,
        Err(e) => {
            out.diag(
                at(f, e.line),
                Severity::Warn,
                if e.depth_cap {
                    DiagCode::DepthCap
                } else {
                    DiagCode::ParseError
                },
                e.message,
            );
            return None;
        }
    };
    let b = basename(&f.path);
    let dir = dirname(&f.path);
    let mut cat = Catalog {
        name: b.strip_suffix(".versions.toml").unwrap_or(b).to_string(),
        root: if basename(dir) == "gradle" {
            dirname(dir).to_string()
        } else {
            dir.to_string()
        },
        ..Catalog::default()
    };
    let table = |name: &'static str| {
        doc.iter()
            .filter(move |(h, _)| h == name)
            .flat_map(|(_, e)| e.iter())
    };
    for e in table("versions") {
        if let Some(v) = rich_version(&e.value, &HashMap::new()) {
            cat.versions.insert(alias_key(&e.key.join(".")), v);
        }
    }
    for e in table("libraries") {
        let alias = e.key.join(".");
        let lib = match &e.value {
            toml::Value::Str(s) => {
                let mut parts = s.splitn(3, ':');
                let (g, a) = (parts.next(), parts.next());
                let v = parts.next();
                match (g, a) {
                    (Some(g), Some(a)) => Some(CatLib {
                        group: g.to_string(),
                        artifact: a.to_string(),
                        version: v
                            .and_then(|v| rich_version(&toml::Value::Str(v.into()), &cat.versions)),
                    }),
                    _ => None,
                }
            }
            t @ toml::Value::Table(_) => {
                let ga = match t.get("module").and_then(toml::Value::as_str) {
                    Some(m) => m
                        .split_once(':')
                        .map(|(g, a)| (g.to_string(), a.to_string())),
                    None => t
                        .get("group")
                        .and_then(toml::Value::as_str)
                        .zip(t.get("name").and_then(toml::Value::as_str))
                        .map(|(g, a)| (g.to_string(), a.to_string())),
                };
                ga.map(|(group, artifact)| CatLib {
                    group,
                    artifact,
                    version: t
                        .get("version")
                        .and_then(|v| rich_version(v, &cat.versions)),
                })
            }
            _ => None,
        };
        match lib {
            Some(l) => {
                cat.libs.insert(alias_key(&alias), l);
            }
            None => out.diag(
                at(f, e.line),
                Severity::Warn,
                DiagCode::ParseError,
                format!("catalog library {alias:?} has no group:artifact"),
            ),
        }
    }
    for e in table("bundles") {
        if let toml::Value::Array(items) = &e.value {
            cat.bundles.insert(
                alias_key(&e.key.join(".")),
                items
                    .iter()
                    .filter_map(|i| i.as_str().map(alias_key))
                    .collect(),
            );
        }
    }
    for e in table("plugins") {
        let p = match &e.value {
            toml::Value::Str(s) => {
                let (id, v) = s
                    .split_once(':')
                    .map_or((s.as_str(), None), |(i, v)| (i, Some(v)));
                Some(CatPlugin {
                    id: id.to_string(),
                    version: v
                        .and_then(|v| rich_version(&toml::Value::Str(v.into()), &cat.versions)),
                })
            }
            t @ toml::Value::Table(_) => {
                t.get("id")
                    .and_then(toml::Value::as_str)
                    .map(|id| CatPlugin {
                        id: id.to_string(),
                        version: t
                            .get("version")
                            .and_then(|v| rich_version(v, &cat.versions)),
                    })
            }
            _ => None,
        };
        if let Some(p) = p {
            cat.plugins.insert(alias_key(&e.key.join(".")), p);
        }
    }
    Some(cat)
}

/// `gradle.properties`: `key=value`, `key: value`, `#` / `!` comments,
/// backslash continuations.
pub(crate) fn parse_properties(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut pending = String::new();
    for raw in text.lines() {
        let line = raw.trim_start();
        if pending.is_empty() && (line.starts_with('#') || line.starts_with('!')) {
            continue;
        }
        if let Some(cont) = line.strip_suffix('\\') {
            pending.push_str(cont);
            continue;
        }
        pending.push_str(line);
        let full = std::mem::take(&mut pending);
        if let Some(i) = full.find(['=', ':']) {
            let k = full.get(..i).unwrap_or("").trim();
            let v = full.get(i + 1..).unwrap_or("").trim();
            if !k.is_empty() {
                out.insert(k.to_string(), v.to_string());
            }
        }
    }
    out
}

/// `gradle.properties`: the line each key's (last) logical line starts on,
/// with the same comment and continuation rules as [`parse_properties`].
pub(crate) fn property_lines(text: &str) -> HashMap<String, u32> {
    let mut out = HashMap::new();
    let mut pending = String::new();
    let mut start = 0u32;
    for (i, raw) in text.lines().enumerate() {
        let n = u32::try_from(i + 1).unwrap_or(u32::MAX);
        let line = raw.trim_start();
        if pending.is_empty() && (line.starts_with('#') || line.starts_with('!')) {
            continue;
        }
        if pending.is_empty() {
            start = n;
        }
        if let Some(cont) = line.strip_suffix('\\') {
            pending.push_str(cont);
            continue;
        }
        pending.push_str(line);
        let full = std::mem::take(&mut pending);
        if let Some(i) = full.find(['=', ':']) {
            let k = full.get(..i).unwrap_or("").trim();
            if !k.is_empty() {
                out.insert(k.to_string(), start);
            }
        }
    }
    out
}

// ---------------------------------------------------------------- model

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScriptKind {
    Build,
    Settings,
    Convention,
    ScriptPlugin,
}

pub(crate) fn script_kind(path: &str) -> Option<ScriptKind> {
    let b = basename(path);
    let stem = b
        .strip_suffix(".gradle.kts")
        .or_else(|| b.strip_suffix(".gradle"))?;
    if stem == "settings" {
        return Some(ScriptKind::Settings);
    }
    if stem.ends_with(".settings") {
        return None; // settings plugin: no project, no publication
    }
    let p = format!("/{path}");
    if p.contains("/src/main/kotlin/") || p.contains("/src/main/groovy/") {
        return Some(ScriptKind::Convention);
    }
    if stem == "build" || stem == basename(dirname(path)) {
        return Some(ScriptKind::Build);
    }
    Some(ScriptKind::ScriptPlugin)
}

struct Script<'a> {
    file: &'a SourceFile,
    text: &'a str,
    facts: Facts,
}

struct Project {
    script: usize,
    dir: String,
    root: String,
    /// Where the build is that it belongs to: `buildSrc` and an included build
    /// are builds of their own, also without a settings script.
    build: String,
    path: String,
    /// The path that the build gives it, which has the names that its settings
    /// give projects.
    at: String,
    /// Whether that is certain; else `at` is what its folder looks like.
    known: bool,
    name: String,
    /// The name that Gradle has for it, where that is certain.
    called: Option<String>,
    role: ModuleRole,
    module: Option<ModuleIdx>,
    /// Without a script of its own: others say all that is said of it.
    bare: bool,
    /// Whether it is known where it is. One that is not can be that of any
    /// script whose project is not known.
    placed: bool,
    /// Whether it is only one of the project that its settings may have.
    perhaps: bool,
    /// Its script is that of another project too, which comes before it.
    again: Option<Again>,
    /// Catalog name -> index of the catalog that serves this project.
    catalogs: HashMap<String, usize>,
}

/// Most other builds that a project is read for.
const MAX_BUILDS: usize = 4;

/// A project of settings that are not the nearest ones above its folder.
struct Claim {
    /// The folders of those settings.
    roots: Vec<String>,
    /// The nearest ones have it too.
    shared: bool,
    /// These settings can have it, and its own can be all that there are.
    perhaps: bool,
}

/// The project of a script that is one of another build too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Again {
    /// It is the root project of the build that its own settings make. What
    /// that says of it does not count in the other one.
    Root,
    /// Two builds include it, and the rows of the script are for both.
    Beside,
}

/// A script that has a say in a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Reached {
    script: usize,
    /// The other project it belongs to: only its blocks for others count.
    cross: Option<usize>,
    sometimes: bool,
}

/// The scripts that have a say in a project.
#[derive(Debug, Clone, Default)]
struct Reach {
    scripts: Vec<Reached>,
    /// Some script is not known, and may say anything.
    unread: bool,
}

struct Crosser {
    project: usize,
    /// The scripts that run for it, and whether a condition decides on them.
    scripts: Vec<(usize, bool)>,
    unread: bool,
}

/// Most scripts that are read for one project.
const MAX_REACHED: usize = 64;

/// Most projects around one that are looked at.
const MAX_PARENTS: usize = 32;

/// Most applied scripts and plugins that are looked at for all projects of a
/// snapshot.
const MAX_STEPS: usize = 500_000;

/// What a script sets of a property of one project.
#[derive(Debug, Default)]
struct Set {
    values: Values,
    /// The script sets it for some project.
    found: bool,
    /// It can be read before.
    read_before: bool,
}

/// A variable with several values, how many, and the one that is meant.
type Pick = (String, usize, usize);

#[derive(Default)]
struct Memo {
    /// The script of the project.
    of: Option<(usize, String)>,
    reach: std::rc::Rc<Reach>,
    /// By the script that reads the variable, and its name.
    values: HashMap<(usize, String), std::rc::Rc<Values>>,
}

impl Memo {
    /// Whether it is of `p`. A script can be that of a project in two builds.
    fn is_of(&self, p: &Project) -> bool {
        let of = self.of.as_ref();
        of.is_some_and(|(script, root)| *script == p.script && *root == p.root)
    }
}

/// A version that a build puts in the place of others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pin {
    /// `None`: any; `org.x*`: each that starts so.
    pub group: Option<String>,
    pub name: Option<String>,
    /// `force=1.5`, and `force=?` for one that is not known.
    pub raw: String,
    /// `None`: everywhere but in the build script.
    pub on: Option<Paths>,
    pub sometimes: bool,
    /// By `useVersion`, which replaces what `force` says.
    by_rule: bool,
    /// What a package has to meet beside the group and the name.
    when: Option<std::sync::Arc<Cond>>,
    /// Which closure it is a step of, and which of the rules it is one of that
    /// always hold and are run one after the other. A later step replaces
    /// what an earlier one of the same says.
    closure: usize,
    row: Option<usize>,
    /// The script that says it, and the line.
    pub at: Option<(String, u32)>,
}

/// The projects of the builds that are run together, which take the place of
/// packages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Composed {
    names: HashSet<String>,
    /// Whether the name of one of them is not known.
    unread: bool,
    /// The groups that such a one can have. `None`: any.
    groups: Option<BTreeSet<String>>,
    /// The names of the root projects, with which the groups start that no
    /// script says.
    roots: BTreeSet<String>,
}

impl Composed {
    fn are_any(&self) -> bool {
        !self.names.is_empty() || self.unread
    }

    /// Whether one of them can take the place of a package.
    fn has(&self, group: &str, name: &str) -> bool {
        // `a.b.c` is one of `a.b` too.
        let of_a_group = || {
            let ends = group.match_indices('.').map(|(end, _)| end);
            let mut starts = ends.chain([group.len()]).filter_map(|end| group.get(..end));
            (self.groups.as_ref())
                .is_none_or(|all| starts.any(|of| all.contains(of) || self.roots.contains(of)))
        };
        self.names.contains(name) || (self.unread && of_a_group())
    }
}

/// The pins of one project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Pins {
    pub all: Vec<Pin>,
    /// Those of one package, by its name.
    of_one: HashMap<String, Vec<usize>>,
    /// Those for more than one.
    wide: Vec<usize>,
    /// The packages that a project of another build replaces.
    composed: std::sync::Arc<Composed>,
}

impl Pins {
    fn new(all: Vec<Pin>) -> Pins {
        let mut out = Pins::default();
        for (i, pin) in all.iter().enumerate() {
            match (&pin.group, &pin.name) {
                (Some(group), Some(name)) if !group.ends_with('*') => {
                    let one = maven_coord(group, name).name;
                    out.of_one.entry(one).or_default().push(i);
                }
                _ => out.wide.push(i),
            }
        }
        out.all = all;
        out
    }

    /// How much it is to hold a package against those for more than one.
    fn weight(&self) -> usize {
        let wide = self.wide.iter().filter_map(|i| self.all.get(*i));
        wide.map(|pin| pin.when.as_ref().map_or(1, |when| when.size()))
            .sum()
    }

    /// Whether there is any that is not for the build script alone.
    pub(crate) fn are_any(&self) -> bool {
        let buildscript = Some(Paths::buildscript());
        self.composed.are_any() || self.all.iter().any(|pin| pin.on != buildscript)
    }

    /// Those that count for a package, `group:name`. A rule that always holds
    /// replaces each `force`, and what the rules before it say.
    pub(crate) fn of(&self, package: &str) -> Vec<Cow<'_, Pin>> {
        let (group, name) = package.split_once(':').unwrap_or((package, ""));
        let one = self.of_one.get(package).map_or(&[][..], Vec::as_slice);
        let mut out: Vec<Cow<'_, Pin>> = Vec::new();
        let mut all: Vec<usize> = one.iter().chain(&self.wide).copied().collect();
        all.sort_unstable();
        let all = all.into_iter().filter_map(|i| self.all.get(i));
        for pin in all.filter(|pin| pin.matches(group, name)) {
            let holds = (pin.when.as_ref()).map_or(Holds::Yes, |when| when.holds(group, name));
            if holds == Holds::Yes && pin.by_rule {
                out.retain(|p| {
                    let same = p.closure == pin.closure
                        || (!pin.sometimes && pin.row.is_some() && p.row == pin.row);
                    !(p.by_rule && same)
                });
            }
            out.push(match holds {
                Holds::No => continue,
                Holds::Yes => Cow::Borrowed(pin),
                Holds::Maybe | Holds::ByRequest => Cow::Owned(Pin {
                    sometimes: true,
                    raw: match holds {
                        // Some requests have another version then.
                        Holds::ByRequest => "force=?".to_string(),
                        _ => pin.raw.clone(),
                    },
                    ..pin.clone()
                }),
            });
        }
        if self.composed.has(group, name) {
            out.push(Cow::Owned(Pin::open(None)));
        }
        let always = |p: &Cow<'_, Pin>| p.by_rule && !p.sometimes && p.on.is_none();
        if out.iter().any(always) {
            let buildscript = Some(Paths::buildscript());
            out.retain(|p| p.by_rule || p.is_free() || p.on == buildscript);
        }
        out
    }
}

impl Pin {
    /// Any version of any package may be put there.
    fn open(on: Option<Paths>) -> Pin {
        Pin {
            group: None,
            name: None,
            raw: "force=?".to_string(),
            on,
            sometimes: true,
            by_rule: false,
            when: None,
            closure: usize::MAX,
            row: None,
            at: None,
        }
    }

    fn matches(&self, group: &str, name: &str) -> bool {
        let is = |g: &str| match g.strip_suffix('*') {
            Some(start) => group.starts_with(start),
            None => g == group,
        };
        self.group.as_deref().is_none_or(is) && self.name.as_deref().is_none_or(|n| n == name)
    }

    /// It may be any version.
    fn is_free(&self) -> bool {
        self.raw.ends_with('?')
    }

    fn stated(&self) -> Stated {
        Stated {
            raw: Some(self.raw.clone()),
            on: self.on.clone(),
            sometimes: self.sometimes,
            dependency: false,
        }
    }
}

/// All that a build says of the versions of one project's packages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Said {
    /// The path of the project in its build, where that is certain.
    pub at: Option<String>,
    /// The folder of the settings that have it.
    pub root: Option<String>,
    /// By `group:artifact`.
    pub stated: BTreeMap<String, Vec<Stated>>,
    pub pins: Pins,
    pub configurations: Configurations,
    /// Variables that another script of the project gives a value to.
    pub elsewhere: BTreeSet<String>,
    /// Those that the project has from the root project.
    pub inherited: std::sync::Arc<BTreeSet<String>>,
}

/// Most sets of classpaths of a project that are told apart where any version
/// may be put there.
const MAX_STATED_OPEN: usize = 64;

/// Most projects without a script of their own.
const MAX_BARE: usize = 2048;

/// The name of a project that only blocks for others tell of.
const SOME: &str = "?";

/// Stands in for the snapshot's own folder at the start of a path.
const SNAPSHOT: char = '\u{E001}';

struct Gradle<'a> {
    limits: &'a crate::parser::Limits,
    scripts: Vec<Script<'a>>,
    settings: BTreeMap<String, usize>,
    conventions: HashMap<String, usize>,
    /// Every script but those of settings, by its path.
    by_file: HashMap<String, usize>,
    /// Build root -> the projects whose scripts configure others, with those
    /// scripts.
    crossers: HashMap<String, Vec<Crosser>>,
    /// For each project the scripts that run for it, leaving out what blocks of
    /// others apply.
    contexts: Vec<Vec<(usize, bool)>>,
    /// Build root -> properties that some script sets on the root project.
    of_root: HashMap<String, HashMap<String, Values>>,
    /// The script whose statements are read, when it is not the project's own.
    at: std::cell::Cell<Option<usize>>,
    /// Whether `rootDir` and the like stand for a path in the snapshot.
    in_path: std::cell::Cell<bool>,
    /// How many more applied scripts and plugins are looked at.
    steps: std::cell::Cell<usize>,
    /// Whether some script has an enforced platform, and for each project
    /// whether what depends on it gets one from it.
    enforces: bool,
    enforces_by_name: bool,
    passes: Vec<bool>,
    /// Whether version 1 of Spring Boot is used.
    old_boot: std::cell::OnceCell<bool>,
    /// Build -> the projects of the builds that are run with it, which take the
    /// place of the packages of their names.
    composed: HashMap<String, std::sync::Arc<Composed>>,
    /// Which of its values each variable has, while the ways are followed.
    picks: std::cell::RefCell<Option<Vec<Pick>>>,
    /// What was last found out of one project, and of a root project.
    memo: [std::cell::RefCell<Memo>; 2],
    props: HashMap<String, HashMap<String, String>>,
    /// Dir -> its `gradle.properties` and the line of each key.
    prop_lines: HashMap<String, (&'a SourceFile, HashMap<String, u32>)>,
    catalogs: Vec<Catalog>,
    projects: Vec<Project>,
    /// Scripts that are of no known kind, as those for settings, by their paths.
    loose: HashMap<String, &'a str>,
    /// By the root and the name of projects: their folder, or `None` where
    /// several have the name.
    leaves: HashMap<String, HashMap<String, Option<String>>>,
    /// By the settings: the lines that have texts in quotes.
    quoted: std::cell::RefCell<HashMap<&'a str, HashMap<&'a str, Option<u32>>>>,
    /// Build root -> what its settings say of the projects.
    layouts: BTreeMap<String, Projects>,
    /// The folders of projects that other settings have than the nearest ones.
    claims: BTreeMap<String, Claim>,
    /// Some plugin of settings gives projects names or folders.
    settings_unread: bool,
    /// (build root, path) -> a project without a script.
    bare_at: HashMap<(String, String), usize>,
    /// Accessor -> those of all builds.
    bare_accessors: HashMap<String, Vec<usize>>,
    included: Vec<String>,
    /// Build-logic `Project` extension properties with a literal name table.
    name_rules: HashMap<String, NameRule>,
    /// Build-logic literal name sets (`val unpublished = setOf(...)`).
    name_sets: HashMap<String, Vec<Tok>>,
    /// Build-logic string constants (`val testUtilsModule = "test-utils"`).
    consts: HashMap<String, String>,
    /// Top-level build-logic string constants, visible to build scripts as
    /// plain names (`None`: declared with conflicting values).
    top_consts: HashMap<String, Option<String>>,
    /// Remaining expansion steps for the value being resolved.
    budget: std::cell::Cell<usize>,
    /// The budget or length cap stopped the value being resolved.
    cap_hit: std::cell::Cell<bool>,
    /// Project dir -> project.
    root_of: HashMap<String, usize>,
    /// (build root, project path) -> project.
    by_path: HashMap<(String, String), usize>,
    /// (build root, name or dir basename) -> projects.
    by_name: HashMap<(String, String), Vec<usize>>,
    /// (build root, loose accessor) -> projects.
    by_accessor: HashMap<(String, String), Vec<usize>>,
    /// (build root, loose leaf name) -> projects.
    by_leaf: HashMap<(String, String), Vec<usize>>,
}

/// `dir` equals `anc` or lies under it.
fn under(dir: &str, anc: &str) -> bool {
    anc.is_empty() || dir == anc || dir.strip_prefix(anc).is_some_and(|r| r.starts_with('/'))
}

/// Where in the pins the last one of a script for a package is: by the script,
/// the package, the configuration, and whether it is a rule.
type Last<'a> = HashMap<(usize, String, Option<&'a str>, bool), usize>;

/// Add `pin` of the strategy `s`, in the place of one that it replaces.
fn replace_last<'a>(
    out: &mut Vec<Pin>,
    last: &mut Last<'a>,
    script: usize,
    s: &'a Strategy,
    pin: Pin,
) {
    if let (Some(group), Some(name), false, false) = (
        &pin.group,
        &pin.name,
        pin.sometimes || s.late,
        pin.is_free() || s.buildscript,
    ) {
        let key = (
            script,
            format!("{group}:{name}"),
            s.only.as_deref(),
            pin.by_rule,
        );
        if let Some(before) = last.get(&key).and_then(|k| out.get_mut(*k)) {
            *before = pin;
            return;
        }
        last.insert(key, out.len());
    }
    out.push(pin);
}

/// The group, the name and the version of a notation that says them.
fn coordinate(n: &Notation) -> Option<(String, String, Option<&Versioned>)> {
    match n {
        Notation::Coord {
            group,
            artifact,
            version,
            coord_reason: None,
            ..
        } => Some((group.clone(), artifact.clone(), version.as_ref())),
        _ => None,
    }
}

/// What a declaration comes to in several ways as one, where they differ in
/// the versions alone. `None`: they differ in more, or one is not known.
fn one_of_all(mut ways: Vec<Vec<(Notation, Scope)>>) -> Option<Vec<(Notation, Scope)>> {
    if ways.len() == 1 {
        return ways.pop();
    }
    let mut rest = ways.into_iter();
    let mut out = rest.next()?;
    let known = |v: Option<&Versioned>| v.is_none_or(|v| v.reason.is_none());
    for way in rest {
        if way.len() != out.len() {
            return None;
        }
        for ((n, _), (other, _)) in out.iter_mut().zip(&way) {
            if let (Notation::Project { target, .. }, Notation::Project { target: t, .. }) =
                (&n, other)
                && target == t
            {
                continue;
            }
            let (group, name, version) = coordinate(other)?;
            let same = coordinate(n).is_some_and(|(g, a, _)| (g, a) == (group, name));
            let Notation::Coord { version: into, .. } = n else {
                return None;
            };
            let (Some(into), Some(version)) = (into, version) else {
                return None;
            };
            let varies = into.raw.contains(WAYS);
            if !same || !(varies || known(Some(into))) || !known(Some(version)) {
                return None;
            }
            if !into.raw.split(WAYS).any(|raw| raw == version.raw) {
                into.raw = format!("{}{WAYS}{}", into.raw, version.raw);
                into.reason = Some("the version depends on a condition".to_string());
            }
        }
    }
    Some(out)
}

/// The resolution of one notation.
enum Notation {
    Coord {
        group: String,
        artifact: String,
        version: Option<Versioned>,
        raw: String,
        coord_reason: Option<String>,
        source: DepSource,
    },
    Project {
        target: Option<usize>,
        /// The one that it is, where that has no script of its own.
        bare: Option<usize>,
        raw: String,
    },
}

/// The elements of the list `["g:a:1", "g:b:1"]`; else the text itself.
fn in_a_list(arg: &[Tok]) -> Vec<&[Tok]> {
    let inner = match arg {
        [open, inner @ .., close] if open.is_p('[') && close.is_p(']') => inner,
        [make, open, inner @ .., close]
            if make.is_id("listOf") && open.is_p('(') && close.is_p(')') =>
        {
            inner
        }
        _ => return vec![arg],
    };
    let (mut out, mut from, mut depth) = (Vec::new(), 0, 0usize);
    for (k, t) in inner.iter().enumerate() {
        if t.is_open() {
            depth += 1;
        } else if t.is_p(')') || t.is_p(']') || t.is_p('}') {
            depth = depth.saturating_sub(1);
        } else if t.is_p(',') && depth == 0 {
            out.push(inner.get(from..k).unwrap_or_default());
            from = k + 1;
        }
    }
    out.push(inner.get(from..).unwrap_or_default());
    out.retain(|e| !e.is_empty());
    out
}

/// The arguments of each declaration that one with lists stands for:
/// `implementation(["g:a:1", "g:b:1"])` and `implementation([name: "a"])`.
/// `None`: it has no list.
fn in_lists(args: &[Vec<Tok>]) -> Option<Vec<Vec<Vec<Tok>>>> {
    let is_list = |a: &Vec<Tok>| {
        a.first().is_some_and(|t| t.is_p('[')) && matching(a).first() == Some(&(a.len() - 1))
    };
    if !args.iter().any(is_list) {
        return None;
    }
    let (closures, given): (Vec<_>, Vec<_>) =
        (args.iter()).partition(|a| a.first().is_some_and(|t| t.is_p('{')));
    let mut out = Vec::new();
    for arg in given {
        let mut one: Vec<Vec<Vec<Tok>>> = if !is_list(arg) {
            vec![vec![arg.clone()]]
        } else if arg.get(2).is_some_and(|t| t.is_p(':')) {
            vec![split_commas(arg.get(1..arg.len() - 1)?)]
        } else {
            let of = in_a_list(arg).into_iter().map(|e| match e {
                // `[[name: "a"], [name: "b"]]`
                [open, _, colon, .., close]
                    if open.is_p('[') && colon.is_p(':') && close.is_p(']') =>
                {
                    split_commas(e.get(1..e.len() - 1).unwrap_or_default())
                }
                _ => vec![e.to_vec()],
            });
            of.collect()
        };
        for of in &mut one {
            of.extend(closures.iter().map(|c| (*c).clone()));
        }
        out.extend(one);
    }
    Some(out)
}

/// Most ways that the variables of one declaration are followed through.
const MAX_VARIANTS: usize = 8;

/// The path in the snapshot of a text that [`Gradle::path_text`] gives for a
/// project in `dir`. `None`: outside of it.
fn in_snapshot(dir: &str, text: &str) -> Option<String> {
    if let Some(rest) = text.strip_prefix(SNAPSHOT) {
        return (!rest.contains(SNAPSHOT)).then(|| super::normalize_path(rest))?;
    }
    if text.starts_with('/') {
        return None;
    }
    join(dir, text)
}

impl<'a> Gradle<'a> {
    fn build_root(&self, dir: &str) -> String {
        let nearest = self.nearest_settings(dir).unwrap_or_default();
        // Settings elsewhere can have the project that it is in.
        let mut above = (!self.claims.is_empty()).then_some(dir);
        while let Some(d) = above.filter(|d| d.len() >= nearest.len() && under(d, &nearest)) {
            // What is below one that has a build of its own is a part of that.
            let claim = self.claims.get(d).filter(|claim| !claim.shared);
            let claim = claim.filter(|_| d == dir || !self.is_a_root_too(d));
            if let Some(root) = claim.and_then(|claim| claim.roots.first()) {
                return root.clone();
            }
            above = Some(d).filter(|d| !d.is_empty()).map(dirname);
        }
        nearest
    }

    fn settings_facts(&self, root: &str) -> Option<&Facts> {
        self.settings
            .get(root)
            .and_then(|&i| self.scripts.get(i))
            .map(|s| &s.facts)
    }

    fn root_project(&self, root: &str) -> Option<&Project> {
        self.root_of.get(root).and_then(|&i| self.projects.get(i))
    }

    /// Choose the catalogs of the project `i`.
    fn serve_catalogs(&mut self, i: usize) {
        let Some(p) = self.projects.get_mut(i) else {
            return;
        };
        for (ci, c) in self.catalogs.iter().enumerate() {
            if !under(&p.dir, &c.root) {
                continue;
            }
            let better = p
                .catalogs
                .get(&c.name)
                .and_then(|&o| self.catalogs.get(o))
                .is_none_or(|o| o.root.len() < c.root.len());
            if better {
                p.catalogs.insert(c.name.clone(), ci);
            }
        }
    }

    /// Fill the per-project catalog choice and the lookup maps.
    fn index_projects(&mut self) {
        for i in 0..self.projects.len() {
            self.serve_catalogs(i);
        }
        let mut accessors = Vec::with_capacity(self.projects.len());
        for p in &self.projects {
            accessors.push(self.accessor_of(p));
        }
        // The path that a project surely has comes before one that its folder
        // looks like.
        let mut paths: Vec<(usize, &Project)> = self.projects.iter().enumerate().collect();
        paths.sort_by_key(|(_, p)| !p.known);
        for (i, p) in paths.into_iter().filter(|(_, p)| !p.bare) {
            for path in [&p.at, &p.path] {
                let key = (p.root.clone(), path.clone());
                self.by_path.entry(key).or_insert(i);
            }
        }
        for (i, (p, acc)) in self.projects.iter().zip(accessors).enumerate() {
            if p.bare {
                continue;
            }
            if p.again == Some(Again::Beside) {
                continue;
            }
            if p.again == Some(Again::Root) {
                self.root_of.insert(p.dir.clone(), i);
                continue;
            }
            self.root_of.entry(p.dir.clone()).or_insert(i);
            let mut names = vec![p.name.clone()];
            if basename(&p.dir) != p.name {
                names.push(basename(&p.dir).to_string());
            }
            for n in names {
                self.by_name.entry((p.root.clone(), n)).or_default().push(i);
            }
            self.by_accessor
                .entry((p.root.clone(), acc))
                .or_default()
                .push(i);
            self.by_leaf
                .entry((p.root.clone(), loose(&p.name)))
                .or_default()
                .push(i);
        }
    }

    /// Read which projects the settings of each build make, with what the
    /// scripts say that they apply.
    fn read_layouts(&mut self, build_scripts: &[usize]) {
        let folder = |s: &usize| Some(dirname(&self.scripts.get(*s)?.file.path).to_string());
        let folders: BTreeSet<String> = build_scripts.iter().filter_map(folder).collect();
        let applied: std::cell::RefCell<HashMap<usize, std::rc::Rc<Layout>>> = Default::default();
        let all: BTreeSet<String> = (self.by_file.keys())
            .chain(self.loose.keys())
            .cloned()
            .collect();
        for (root, script) in &self.settings {
            let Some(sc) = self.scripts.get(*script) else {
                continue;
            };
            // What a script says is only read where settings apply it, and once.
            let get = |path: &str| {
                let Some(script) = self.by_file.get(path).copied() else {
                    let text = self.loose.get(path)?;
                    let kotlin = path.ends_with(".kts");
                    let toks = lex(text, kotlin, self.limits.max_nesting);
                    return Some(std::rc::Rc::new(layout(&toks, kotlin)));
                };
                if let Some(known) = applied.borrow().get(&script) {
                    return Some(known.clone());
                }
                let of = self.scripts.get(script)?;
                let kotlin = of.file.path.ends_with(".kts");
                let toks = lex(of.text, kotlin, self.limits.max_nesting);
                let of = std::rc::Rc::new(layout(&toks, kotlin));
                applied.borrow_mut().insert(script, of.clone());
                Some(of)
            };
            let has = |path: &str| self.by_file.contains_key(path) || self.loose.contains_key(path);
            // `x.y` is the script `y.settings.gradle.kts` in the package `x`.
            let plugin = |id: &str| {
                let of = |path: &&String| {
                    let name = basename(path).trim_end_matches(".kts");
                    let name = name.strip_suffix(".settings.gradle").unwrap_or_default();
                    let package = id.strip_suffix(name).filter(|_| !name.is_empty());
                    package.is_some_and(|package| package.is_empty() || package.ends_with('.'))
                };
                let mut all = self.loose.keys().filter(of);
                let one = all.next()?;
                Some(all.next().is_none().then(|| one.clone()))
            };
            let scripts = Scripts {
                get: &get,
                has: &has,
                plugin: &plugin,
                all: &all,
            };
            let layout = &sc.facts.layout;
            let of = layout.projects(root, &folders, &scripts, self.settings_unread);
            self.layouts.insert(root.clone(), of);
        }
        self.find_claims();
    }

    /// Take the scripts for those of projects that the settings say are theirs:
    /// `project(":x").buildFileName = "y.gradle"`.
    fn name_scripts(&self, build_scripts: &mut Vec<usize>) {
        let known: HashSet<usize> = build_scripts.iter().copied().collect();
        // Those of the names that Gradle looks for else.
        let mut unused: HashSet<String> = HashSet::new();
        let mut more: Vec<usize> = Vec::new();
        let mut names: HashMap<&str, Vec<&Dir>> = HashMap::new();
        for of in self.layouts.values() {
            for one in &of.all {
                let Some(name) = &one.script else {
                    continue;
                };
                let Dir::Is(dir) = &one.dir else {
                    // It is each of that name that it can be.
                    if script_kind(name) != Some(ScriptKind::Build) {
                        names.entry(name).or_default().push(&one.dir);
                    }
                    continue;
                };
                let Some(path) = join(dir, name).filter(|path| dirname(path) == dir) else {
                    continue;
                };
                if let Some(script) = self.by_file.get(&path) {
                    more.extend(Some(*script).filter(|s| !known.contains(s)));
                    let others = ["build.gradle", "build.gradle.kts"].iter();
                    unused.extend(others.filter(|n| *n != name).filter_map(|n| join(dir, n)));
                }
            }
        }
        for (path, script) in self.by_file.iter().filter(|_| !names.is_empty()) {
            let can_be = |dir: &&&Dir| match dir {
                Dir::Is(dir) => dir == dirname(path),
                Dir::Either(dirs) => dirs.iter().any(|dir| dir == dirname(path)),
                Dir::Starts(starts) => path.starts_with(starts.as_str()),
            };
            let of = names.get(basename(path));
            if of.is_some_and(|dirs| dirs.iter().any(|dir| can_be(&dir))) {
                more.extend(Some(*script).filter(|s| !known.contains(s)));
            }
        }
        if more.is_empty() && unused.is_empty() {
            return;
        }
        let path = |s: &usize| self.scripts.get(*s).map_or("", |s| s.file.path.as_str());
        build_scripts.retain(|s| !unused.contains(path(s)));
        more.sort_unstable();
        more.dedup();
        build_scripts.extend(more);
        // As they stand in the snapshot.
        build_scripts.sort_unstable();
    }

    /// Say that scripts of projects are not read, as their names are not known:
    /// a folder that has none that is read has one that could be it.
    fn tell_unread_scripts(&self, build_scripts: &[usize], out: &mut Out<'_>) {
        let by_one = |of: &Projects| of.all.iter().any(|one| one.script_unread);
        let open = |of: &Projects| of.script_unread || of.script_open || by_one(of);
        if !self.layouts.values().any(open) {
            return;
        }
        let file = |s: &usize| self.scripts.get(*s).map(|s| s.file);
        let read: HashSet<&str> = (build_scripts.iter().filter_map(file))
            .map(|f| dirname(&f.path))
            .collect();
        let others: BTreeSet<&str> = (self.by_file.keys().map(String::as_str))
            .filter(|path| !read.contains(dirname(path)))
            .collect();
        for (root, of) in &self.layouts {
            let Some(settings) = self.settings.get(root).and_then(file) else {
                continue;
            };
            let folders: HashSet<&str> = (of.all.iter().filter(|one| one.script_unread))
                .filter_map(|one| one.dir.whole())
                .collect();
            let can_be = |path: &&&str| {
                let dir = dirname(path);
                // `x/x.gradle`, `y/z-y.gradle`: most have the name of the folder.
                let stem = basename(path).split(".gradle").next().unwrap_or_default();
                let is_like = || stem.contains(basename(dir)) && !dir.is_empty();
                // Those hold parts of other scripts, and plugins.
                let parts = || {
                    dir.split('/')
                        .any(|d| ["gradle", "buildSrc", "src"].contains(&d))
                };
                folders.contains(dir)
                    || (under(dir, root)
                        && (of.script_unread || (of.script_open && is_like()))
                        && !parts())
            };
            let mut all = others.iter().filter(can_be);
            if let Some(one) = all.next() {
                let one = match all.count() {
                    0 => (*one).to_string(),
                    more => format!("{one}, or one of {more} others,"),
                };
                out.diag(
                    settings.at(None),
                    Severity::Warn,
                    DiagCode::UnevaluatedExpression,
                    format!(
                        "the name of the script of some projects is computed; {one} can be one of them and is not read as such"
                    ),
                );
            }
        }
    }

    /// Find the folders of projects that are not below the settings that
    /// include them, or that have settings of their own on the way.
    fn find_claims(&mut self) {
        let mut claims: BTreeMap<String, Claim> = BTreeMap::new();
        // Those with settings of their own and no projects in them, by the
        // folder of the next settings above.
        let mut alone: HashMap<String, Vec<&String>> = HashMap::new();
        for (dir, _) in self.layouts.iter().filter(|(_, of)| of.all.is_empty()) {
            let near = Some(dir).filter(|dir| !dir.is_empty());
            if let Some(near) = near.and_then(|dir| self.nearest_settings(dirname(dir))) {
                alone.entry(near).or_default().push(dir);
            }
        }
        for (root, of) in &self.layouts {
            let (known, starts) = of.folders();
            let starts: Vec<&str> = starts.collect();
            let path = |dir: &str| {
                let rel = dir.strip_prefix(root.as_str()).unwrap_or(dir);
                format!(":{}", rel.trim_start_matches('/').replace('/', ":"))
            };
            // One of them in a folder that is not known.
            let others = alone.get(root).into_iter().flatten().filter(|dir| {
                let placed = || starts.iter().any(|starts| dir.starts_with(starts));
                placed() || of.may_include(&path(dir))
            });
            let others = others.copied().cloned();
            let others = others.chain(of.seem_in().map(str::to_string));
            let known: BTreeSet<String> = known.map(str::to_string).collect();
            let all: BTreeSet<String> = known.iter().cloned().chain(others).collect();
            for dir in &all {
                let nearest = self.nearest_settings(dir);
                if nearest.as_ref() == Some(root) {
                    continue;
                }
                // Other settings have it too. Those of a project of this build
                // yield to it.
                let other = nearest.filter(|near| !all.contains(near));
                let other = other.and_then(|near| self.layouts.get(&near));
                let shared = other.is_some_and(|of| of.has(dir));
                let perhaps = !known.contains(dir);
                let claim = claims.entry(dir.clone()).or_insert(Claim {
                    roots: Vec::new(),
                    shared,
                    perhaps,
                });
                claim.perhaps |= perhaps;
                claim.roots.push(root.clone());
            }
        }
        self.claims = claims;
    }

    /// Whether the project in the folder `dir`, which other settings have, is
    /// the root project of some that it has settings for itself.
    fn is_a_root_too(&self, dir: &str) -> bool {
        let claimed = self.claims.get(dir).is_some_and(|claim| !claim.shared);
        let own = self.layouts.get(dir).filter(|_| claimed);
        own.is_some_and(|of| {
            let (mut known, mut starts) = of.folders();
            starts.next().is_some() || known.any(|of| !self.claims.contains_key(of))
        })
    }

    /// The folder of the settings that are nearest above `dir`.
    fn nearest_settings(&self, dir: &str) -> Option<String> {
        let mut above = Some(dir);
        while let Some(d) = above {
            if self.settings.contains_key(d) {
                return Some(d.to_string());
            }
            above = Some(d).filter(|d| !d.is_empty()).map(dirname);
        }
        None
    }

    /// Add the projects that have no script of their own: those that the
    /// settings include, those that a script names, and one more where a block
    /// is for others and no other is known.
    fn add_bare(&mut self) {
        let mut found: BTreeSet<(String, String)> = BTreeSet::new();
        for (root, layout) in &self.layouts {
            for one in layout.all.iter().take(MAX_BARE) {
                let at = one.at.as_ref().unwrap_or(&one.by);
                found.insert((root.clone(), at.clone()));
            }
        }
        let mut somewhere: BTreeSet<(String, String)> = BTreeSet::new();
        for p in &self.projects {
            let Some(f) = self.scripts.get(p.script).map(|s| &s.facts) else {
                continue;
            };
            let spreads =
                (f.deps.iter().map(|d| &d.spread)).chain(f.strategies.iter().map(|s| &s.spread));
            for spread in spreads.flatten().take(MAX_BARE) {
                let whole = |path: &String| match path {
                    path if path.starts_with(':') => path.clone(),
                    path if p.at == ":" || spread.of_root => format!(":{path}"),
                    path => format!("{}:{path}", p.at),
                };
                let mut paths: Vec<String> = spread.from.iter().map(whole).collect();
                if let Over::Only(only) = &spread.over {
                    paths.extend(only.iter().map(whole));
                } else if spread.over != Over::Any {
                    let below = if p.at == ":" || spread.of_root {
                        ""
                    } else {
                        &p.at
                    };
                    somewhere.insert((p.build.clone(), format!("{below}:{SOME}")));
                }
                found.extend(paths.into_iter().map(|path| (p.build.clone(), path)));
            }
        }

        let known: HashSet<(String, String)> = (self.projects.iter())
            .map(|p| (p.build.clone(), p.at.clone()))
            .collect();
        let with_script: HashSet<String> = self.projects.iter().map(|p| p.dir.clone()).collect();
        found.extend(somewhere);
        found.retain(|one| one.1 != ":" && !known.contains(one));
        for (build, path) in found.into_iter().take(MAX_BARE) {
            // Any script of the build stands for the file, of which nothing
            // is said.
            let of = self.settings.get(&build).copied();
            let of = of.or_else(|| {
                let one = self.projects.iter().find(|p| p.build == build);
                one.map(|p| p.script)
            });
            let Some(file) = of.and_then(|s| self.scripts.get(s)).map(|s| s.file) else {
                continue;
            };
            let root = self.build_root(&build);
            let dir = path.trim_start_matches(':').replace(':', "/");
            let name = path.rsplit(':').next().unwrap_or_default().to_string();
            let known = (self.layouts.get(&build)).is_none_or(|l| l.is_a_path(&path));
            let mut placed = (self.layouts.get(&build)).is_none_or(|l| l.is_placed(&path));
            // Two projects can have one folder, and one script then.
            if let Some(dir) = self.layouts.get(&build).and_then(|l| l.dir_of(&path)) {
                placed &= !with_script.contains(dir);
            }
            let perhaps = (self.layouts.get(&build)).is_some_and(|l| !l.is_there(&path));
            let index = self.projects.len();
            self.bare_at.insert((root.clone(), path.clone()), index);
            self.projects.push(Project {
                script: self.scripts.len(),
                dir: join(&build, &dir).unwrap_or(dir),
                root,
                build,
                called: (known && name != SOME).then(|| name.clone()),
                name,
                at: path.clone(),
                known,
                path,
                role: ModuleRole::Primary,
                module: None,
                bare: true,
                placed,
                perhaps,
                again: None,
                catalogs: HashMap::new(),
            });
            self.scripts.push(Script {
                file,
                text: "",
                facts: Facts::default(),
            });
            if let Some(p) = self.projects.last() {
                let accessor = self.accessor_of(p);
                self.bare_accessors.entry(accessor).or_default().push(index);
            }
            self.serve_catalogs(index);
        }
    }

    /// Property files that apply to `dir` within build `root`, nearest first.
    fn prop_chain(&self, dir: &str, root: &str) -> Vec<&HashMap<String, String>> {
        let mut out = Vec::new();
        let mut d = dir.to_string();
        loop {
            if let Some(p) = self.props.get(&d) {
                out.push(p);
            }
            if d == root || d.is_empty() || out.len() > self.limits.max_indirection {
                break;
            }
            d = dirname(&d).to_string();
            if !under(&d, root) {
                // One beside the settings that have it.
                out.extend(self.props.get(root).filter(|_| !under(dir, root)));
                break;
            }
        }
        out
    }

    fn prop(&self, p: &Project, keys: &[&str], own_dir_only: bool) -> Option<String> {
        let chain = if own_dir_only {
            self.props.get(&p.dir).into_iter().collect()
        } else {
            self.prop_chain(&p.dir, &p.root)
        };
        chain
            .iter()
            .find_map(|m| keys.iter().find_map(|k| m.get(*k)).cloned())
            .filter(|v| !v.is_empty())
    }

    /// The project's script and those that it applies by path, then the root
    /// project's.
    fn var_scripts(&self, p: &Project) -> Vec<usize> {
        let of = |p: &Project| {
            let applied = self.scripts.get(p.script).into_iter().flat_map(|s| {
                (s.facts.apply_from.iter()).filter_map(|a| self.script_at(p, &a.from))
            });
            let mut v = vec![p.script];
            v.extend(applied.take(MAX_REACHED));
            v
        };
        let mut v = of(p);
        if let Some(r) = self.root_project(&p.root).filter(|r| r.script != p.script) {
            v.extend(of(r));
        }
        v
    }

    /// The script that `apply from: <from>` applies to `p`.
    fn script_at(&self, p: &Project, from: &[Tok]) -> Option<usize> {
        let before = self.in_path.replace(true);
        let text = self.path_text(p, from, 0);
        self.in_path.set(before);
        self.by_file.get(&in_snapshot(&p.dir, &text?)?).copied()
    }

    /// The text of an expression for a path, with [`SNAPSHOT`] before what is
    /// not relative to the project.
    fn path_text(&self, p: &Project, expr: &[Tok], depth: usize) -> Option<String> {
        if depth > self.limits.max_indirection {
            return None;
        }
        let mut e = expr;
        // `.path` and the like leave a path what it is.
        while let [rest @ .., dot, last] = e
            && dot.is_p('.')
            && ["path", "absolutePath", "canonicalPath", "asFile"].contains(&last.text.as_str())
        {
            e = rest;
        }
        if let [rest @ .., dot, call, open, close] = e
            && dot.is_p('.')
            && ["toString", "get", "getPath", "getAbsolutePath"].contains(&call.text.as_str())
            && open.is_p('(')
            && close.is_p(')')
        {
            return self.path_text(p, rest, depth + 1);
        }
        if let [text] = e
            && text.kind == Kind::Str
        {
            let (out, bad) = self.expand(p, &text.text, text.interp, depth + 1);
            return bad.is_empty().then_some(out);
        }
        // `rootDir.path + "/x.gradle"`
        let mut nesting = 0usize;
        let sum = e.iter().rposition(|t| {
            if t.is_p(')') || t.is_p(']') || t.is_p('}') {
                nesting += 1;
            } else if t.is_open() {
                nesting = nesting.saturating_sub(1);
            }
            nesting == 0 && t.is_p('+')
        });
        if let Some(at) = sum {
            let left = self.path_text(p, e.get(..at)?, depth + 1)?;
            return Some(left + &self.path_text(p, e.get(at + 1..)?, depth + 1)?);
        }
        if e.iter().all(|t| t.kind == Kind::Ident || t.is_p('.')) {
            let chain: String = e.iter().map(|t| t.text.as_str()).collect();
            return self.resolve_expr(p, &chain, depth + 1);
        }
        // `rootProject.file("x")`, `new File(rootDir, "x")`,
        // `rootDir.resolve("x")`.
        let m = matching(e);
        let last = e.len().checked_sub(1)?;
        let open = m
            .get(last)
            .copied()
            .filter(|o| *o != NO_MATCH && *o < last)?;
        let args = split_commas(e.get(open + 1..last)?);
        let callee = e.get(..open)?;
        let name = callee.last()?;
        let of_root = callee.iter().any(|t| t.is_id("rootProject"));
        let before = callee
            .get(..callee.len().saturating_sub(2))
            .unwrap_or_default();
        let base = match name.text.as_str() {
            "file" | "uri" => {
                let known = [
                    "project",
                    "rootProject",
                    "layout",
                    "projectDirectory",
                    "isolated",
                ];
                let plain = |t: &Tok| t.is_p('.') || known.contains(&t.text.as_str());
                if !before.iter().all(plain) {
                    return None;
                }
                let dir = if of_root { &p.root } else { &p.dir };
                format!("{SNAPSHOT}/{dir}")
            }
            "File" => match &args[..] {
                [_, _] => self.path_text(p, args.first()?, depth + 1)?,
                _ => format!("{SNAPSHOT}/{}", p.dir),
            },
            "resolve" => self.path_text(p, before, depth + 1)?,
            _ => return None,
        };
        let text = self.path_text(p, args.last()?, depth + 1)?;
        if text.starts_with(SNAPSHOT) {
            return Some(text);
        }
        (!text.starts_with('/') && !text.contains("://")).then(|| format!("{base}/{text}"))
    }

    /// Whether a block of `q`'s script reaches `p`, and whether that is
    /// certain. `None`: it does not. Without `q` it is a script of settings.
    fn covers(&self, q: Option<&Project>, p: &Project, spread: &Spread) -> Option<bool> {
        // Where the path of one of them is not certain, it may be any but that
        // of the root project.
        let absolute = |paths: &[String]| paths.iter().all(|path| path.starts_with(':'));
        let from_q = q.is_some_and(|q| q.at != ":") && !spread.of_root;
        let (of_p, of_q) = match &spread.over {
            Over::Any => (false, false),
            Over::Only(paths) if paths.iter().all(|path| path == ":") => (false, false),
            Over::Only(paths) => (true, from_q && !absolute(paths)),
            _ if !spread.from.is_empty() => (true, from_q && !absolute(&spread.from)),
            // What a script says of all below its own project.
            _ if from_q && q.is_some_and(|q| q.script == p.script) => (false, false),
            Over::Children => (true, from_q),
            Over::All | Over::Subprojects => (from_q, from_q),
        };
        let open = (of_p && !p.known) || (of_q && q.is_some_and(|q| !q.known));
        if open && p.at != ":" {
            let same_build = q.map_or(&p.root, |q| &q.build) == &p.build;
            let elsewhere = match &spread.over {
                Over::Only(paths) if absolute(paths) => (self.layouts.get(&p.root))
                    .is_some_and(|l| !paths.iter().any(|path| l.can_be(path, &p.dir))),
                _ => false,
            };
            return (same_build && !elsewhere).then_some(false);
        }
        self.seems_to_cover(q, p, spread)
    }

    /// The same by the paths that the folders of the projects look like.
    fn seems_to_cover(&self, q: Option<&Project>, p: &Project, spread: &Spread) -> Option<bool> {
        if q.map_or(&p.root, |q| &q.build) != &p.build {
            return None;
        }
        let from = q.filter(|_| !spread.of_root).map_or(":", |q| q.at.as_str());
        if spread.or_own && q.is_some_and(|q| q.script == p.script) {
            return Some(false);
        }
        let whole = |path: &String| {
            if path.starts_with(':') {
                path.clone()
            } else if from == ":" {
                format!(":{path}")
            } else {
                format!("{from}:{path}")
            }
        };
        let below = |from: &str| {
            if from == ":" {
                p.at != ":"
            } else {
                (p.at.strip_prefix(from)).is_some_and(|rest| rest.starts_with(':'))
            }
        };
        // Whether that holds of one of the projects it is counted from.
        let of_one = |holds: &dyn Fn(&str) -> bool| match &spread.from[..] {
            [] => holds(from),
            all => all.iter().any(|path| holds(&whole(path))),
        };
        let inside = match &spread.over {
            Over::All => of_one(&|from| below(from) || p.at == from),
            Over::Subprojects => of_one(&below),
            Over::Children => of_one(&|from| {
                let around = p.at.rsplit_once(':').map(|(around, _)| around);
                below(from) && around == Some(if from == ":" { "" } else { from })
            }),
            Over::Only(paths) => paths.iter().any(|path| whole(path) == p.at),
            Over::Any => return Some(false),
        };
        if !inside {
            return None;
        }
        let mut known = true;
        for cond in &spread.only {
            match self.meets(p, cond) {
                Some(false) => return None,
                Some(true) => {}
                None => known = false,
            }
        }
        Some(known && !spread.partly)
    }

    /// Whether `p` meets a condition of a filter. `None`: that is not known.
    fn meets(&self, p: &Project, cond: &Pred) -> Option<bool> {
        fn text<'t>(g: &'t Gradle<'_>, t: &'t Text) -> Option<&'t str> {
            match t {
                Text::Is(text) => Some(text),
                Text::Of(name) => g.consts.get(name).map(String::as_str),
            }
        }
        // Whether one of them holds: not known if none does and one is not.
        fn any(all: impl Iterator<Item = Option<bool>>) -> Option<bool> {
            let mut known = Some(false);
            for one in all {
                match one {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => known = None,
                }
            }
            known
        }
        // Of one that no settings name nothing is known.
        if p.name == SOME && *cond != Pred::Unknown {
            return None;
        }
        // What is not certain can be anything, and so can what goes by it.
        let name = p.called.as_deref();
        let path = p.known.then_some(p.at.as_str());
        let is = |t: &Text, own: Option<&str>| Some(text(self, t)? == own?);
        match cond {
            Pred::Name(t) => is(t, name),
            Pred::Path(t) => is(t, path),
            Pred::NameIn(Ok(all)) => any(all.iter().map(|t| is(t, name))),
            Pred::NameIn(Err(set)) => {
                let all = self.name_sets.get(set)?.iter();
                any(all.map(|t| {
                    let text = plain_str(t).or_else(|| self.consts.get(&t.text).cloned());
                    Some(text? == name?)
                }))
            }
            Pred::PathIn(all) => any(all.iter().map(|t| is(t, path))),
            Pred::NameStarts(t) => name.map(|name| name.starts_with(t.as_str())),
            Pred::NameEnds(t) => name.map(|name| name.ends_with(t.as_str())),
            Pred::NameHas(t) => name.map(|name| name.contains(t.as_str())),
            // What is said then can be of another one.
            Pred::Not(one) if **one == Pred::IfThere => None,
            Pred::Not(one) => self.meets(p, one).map(|m| !m),
            // All of them hold where none does not.
            Pred::All(all) => any(all.iter().map(|c| self.meets(p, c).map(|m| !m))).map(|m| !m),
            Pred::One(all) => any(all.iter().map(|c| self.meets(p, c))),
            Pred::IfThere => Some(true),
            // Of `p` it is asked as the project whose script says it.
            // What is not read of one is as what is the same for each of them.
            Pred::Any(spread) => Some(self.any_of(p, spread).is_some()),
            Pred::Has(what, name) => self.has(p, *what, name).then_some(true),
            Pred::Among { .. } | Pred::Unknown => None,
        }
    }

    /// Whether a project surely has a plugin, an extension or a configuration
    /// once its script is read.
    fn has(&self, p: &Project, what: What, name: &str) -> bool {
        const OF_JAVA: &[&str] = &[
            "java",
            "java-library",
            "application",
            "war",
            "groovy",
            "scala",
            "java-gradle-plugin",
            "org.jetbrains.kotlin.jvm",
        ];
        const MULTIPLATFORM: &str = "org.jetbrains.kotlin.multiplatform";
        let short = |id: &str| id.trim_start_matches("org.gradle.").to_string();
        let mut plugins: Vec<String> = Vec::new();
        let mut targets = false;
        // `jvmMainApi` is one of the target `jvm`.
        let target = ["Main", "Test"].iter().find_map(|set| {
            let (target, rest) = name.split_once(set)?;
            let kinds = ["Api", "Implementation", "CompileOnly", "RuntimeOnly"];
            kinds.contains(&rest).then_some(target)
        });
        let mut add = |s: usize, to: Option<&Project>| {
            let Some(sc) = self.scripts.get(s) else {
                return;
            };
            for one in sc.facts.plugged.iter().filter(|one| !one.sometimes) {
                let counts = match (&one.spread, to) {
                    (None, None) => true,
                    (Some(spread), Some(q)) => self.covers(Some(q), p, spread) == Some(true),
                    _ => false,
                };
                let id = match &one.by {
                    PluginName::Id(id) => Some(id.clone()),
                    PluginName::Alias(chain) => match &chain[..] {
                        [catalog, _, rest @ ..] => (self.catalog(p, catalog))
                            .and_then(|c| c.plugins.get(&alias_key(&rest.join("."))))
                            .map(|plugin| plugin.id.clone()),
                        _ => None,
                    },
                    PluginName::Unread => None,
                };
                plugins.extend(id.filter(|_| counts).map(|id| short(&id)));
            }
            targets |= to.is_none() && target.is_some_and(|t| sc.facts.targets.contains(t));
        };
        let own = self.projects.iter().position(|q| std::ptr::eq(q, p));
        let own = own.and_then(|i| self.contexts.get(i));
        for (s, sometimes) in own.into_iter().flatten() {
            if !sometimes {
                add(*s, None);
            }
        }
        for crosser in self.crossers.get(&p.root).into_iter().flatten() {
            let q = self.projects.get(crosser.project);
            for (s, sometimes) in &crosser.scripts {
                if !sometimes && self.spend(1) {
                    add(*s, q);
                }
            }
        }
        let any = |ids: &[&str]| plugins.iter().any(|id| ids.contains(&id.as_str()));
        let starts = |start: &str| plugins.iter().any(|id| id.starts_with(start));
        match what {
            What::Plugin => {
                let name = short(name);
                any(&[&name]) || (name == "java" && any(OF_JAVA))
            }
            What::Extension => match name {
                "java" | "sourceSets" | "reporting" => any(OF_JAVA),
                "android" => any(&[
                    "com.android.application",
                    "com.android.library",
                    "com.android.test",
                ]),
                "kotlin" => {
                    any(&[MULTIPLATFORM, "org.jetbrains.kotlin.jvm"])
                        || starts("org.jetbrains.kotlin.android")
                }
                "publishing" => any(&["maven-publish", "ivy-publish"]),
                "signing" | "application" | "checkstyle" | "jacoco" | "pmd" => any(&[name]),
                _ => false,
            },
            What::Configuration => match target {
                Some(_) => targets && any(&[MULTIPLATFORM]),
                None => {
                    let of_java = ["implementation", "compileOnly", "runtimeOnly"].contains(&name);
                    of_java && any(OF_JAVA)
                }
            },
        }
    }

    /// Whether what a script says under these conditions can count where it is
    /// run for `q`.
    fn runs_in(&self, q: &Project, given: &[Pred]) -> bool {
        given.iter().all(|cond| self.meets(q, cond) != Some(false))
    }

    /// The convention plugins of the build that `by` may name, and whether it
    /// names them for certain.
    fn plugged(&self, p: &Project, by: &PluginName) -> (Vec<usize>, bool) {
        let one = |id: &str| {
            (
                self.conventions.get(id).copied().into_iter().collect(),
                true,
            )
        };
        match by {
            PluginName::Id(id) => one(id),
            PluginName::Alias(chain) => match &chain[..] {
                [catalog, _, rest @ ..] => {
                    let plugins = self.catalog(p, catalog).map(|c| &c.plugins);
                    match plugins.and_then(|all| all.get(&alias_key(&rest.join(".")))) {
                        Some(plugin) => one(&plugin.id),
                        None => (Vec::new(), true),
                    }
                }
                _ => (Vec::new(), true),
            },
            PluginName::Unread => {
                let mut all: Vec<usize> = self.conventions.values().copied().collect();
                all.sort_unstable();
                (all, false)
            }
        }
    }

    /// Whether a statement in a script of `q` is for `p`, as [`Self::covers`].
    fn is_for(&self, q: &Project, p: &Project, spread: Option<&Spread>) -> Option<bool> {
        match spread {
            Some(spread) => self.covers(Some(q), p, spread),
            None => (q.script == p.script).then_some(true),
        }
    }

    /// Whether there is any project that a block of `q` is run for, and whether
    /// that is certain. `None`: there is none.
    fn any_of(&self, q: &Project, spread: &Spread) -> Option<bool> {
        self.any_covered(q, spread, Self::covers)
    }

    fn any_covered(
        &self,
        q: &Project,
        spread: &Spread,
        covers: impl Fn(&Self, Option<&Project>, &Project, &Spread) -> Option<bool>,
    ) -> Option<bool> {
        if spread.over == Over::Any || !self.spend(self.projects.len()) {
            return Some(false);
        }
        let covered = self
            .projects
            .iter()
            .map(|p| covers(self, Some(q), p, spread));
        covered.max().flatten()
    }

    /// Whether there is work left for `steps` more.
    fn spend(&self, steps: usize) -> bool {
        let left = self.steps.get().checked_sub(steps);
        self.steps.set(left.unwrap_or(0));
        left.is_some()
    }

    /// The scripts that run for `p` from `starts` on, each with whether a
    /// condition decides on it, and whether one of them is not known.
    fn runs_for(&self, p: &Project, starts: Vec<(usize, bool)>) -> (Vec<(usize, bool)>, bool) {
        let mut best: BTreeMap<usize, bool> = BTreeMap::new();
        let mut order: Vec<usize> = Vec::new();
        let mut unread = false;
        let mut next = starts;
        next.reverse();
        while let Some((s, sometimes)) = next.pop() {
            match best.get(&s) {
                Some(before) if !before || sometimes => continue,
                Some(_) => {}
                None if order.len() == MAX_REACHED => {
                    unread = true;
                    break;
                }
                None => order.push(s),
            }
            best.insert(s, sometimes);
            let Some(sc) = self.scripts.get(s) else {
                continue;
            };
            if !self.spend(1 + sc.facts.plugged.len() + sc.facts.apply_from.len()) {
                unread = true;
                break;
            }
            for a in &sc.facts.plugged {
                let Some(certain) =
                    (a.spread.as_ref()).map_or(Some(true), |sp| self.covers(Some(p), p, sp))
                else {
                    continue;
                };
                let (found, known) = self.plugged(p, &a.by);
                let sometimes = sometimes || a.sometimes || !certain || !known;
                next.extend(found.into_iter().map(|c| (c, sometimes)));
            }
            for a in &sc.facts.apply_from {
                let Some(certain) =
                    (a.spread.as_ref()).map_or(Some(true), |sp| self.covers(Some(p), p, sp))
                else {
                    continue;
                };
                match self.script_at(p, &a.from) {
                    Some(t) => next.push((t, sometimes || a.sometimes || !certain)),
                    None => unread = true,
                }
            }
        }
        let scripts = order.into_iter().map(|s| (s, best.get(&s) == Some(&true)));
        (scripts.collect(), unread)
    }

    /// Whether the script `s` has a block for other projects.
    fn crosses(&self, s: usize) -> bool {
        self.scripts.get(s).is_some_and(|s| {
            let f = &s.facts;
            (f.for_others.iter()).any(|all| !all.is_empty())
                || f.apply_from.iter().any(|d| d.spread.is_some())
                || f.plugged.iter().any(|d| d.spread.is_some())
                || f.managed.iter().any(Option::is_some)
                || !f.vars.cross.is_empty()
        })
    }

    /// A script that a project gets from another one can configure others too,
    /// as `subprojects { apply from: "x.gradle" }`.
    fn index_applied(&mut self) {
        let own: HashSet<usize> = self.projects.iter().map(|p| p.script).collect();
        let more: HashSet<usize> = (0..self.scripts.len())
            .filter(|s| !own.contains(s) && self.crosses(*s))
            .collect();
        if more.is_empty() {
            return;
        }
        let mut found: Vec<(usize, Vec<(usize, bool)>)> = Vec::new();
        for (i, p) in self.projects.iter().enumerate() {
            let known: HashSet<usize> = (self.contexts.get(i).into_iter().flatten())
                .map(|(s, _)| *s)
                .collect();
            let reach = self.reach_of(p);
            let of = reach.scripts.iter().filter(|r| r.cross.is_none());
            let of = of.filter(|r| more.contains(&r.script) && !known.contains(&r.script));
            let of: Vec<(usize, bool)> = of.map(|r| (r.script, r.sometimes)).collect();
            if !of.is_empty() {
                found.push((i, of));
            }
        }
        for (i, of) in found {
            let Some(p) = self.projects.get(i) else {
                continue;
            };
            let all = self.crossers.entry(p.root.clone()).or_default();
            match all.iter_mut().find(|c| c.project == i) {
                Some(crosser) => crosser.scripts.extend(of),
                None => all.push(Crosser {
                    project: i,
                    scripts: of,
                    unread: false,
                }),
            }
        }
        self.memo = Default::default();
    }

    /// Find the projects whose scripts configure others.
    fn index_crossers(&mut self) {
        let crosses = |s: usize| self.crosses(s);
        let mut crossers: HashMap<String, Vec<Crosser>> = HashMap::new();
        let mut of_root: HashMap<String, HashMap<String, Values>> = HashMap::new();
        let mut contexts = Vec::with_capacity(self.projects.len());
        for (i, p) in self.projects.iter().enumerate() {
            let (scripts, unread) = self.runs_for(p, vec![(p.script, false)]);
            contexts.push(scripts.clone());
            for sc in scripts.iter().filter_map(|(s, _)| self.scripts.get(*s)) {
                for (name, values) in &sc.facts.vars.of_root {
                    let all = of_root.entry(p.root.clone()).or_default();
                    all.entry(name.clone()).or_default().join(values);
                }
            }
            // The others say nothing of another project.
            let scripts: Vec<(usize, bool)> =
                scripts.into_iter().filter(|(s, _)| crosses(*s)).collect();
            if p.path == ":" || !scripts.is_empty() {
                crossers.entry(p.root.clone()).or_default().push(Crosser {
                    project: i,
                    // One that is not known may configure any project below.
                    unread: unread && p.path == ":",
                    scripts,
                });
            }
        }
        (self.crossers, self.of_root, self.contexts) = (crossers, of_root, contexts);
        self.memo = Default::default();
        self.index_applied();
    }

    /// Where what is found out of `p` is kept. A project and its root are read
    /// in turn.
    fn memo_of(&self, p: &Project) -> &std::cell::RefCell<Memo> {
        let [others, of_roots] = &self.memo;
        if p.path == ":" { of_roots } else { others }
    }

    /// The scripts that have a say in `p`.
    fn reach_of(&self, p: &Project) -> std::rc::Rc<Reach> {
        let memo = self.memo_of(p);
        if memo.borrow().is_of(p) {
            return memo.borrow().reach.clone();
        }
        // A path can have a variable in it. While the scripts are looked for,
        // it is one of the project's own script or of the root project.
        let own = Reached {
            script: p.script,
            cross: None,
            sometimes: false,
        };
        memo.replace(Memo {
            of: Some((p.script, p.root.clone())),
            reach: std::rc::Rc::new(Reach {
                scripts: vec![own],
                unread: false,
            }),
            values: HashMap::new(),
        });
        let crossers = self.crossers.get(&p.root).map_or(&[][..], Vec::as_slice);
        let mut starts = vec![(p.script, false)];
        let mut cross: Vec<Reached> = Vec::new();
        let mut unread = false;
        let mut once: HashSet<usize> = HashSet::new();
        for crosser in crossers {
            let Some(q) = (self.projects.get(crosser.project)).filter(|q| q.script != p.script)
            else {
                continue;
            };
            unread |= crosser.unread;
            if cross.len() > MAX_REACHED {
                break;
            }
            for &(s, sometimes) in &crosser.scripts {
                let Some(sc) = self.scripts.get(s) else {
                    continue;
                };
                if sc.facts.for_any && !once.insert(s) {
                    continue;
                }
                let more = sc.facts.apply_from.len() + sc.facts.plugged.len();
                if !self.spend(1 + more) {
                    unread = true;
                    break;
                }
                for a in &sc.facts.apply_from {
                    let covered = a.spread.as_ref().and_then(|sp| self.covers(Some(q), p, sp));
                    let Some(certain) = covered else {
                        continue;
                    };
                    match self.script_at(if a.to { q } else { p }, &a.from) {
                        Some(t) => starts.push((t, sometimes || a.sometimes || !certain)),
                        None => unread = true,
                    }
                }
                for a in &sc.facts.plugged {
                    let covered = a.spread.as_ref().and_then(|sp| self.covers(Some(q), p, sp));
                    let Some(certain) = covered else {
                        continue;
                    };
                    let (found, known) = self.plugged(p, &a.by);
                    let sometimes = sometimes || a.sometimes || !certain || !known;
                    starts.extend(found.into_iter().map(|c| (c, sometimes)));
                }
                cross.push(Reached {
                    script: s,
                    cross: Some(crosser.project),
                    sometimes,
                });
            }
        }
        let (own, more) = self.runs_for(p, starts);
        unread |= more || cross.len() > MAX_REACHED;
        cross.truncate(MAX_REACHED);
        let own = own.into_iter().map(|(script, sometimes)| Reached {
            script,
            cross: None,
            sometimes,
        });
        let reach = std::rc::Rc::new(Reach {
            scripts: own.chain(cross).collect(),
            unread,
        });
        memo.replace(Memo {
            of: Some((p.script, p.root.clone())),
            reach: reach.clone(),
            values: HashMap::new(),
        });
        reach
    }

    /// The values that `name` can have for `p`: in the script that is read,
    /// in the others of the project, in those of the root project, and in the
    /// property files.
    fn values(&self, p: &Project, name: &str) -> std::rc::Rc<Values> {
        let reach = self.reach_of(p);
        let at = self.at.get().unwrap_or(p.script);
        let key = (at, name.to_string());
        let memo = self.memo_of(p);
        if let Some(known) = memo.borrow().values.get(&key) {
            return known.clone();
        }
        let found = std::rc::Rc::new(self.find_values(p, name, at, &reach));
        memo.borrow_mut().values.insert(key, found.clone());
        found
    }

    fn find_values(&self, p: &Project, name: &str, at: usize, reach: &Reach) -> Values {
        // Of `map.key` also what may be any entry of the map.
        let any = name.split_once('.').map(|(map, _)| format!("{map}.*"));
        let add = |out: &mut Values, map: &HashMap<String, Values>, sometimes: bool| {
            if let Some(v) = map.get(name) {
                out.join(v);
                out.certain |= v.certain && !sometimes;
                if let Some(v) = any.as_ref().and_then(|any| map.get(any)) {
                    out.join(v);
                }
                return true;
            }
            false
        };
        let vars = |s: usize| self.scripts.get(s).map(|s| &s.facts.vars);
        let mut out = Values::default();
        // Which project the script is one of that reads it.
        let of_at = reach.scripts.iter().find(|r| r.script == at);
        let of_at = of_at.and_then(|r| self.projects.get(r.cross?)).unwrap_or(p);
        if let Some(own) = vars(at) {
            // A variable of the script alone comes before all properties.
            if !own.shared.contains_key(name) && add(&mut out, &own.own, false) && out.certain {
                return out;
            }
            if own.each.contains_key(name) {
                // What it gives this project comes first, and then what it
                // gives those around it, up to the one that it is of.
                let mut around = vec![p];
                if of_at.script != p.script {
                    let parents = self.parents(p).into_iter();
                    let parents = parents.filter_map(|i| self.projects.get(i));
                    around.extend(parents.take_while(|q| q.script != of_at.script));
                    around.push(of_at);
                }
                for one in around {
                    let given = self.given_to(one, of_at, own, name, any.as_deref(), false);
                    out.join(&given.values);
                    out.certain |= given.values.certain;
                    if given.values.certain && !given.read_before {
                        break;
                    }
                }
            } else {
                add(&mut out, &own.own, false);
            }
        }
        for r in reach.scripts.iter().filter(|r| r.script != at) {
            let Some(vars) = vars(r.script) else {
                continue;
            };
            let q = r.cross.and_then(|q| self.projects.get(q)).unwrap_or(p);
            let given = self.given_to(p, q, vars, name, any.as_deref(), r.sometimes);
            out.join(&given.values);
            out.certain |= given.values.certain;
            if r.cross.is_none() && !given.found {
                add(&mut out, &vars.shared, r.sometimes);
            }
        }
        if let Some(of_root) = self.of_root.get(&p.root) {
            add(&mut out, of_root, p.path != ":");
        }
        if out.certain {
            return out;
        }
        // The property file of the project itself, and that of the root, which
        // every project has as its own.
        let of_dir = |dir: &str| self.props.get(dir).and_then(|m| m.get(name).cloned());
        let mut property = of_dir(&p.dir).or_else(|| of_dir(&p.root));
        // Then what the parents have, nearest first.
        let mut of_parents: Vec<usize> = Vec::new();
        for i in self.parents(p) {
            if property.is_some() {
                break;
            }
            let Some(parent) = self.projects.get(i) else {
                continue;
            };
            for &(s, sometimes) in self.contexts.get(i).map_or(&[][..], Vec::as_slice) {
                of_parents.push(s);
                if let Some(vars) = vars(s)
                    && !vars.each.contains_key(name)
                {
                    add(&mut out, &vars.shared, sometimes);
                }
            }
            // What others set for the parent.
            for crosser in self.crossers.get(&p.root).into_iter().flatten() {
                let Some(q) = self.projects.get(crosser.project) else {
                    continue;
                };
                for &(s, sometimes) in &crosser.scripts {
                    if let Some(vars) = vars(s) {
                        let given = self.given_to(parent, q, vars, name, any.as_deref(), sometimes);
                        out.join(&given.values);
                        out.certain |= given.values.certain;
                    }
                }
            }
            if out.certain {
                return out;
            }
            property = self.projects.get(i).and_then(|q| of_dir(&q.dir));
        }
        // Of a folder in between that is no project.
        let property = property.or_else(|| {
            let chain = self.prop_chain(&p.dir, &p.root);
            chain.iter().find_map(|m| m.get(name).cloned())
        });
        if let Some(text) = property {
            let val = Val::Lit {
                text,
                interp: false,
            };
            let mut one = Values::default();
            one.all.push((val, 0));
            out.join(&one);
        } else if out.all.is_empty() {
            // A build that runs has it from somewhere: a script's own
            // variable, read where that is not seen.
            for s in (reach.scripts.iter().map(|r| r.script)).chain(of_parents) {
                if let Some(vars) = vars(s)
                    && add(&mut out, &vars.own, false)
                {
                    break;
                }
            }
        }
        out
    }

    /// What the assignments in a script of `q` give `p`, where some of them are
    /// for other projects.
    fn given_to(
        &self,
        p: &Project,
        q: &Project,
        vars: &Vars,
        name: &str,
        any: Option<&str>,
        sometimes: bool,
    ) -> Set {
        let mut out = Set::default();
        let mut last = 0;
        for (name, whole) in [(Some(name), true), (any, false)] {
            let Some(all) = name.and_then(|name| vars.each.get(name)) else {
                continue;
            };
            out.found |= whole;
            let known = self.spend(all.len());
            for one in all {
                let covers = match &one.to {
                    _ if !known => Some(false),
                    Some(spread) => self.covers(Some(q), p, spread),
                    None => (q.script == p.script).then_some(true),
                };
                let Some(sure) = covers else {
                    continue;
                };
                let sure = sure && !one.sometimes && !sometimes && whole;
                // Nothing read the last one before it.
                if sure && !one.same && (out.values.all.is_empty() || one.reads == last) {
                    out.values = Values::default();
                }
                if sure && !out.values.certain {
                    out.read_before = one.reads > 0;
                }
                out.values.add(&one.val, one.line);
                out.values.certain |= sure;
                last = one.reads;
            }
        }
        out
    }

    /// The projects that `p` is in, nearest first, and last the root.
    fn parents(&self, p: &Project) -> Vec<usize> {
        let mut out = Vec::new();
        let mut path = p.path.as_str();
        while let Some((before, last)) = path.rsplit_once(':') {
            if last.is_empty() || out.len() == MAX_PARENTS {
                break;
            }
            path = before;
            let of = if before.is_empty() { ":" } else { before };
            out.extend(self.by_path.get(&(p.root.clone(), of.to_string())));
        }
        out
    }

    fn lookup_var(&self, p: &Project, name: &str) -> Option<(String, bool)> {
        let values = self.values(p, name);
        let val = match &values.all[..] {
            [] => return None,
            [(one, _)] => one,
            all => {
                let mut picks = self.picks.borrow_mut();
                let picks = picks.as_mut()?;
                let at = match picks.iter().position(|(n, _, _)| n == name) {
                    Some(at) => at,
                    None => {
                        picks.push((name.to_string(), all.len(), 0));
                        picks.len() - 1
                    }
                };
                &all.get(picks.get(at)?.2)?.0
            }
        };
        match val {
            Val::Lit { text, interp } => Some((text.clone(), *interp)),
            Val::Ref(r) => Some((format!("${{{r}}}"), true)),
            Val::Computed(_) => None,
        }
    }

    /// What `read` gives for each way that the variables it reads can go.
    /// `None`: too many.
    fn each_way<T>(&self, mut read: impl FnMut() -> T) -> Option<Vec<T>> {
        let mut out = Vec::new();
        let mut picks: Vec<Pick> = Vec::new();
        loop {
            self.picks.replace(Some(picks));
            out.push(read());
            picks = self.picks.take().unwrap_or_default();
            // The next one, as a counter goes on from its last digit.
            while let Some((_, of, at)) = picks.last_mut() {
                *at += 1;
                if at < of {
                    break;
                }
                picks.pop();
            }
            if picks.is_empty() {
                return Some(out);
            }
            if out.len() == MAX_VARIANTS {
                return None;
            }
        }
    }

    fn catalog(&self, p: &Project, name: &str) -> Option<&Catalog> {
        p.catalogs.get(name).and_then(|&i| self.catalogs.get(i))
    }

    fn is_catalog_name(&self, p: &Project, name: &str) -> bool {
        self.catalog(p, name).is_some()
    }

    /// Expand `$x` / `${expr}` templates. Returns the text and the
    /// references that could not be expanded.
    fn expand(&self, p: &Project, text: &str, interp: bool, depth: usize) -> (String, Vec<String>) {
        if depth == 0 {
            self.budget.set(EXPANSION_BUDGET);
            self.cap_hit.set(false);
        }
        let mut out = String::new();
        let mut bad = Vec::new();
        let cs: Vec<char> = text.chars().collect();
        let mut i = 0usize;
        while let Some(&c) = cs.get(i) {
            if c == ESCAPED_DOLLAR {
                out.push('$');
                i += 1;
                continue;
            }
            if !(interp && c == '$') {
                out.push(c);
                i += 1;
                continue;
            }
            let mut known = None;
            let (expr, next) = if cs.get(i + 1) == Some(&'{') {
                let mut d = 0usize;
                let mut j = i + 1;
                while let Some(&e) = cs.get(j) {
                    if e == '{' {
                        d += 1;
                    } else if e == '}' {
                        d = d.saturating_sub(1);
                        if d == 0 {
                            break;
                        }
                    }
                    j += 1;
                }
                (
                    cs.get(i + 2..j.min(cs.len()))
                        .unwrap_or(&[])
                        .iter()
                        .collect::<String>(),
                    j + 1,
                )
            } else {
                let mut j = i + 1;
                while cs.get(j).is_some_and(|c| c.is_alphanumeric() || *c == '_') {
                    j += 1;
                }
                if j == i + 1 {
                    out.push('$');
                    i += 1;
                    continue;
                }
                // Groovy reads on after a dot: `$versions.a`.
                let mut end = j;
                while cs.get(end) == Some(&'.')
                    && cs
                        .get(end + 1)
                        .is_some_and(|c| c.is_alphabetic() || *c == '_')
                {
                    end += 2;
                    while cs
                        .get(end)
                        .is_some_and(|c| c.is_alphanumeric() || *c == '_')
                    {
                        end += 1;
                    }
                }
                let text = |to: usize| cs.get(i + 1..to).unwrap_or(&[]).iter().collect::<String>();
                if end > j && self.budget.get() > 0 {
                    known = self.resolve_expr(p, &text(end), depth);
                }
                match known {
                    Some(_) => (text(end), end),
                    None => (text(j), j),
                }
            };
            let left = self.budget.get();
            if left == 0 {
                self.cap_hit.set(true);
                bad.push(EXPANSION_CAP.to_string());
                break;
            }
            self.budget.set(left - 1);
            match known.or_else(|| self.resolve_expr(p, expr.trim(), depth)) {
                Some(v) if out.len() + v.len() > MAX_EXPANDED_LEN => {
                    bad.push(EXPANSION_CAP.to_string());
                    break;
                }
                Some(v) => out.push_str(&v),
                None => {
                    out.push_str("${");
                    out.push_str(&expr);
                    out.push('}');
                    bad.push(expr.trim().to_string());
                }
            }
            i = next;
        }
        if depth == 0 && self.cap_hit.get() && !bad.iter().any(|b| b == EXPANSION_CAP) {
            bad.push(EXPANSION_CAP.to_string());
        }
        (out, bad)
    }

    /// Statically resolve a template expression or identifier chain.
    fn resolve_expr(&self, p: &Project, expr: &str, depth: usize) -> Option<String> {
        if depth > self.limits.max_indirection {
            return None;
        }
        let e = expr
            .trim()
            .trim_end_matches(".get()")
            .trim_end_matches("!!")
            .trim();
        let entry = of_a_map(e);
        let e = entry.as_deref().unwrap_or(e);
        // `property("x")`, `extra["x"]`, `providers.gradleProperty("x")`, ...
        if let Some(key) = property_name(e) {
            if e.starts_with("rootProject.") {
                return self.resolve_expr(p, &format!("rootProject.{key}"), depth + 1);
            }
            let (v, interp) = self.lookup_var(p, key)?;
            let (s, bad) = self.expand(p, &v, interp, depth + 1);
            return bad.is_empty().then_some(s);
        }
        if !e
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.' || (c == '-' && entry.is_some()))
            || e.is_empty()
        {
            return None;
        }
        if self.in_path.get() {
            let plain = ["path", "absolutePath", "canonicalPath"]
                .iter()
                .fold(e, |e, part| {
                    (e.strip_suffix(part).and_then(|e| e.strip_suffix('.'))).unwrap_or(e)
                });
            match plain {
                "rootDir"
                | "project.rootDir"
                | "rootProject.rootDir"
                | "rootProject.projectDir" => {
                    return Some(format!("{SNAPSHOT}/{}", p.root));
                }
                "projectDir" | "project.projectDir" => {
                    return Some(format!("{SNAPSHOT}/{}", p.dir));
                }
                _ => {}
            }
        }
        // `rootProject.ext.x` is what the root project has.
        if let Some(rest) = e.strip_prefix("rootProject.")
            && let Some(root) = self.root_project(&p.root).filter(|r| r.script != p.script)
        {
            let before = self.at.replace(None);
            let found = self.resolve_expr(root, rest, depth + 1);
            self.at.set(before);
            return found;
        }
        let mut chain = e;
        for prefix in ["project.", "rootProject.", "ext.", "extra."] {
            chain = chain.strip_prefix(prefix).unwrap_or(chain);
        }
        if let Some((cat, rest)) = chain.split_once('.') {
            if let Some(alias) = rest.strip_prefix("versions.") {
                if let Some(c) = self.catalog(p, cat) {
                    return c
                        .versions
                        .get(&alias_key(alias))
                        .filter(|v| v.reason.is_none() || v.raw.ends_with("!!"))
                        .and_then(|v| as_text(&v.raw));
                }
            }
        }
        // A bare name no script or property defines may be a top-level
        // constant of build-logic Kotlin (`$coreModule`).
        let (v, interp) = self.lookup_var(p, chain).or_else(|| {
            (chain == e && !chain.contains('.'))
                .then(|| self.top_consts.get(chain).cloned().flatten())
                .flatten()
                .map(|v| (v, false))
        })?;
        let (s, bad) = self.expand(p, &v, interp, depth + 1);
        bad.is_empty().then_some(s)
    }

    fn resolve_val(&self, p: &Project, v: &Val) -> Result<String, String> {
        match v {
            Val::Lit { text, interp } => {
                let (s, bad) = self.expand(p, text, *interp, 0);
                if bad.is_empty() {
                    Ok(s)
                } else {
                    Err(format!("unresolved {}", bad.join(", ")))
                }
            }
            Val::Ref(r) => {
                self.budget.set(EXPANSION_BUDGET);
                self.cap_hit.set(false);
                let v = self.resolve_expr(p, r, 0);
                if self.cap_hit.get() {
                    return Err(format!("unresolved reference {r} ({EXPANSION_CAP})"));
                }
                v.ok_or_else(|| format!("unresolved reference {r}"))
            }
            Val::Computed(t) => Err(format!("computed expression {t}")),
        }
    }

    /// Accessor of a project for `projects.x.y`, loosely normalized.
    fn accessor_of(&self, pr: &Project) -> String {
        let mut segs: Vec<&str> = pr.path.split(':').filter(|s| !s.is_empty()).collect();
        if let Some(last) = segs.last_mut() {
            *last = &pr.name;
        }
        segs.iter().map(|s| loose(s)).collect::<Vec<_>>().join(".")
    }

    fn find_project(&self, from: &Project, path: &str) -> Option<usize> {
        let path = if path.starts_with(':') {
            path.to_string()
        } else if from.path == ":" {
            format!(":{path}")
        } else {
            format!("{}:{path}", from.path)
        };
        if let Some(&i) = self.by_path.get(&(from.root.clone(), path.clone())) {
            return Some(i);
        }
        let leaf = path.rsplit(':').next().unwrap_or("");
        match self
            .by_name
            .get(&(from.root.clone(), leaf.to_string()))
            .map(Vec::as_slice)
        {
            Some([i]) => Some(*i),
            _ => None,
        }
    }

    /// The project without a script that `path` names in the script of `from`.
    fn find_bare(&self, from: &Project, path: &str) -> Option<usize> {
        let whole = match path {
            path if path.starts_with(':') => path.to_string(),
            path if from.at == ":" => format!(":{path}"),
            path => format!("{}:{path}", from.at),
        };
        self.bare_at.get(&(from.root.clone(), whole)).copied()
    }

    /// The same by its accessor: `projects.a.b`.
    fn bare_by_accessor(&self, from: &Project, accessor: &str) -> Option<usize> {
        let of = |i: &usize| {
            let p = self.projects.get(*i);
            p.is_some_and(|p| p.root == from.root && self.accessor_of(p) == accessor)
        };
        self.bare_accessors
            .get(accessor)
            .and_then(|all| all.iter().copied().find(of))
    }

    /// The project that a dependency of `p` is one on. `None`: it is one on a
    /// project, and which is not known.
    fn depends_on(&self, p: &Project, n: &Notation) -> Option<Option<usize>> {
        let known = |i: &usize| self.projects.get(*i).is_some_and(|p| p.known && p.placed);
        match n {
            Notation::Project { target, bare, raw } => {
                let path = (raw.strip_prefix("project(\"")).and_then(|r| r.strip_suffix("\")"));
                // One that is found by the end of its path alone may be another.
                let is = |i: &usize| {
                    let Some(path) = path else {
                        return true;
                    };
                    let at = self.projects.get(*i).map(|p| p.at.as_str());
                    match path {
                        path if path.starts_with(':') => at == Some(path),
                        _ if !p.known => false,
                        path if p.at == ":" => at.and_then(|at| at.strip_prefix(':')) == Some(path),
                        path => at == Some(&format!("{}:{path}", p.at)),
                    }
                };
                match (target.filter(known).filter(is), bare.filter(known)) {
                    (Some(one), _) | (None, Some(one)) => Some(Some(one)),
                    (None, None) => None,
                }
            }
            // `project()` is the one itself.
            Notation::Coord { raw, .. }
                if raw.starts_with("project(") && !raw.starts_with("project()") =>
            {
                None
            }
            Notation::Coord { .. } => Some(None),
        }
    }

    /// What one declaration names, with its versions. Where a variable can have
    /// several values, the version has each of them.
    fn notations(
        &self,
        p: &Project,
        d: &RawGradleDep,
        scope: Scope,
        notes: &mut Vec<(DiagCode, String)>,
    ) -> Vec<(Notation, Scope)> {
        let mut first = None;
        let ways = self.each_way(|| {
            let mut notes = Vec::new();
            let ns = self.notations_once(p, d, scope, &mut notes);
            first.get_or_insert(notes);
            ns
        });
        let mut ns = match ways.and_then(one_of_all) {
            Some(ns) => {
                notes.extend(first.unwrap_or_default());
                ns
            }
            None => self.notations_once(p, d, scope, notes),
        };
        for (n, _) in &mut ns {
            if let Notation::Coord { version, .. } = n {
                *version = with_closure(version.take(), &d.args);
            }
        }
        ns
    }

    fn notations_once(
        &self,
        p: &Project,
        d: &RawGradleDep,
        scope: Scope,
        notes: &mut Vec<(DiagCode, String)>,
    ) -> Vec<(Notation, Scope)> {
        let mut ns: Vec<(Notation, Scope)> = Vec::new();
        if let Some(lists) = in_lists(&d.args) {
            for args in lists {
                // A list in a list is not read.
                self.notations_of(p, &args, scope, &mut ns, notes);
            }
            return ns;
        }
        self.notations_of(p, &d.args, scope, &mut ns, notes);
        ns
    }

    fn notations_of(
        &self,
        p: &Project,
        args: &[Vec<Tok>],
        scope: Scope,
        ns: &mut Vec<(Notation, Scope)>,
        notes: &mut Vec<(DiagCode, String)>,
    ) {
        let is_map = args.first().is_some_and(|a| {
            matches!(a.as_slice(), [k, sep, ..] if k.kind == Kind::Ident && (sep.is_p(':') || sep.is_p('=')))
        });
        if is_map {
            if let Some(n) = self.map_notation(p, args) {
                ns.push((n, scope));
            }
        } else {
            for a in args {
                // Kotlin named / trailing lambda args are not notations.
                if a.first().is_some_and(|t| t.is_p('{')) {
                    continue;
                }
                self.interpret(p, a, scope, 0, ns, notes);
            }
        }
    }

    /// The package that an expression of a rule names: `libs.x.get()`.
    fn package_of(&self, p: &Project, expr: &[Tok]) -> Option<Package> {
        let mut e = expr;
        while let [rest @ .., dot, call, open, close] = e
            && dot.is_p('.')
            && ["get", "toString"].contains(&call.text.as_str())
            && open.is_p('(')
            && close.is_p(')')
        {
            e = rest;
        }
        let mut ns = Vec::new();
        self.interpret(p, e, Scope::Compile, 0, &mut ns, &mut Vec::new());
        match &ns[..] {
            [(n, _)] => coordinate(n).map(|(group, name, _)| Package {
                group: Some(group),
                name: Some(name),
            }),
            _ => None,
        }
    }

    /// What `useVersion` puts there, in each way that its argument can go.
    fn versions(&self, p: &Project, arg: &[Tok]) -> String {
        let val = val_of(arg);
        let ways = self.each_way(|| self.resolve_val(p, &val));
        let texts: Option<Vec<String>> =
            ways.and_then(|ways| ways.into_iter().map(Result::ok).collect());
        texts.map_or("force=?".to_string(), |texts| {
            let texts: BTreeSet<String> = texts.into_iter().collect();
            let raws = texts.iter().map(|v| format!("force={v}"));
            raws.collect::<Vec<_>>().join(WAYS)
        })
    }

    /// The versions that the resolution strategies force.
    fn pins(&self, p: &Project, all: &[(usize, &Strategy, bool)], of: &Configurations) -> Vec<Pin> {
        let mut out: Vec<Pin> = Vec::new();
        // Of those that always hold, the last one of a script counts.
        let mut last: Last<'_> = HashMap::new();
        let mut rows: HashMap<(usize, Option<&str>, bool), usize> = HashMap::new();
        for (closure, (script, s, sometimes)) in all.iter().enumerate() {
            self.at.set(Some(*script));
            let on = if s.buildscript {
                Some(Paths::buildscript())
            } else if s.later {
                Some(Paths::later())
            } else {
                s.only.as_ref().map(|name| {
                    if s.declared {
                        of.paths(name, false, None)
                    } else {
                        of.only(name)
                    }
                })
            };
            let at = (self.scripts.get(*script)).map(|sc| (sc.file.path.clone(), s.line));
            let pin = |group, name, raw, sometimes| Pin {
                group,
                name,
                raw,
                on: on.clone(),
                sometimes,
                by_rule: false,
                when: None,
                closure,
                row: None,
                at: at.clone(),
            };
            let sometimes = *sometimes || s.sometimes;
            let free = || pin(None, None, "force=?".to_string(), true);
            match &s.rule {
                StrategyRule::Free(None) => out.push(free()),
                StrategyRule::Free(Some(of)) => {
                    out.extend(of.iter().map(|one| {
                        let (group, name) = (one.group.clone(), one.name.clone());
                        pin(group, name, "force=?".to_string(), true)
                    }));
                }
                StrategyRule::Force(args) => {
                    let args: Vec<&[Tok]> = args.iter().flat_map(|a| in_a_list(a)).collect();
                    for arg in args {
                        let ways = self.each_way(|| {
                            let mut ns = Vec::new();
                            self.interpret(p, arg, Scope::Compile, 0, &mut ns, &mut Vec::new());
                            ns
                        });
                        let ns = ways.and_then(one_of_all).unwrap_or_default();
                        let coord = match &ns[..] {
                            [(n, _)] => coordinate(n),
                            _ => None,
                        };
                        let pin = match coord {
                            Some((group, name, Some(v))) => {
                                let raws = v.raw.split(WAYS).map(|raw| format!("force={raw}"));
                                let raw = raws.collect::<Vec<_>>().join(WAYS);
                                pin(Some(group), Some(name), raw, sometimes)
                            }
                            _ => match Package::of_text(arg) {
                                Some(one) => pin(one.group, one.name, "force=?".to_string(), true),
                                None => free(),
                            },
                        };
                        replace_last(&mut out, &mut last, *script, s, pin);
                    }
                }
                StrategyRule::Steps(steps) => {
                    let row = (*script, s.only.as_deref(), s.later);
                    let next = rows.len();
                    let row = *rows.entry(row).or_insert(next);
                    for step in steps {
                        let raw = match &step.does {
                            Does::Open => "force=?".to_string(),
                            Does::Version(arg) => self.versions(p, arg),
                        };
                        // One that is not known may be any.
                        let Some(when) = step.when.named(&|expr| self.package_of(p, expr)) else {
                            out.push(free());
                            continue;
                        };
                        let (group, name) = when.only();
                        let one = |t: Option<&str>| t.map(str::to_string);
                        let holds = match (group, name) {
                            (Some(g), Some(n)) => when.holds(g, n),
                            _ => Holds::Yes,
                        };
                        if holds == Holds::No {
                            continue;
                        }
                        let by_rule = matches!(step.does, Does::Version(_));
                        let sometimes = sometimes || !by_rule || holds != Holds::Yes;
                        let mut pin = pin(one(group), one(name), raw, sometimes);
                        pin.when = Some(when);
                        pin.by_rule = by_rule;
                        pin.row = (!s.late && !s.buildscript).then_some(row);
                        if let Some((_, line)) = &mut pin.at {
                            *line = step.line;
                        }
                        out.push(pin);
                    }
                }
            }
        }
        self.at.set(None);
        out.dedup();
        out
    }

    /// Whether a plugin gives each version by a rule of its own:
    /// `io.spring.dependency-management`, which Spring Boot 1 applies too.
    fn manages(&self, p: &Project, by: &PluginName) -> bool {
        let of_a_catalog = |chain: &[String]| match chain {
            [catalog, _, rest @ ..] => {
                let plugins = self.catalog(p, catalog).map(|c| &c.plugins);
                let plugin = plugins.and_then(|all| all.get(&alias_key(&rest.join("."))));
                plugin.map(|plugin| plugin.id.clone())
            }
            _ => None,
        };
        let id = match by {
            PluginName::Id(id) => Some(id.clone()),
            PluginName::Alias(chain) => of_a_catalog(chain),
            PluginName::Unread => None,
        };
        match id.as_deref() {
            Some("io.spring.dependency-management" | "spring-boot") => true,
            Some("org.springframework.boot") => *self.old_boot.get_or_init(|| self.has_old_boot(p)),
            _ => false,
        }
    }

    /// Whether some script names version 1 of the plugin of Spring Boot.
    fn has_old_boot(&self, p: &Project) -> bool {
        const PLUGIN: &str = "org.springframework.boot";
        let old = |v: &str| v.starts_with("1.") || v.starts_with("0.");
        let of_catalogs = self.catalogs.iter().any(|c| {
            let plugins = c.plugins.values().filter(|pl| pl.id == PLUGIN);
            let libs = (c.libs.values()).filter(|l| l.artifact == "spring-boot-gradle-plugin");
            (plugins.filter_map(|pl| pl.version.as_ref()))
                .chain(libs.filter_map(|l| l.version.as_ref()))
                .any(|v| old(&v.raw))
        });
        let of_scripts = |f: &Facts| {
            let used = f.plugins.iter().filter(|u| u.id.as_deref() == Some(PLUGIN));
            let mut used = used.filter_map(|u| self.resolve_val(p, u.version.as_ref()?).ok());
            let declared = f.deps.iter().filter(|d| d.buildscript);
            used.any(|v| old(&v))
                || (declared.flat_map(|d| d.args.iter().flatten())).any(|t| {
                    let of = "org.springframework.boot:spring-boot-gradle-plugin:";
                    let version = t.text.strip_prefix(of).filter(|_| t.kind == Kind::Str);
                    version.is_some_and(|v| old(&self.expand(p, v, t.interp, 0).0))
                })
        };
        of_catalogs || self.scripts.iter().any(|s| of_scripts(&s.facts))
    }

    /// Whether a declaration is one of an enforced platform, whose versions
    /// replace all others: by its word, or by a name or a call that may stand
    /// for one.
    fn is_enforced(&self, p: &Project, d: &RawGradleDep) -> bool {
        if !self.enforces {
            return false;
        }
        const KNOWN: &[&str] = &[
            "platform",
            "project",
            "projects",
            "kotlin",
            "testFixtures",
            "variantOf",
            "dependencies",
            "files",
            "fileTree",
            "gradleApi",
            "localGroovy",
            "gradleTestKit",
            "sourceSets",
            "configurations",
            "group",
            "name",
            "npm",
        ];
        let named = |arg: &Vec<Tok>| {
            let Some(first) = arg.first().filter(|t| t.kind == Kind::Ident) else {
                return false;
            };
            if KNOWN.contains(&first.text.as_str()) || self.is_catalog_name(p, &first.text) {
                return false;
            }
            if arg.iter().any(|t| t.is_p('(')) {
                return true;
            }
            let chain: String = arg.iter().map(|t| t.text.as_str()).collect();
            let values = self.values(p, &chain);
            values.all.iter().any(|(val, _)| match val {
                Val::Computed(text) => text.contains("enforcedPlatform") || !text.contains(':'),
                Val::Ref(_) => true,
                Val::Lit { .. } => false,
            })
        };
        d.args.iter().flatten().any(is_enforcing)
            || (self.enforces_by_name && d.args.iter().any(named))
    }

    /// Find the projects from which what depends on them gets an enforced
    /// platform.
    fn index_enforced(&mut self) {
        self.enforces = self.scripts.iter().any(|s| s.facts.enforces);
        self.enforces_by_name = (self.scripts.iter()).any(|s| s.facts.enforces_by_name);
        self.passes = vec![false; self.projects.len()];
        if !self.enforces {
            return;
        }
        let mut left = MAX_BESIDE;
        // For each project those that depend on it, and those that are found.
        let mut users: Vec<Vec<usize>> = vec![Vec::new(); self.projects.len()];
        let mut found: Vec<usize> = Vec::new();
        // Those that depend on one that is not known.
        let mut of_any: Vec<usize> = Vec::new();
        for (i, p) in self.projects.iter().enumerate() {
            for r in &self.reach_of(p).scripts {
                let q = r.cross.and_then(|q| self.projects.get(q)).unwrap_or(p);
                let Some(sc) = self.scripts.get(r.script) else {
                    continue;
                };
                let Some(rest) = left.checked_sub(1 + sc.facts.deps.len()) else {
                    // Too many to look at: any may pass one on.
                    self.passes = vec![true; self.projects.len()];
                    return;
                };
                left = rest;
                let deps = sc.facts.deps.iter().filter(|d| match (&d.spread, r.cross) {
                    (None, cross) => cross.is_none(),
                    (spread, _) => self.is_for(q, p, spread.as_ref()).is_some(),
                });
                self.at.set(Some(r.script));
                for d in deps {
                    let on = Configurations::default().paths(&d.config, d.buildscript, None);
                    if !on.is_passed_on() {
                        continue;
                    }
                    if self.is_enforced(p, d) {
                        found.push(i);
                    }
                    let reads = if d.of_the_script { q } else { p };
                    for (n, _) in self.notations(reads, d, Scope::Compile, &mut Vec::new()) {
                        match self.depends_on(p, &n) {
                            Some(Some(target)) => {
                                users.get_mut(target).into_iter().for_each(|of| of.push(i));
                            }
                            Some(None) => {}
                            None => of_any.push(i),
                        }
                    }
                }
                self.at.set(None);
            }
        }
        // From one to the next that depends on it.
        let mut passes = self.passes.clone();
        let build = |i: &usize| self.projects.get(*i).map(|p| p.build.as_str());
        let with: HashSet<Option<&str>> = found.iter().map(build).collect();
        of_any.retain(|i| with.contains(&build(i)));
        found.append(&mut of_any);
        while let Some(i) = found.pop() {
            if let Some(one) = passes.get_mut(i).filter(|one| !**one) {
                *one = true;
                found.extend(users.get(i).into_iter().flatten());
            }
        }
        self.passes = passes;
    }

    /// The groups that the scripts and the property files give projects. `None`:
    /// one of them is not read.
    fn groups(&self) -> Option<BTreeSet<String>> {
        let files = self.props.values().filter_map(|all| all.get("group"));
        let mut out: BTreeSet<String> = files.cloned().collect();
        let of_script: HashMap<usize, &Project> =
            self.projects.iter().map(|p| (p.script, p)).collect();
        for (i, sc) in self.scripts.iter().enumerate() {
            let p = of_script.get(&i).copied();
            let p = p.or_else(|| self.root_project(&self.build_root(&sc.file.path)));
            for val in &sc.facts.groups {
                out.insert(self.resolve_val(p?, val).ok()?);
            }
        }
        out.remove("");
        Some(out)
    }

    /// Find which builds are run together, and the names of their projects.
    fn index_composed(&mut self) {
        let builds: BTreeSet<&str> = self.projects.iter().map(|p| p.build.as_str()).collect();
        let mut group: HashMap<&str, usize> = HashMap::new();
        for (k, build) in builds.iter().enumerate() {
            group.insert(build, k);
        }
        // `buildSrc` is run with all that its build is run with.
        let is_apart = |build: &str| basename(build) == "buildSrc";
        for one in builds.iter().filter(|b| is_apart(b)) {
            let of = one.strip_suffix("buildSrc").unwrap_or(one);
            if let Some(&to) = group.get(of.trim_end_matches('/')) {
                group.insert(one, to);
            }
        }
        for (dir, script) in &self.settings {
            let Some(f) = self.scripts.get(*script).map(|s| &s.facts) else {
                continue;
            };
            let included = f.include_builds.iter().filter_map(|b| join(dir, b));
            let mut with: BTreeSet<&str> = included
                .filter_map(|b| builds.get(b.as_str()).copied())
                .collect();
            if f.include_unread {
                with.extend(builds.iter().filter(|b| under(b, dir) && *b != dir));
            }
            for one in with {
                let (Some(&to), Some(&from)) = (group.get(dir.as_str()), group.get(one)) else {
                    continue;
                };
                for of in group.values_mut().filter(|of| **of == from) {
                    *of = to;
                }
            }
        }
        // The projects of `buildSrc` itself take the place of no package.
        let mut names: HashMap<usize, (BTreeSet<&str>, Composed)> = HashMap::new();
        for p in self.projects.iter().filter(|p| !is_apart(&p.build)) {
            if let Some(of) = group.get(p.build.as_str()) {
                let (builds, of) = names.entry(*of).or_default();
                builds.insert(&p.build);
                let root = self.layouts.get(&p.root);
                match &p.called {
                    Some(name) => {
                        of.names.insert(name.clone());
                        of.roots.extend((p.at == ":").then(|| name.clone()));
                    }
                    // One that no settings name, or that of the folder that the
                    // repository is in.
                    None if p.name == SOME => {}
                    None if p.at == ":" && !root.is_some_and(|l| l.root_unread) => {}
                    None => of.unread = true,
                }
            }
        }
        // Their own projects too, once there is another build.
        let mut groups: Option<Option<BTreeSet<String>>> = None;
        let names: HashMap<usize, std::sync::Arc<Composed>> = names
            .into_iter()
            .filter(|(_, (builds, _))| builds.len() > 1)
            .map(|(of, (_, mut all))| {
                if all.unread {
                    all.groups = groups.get_or_insert_with(|| self.groups()).clone();
                }
                (of, std::sync::Arc::new(all))
            })
            .collect();
        self.composed = group
            .iter()
            .filter_map(|(build, of)| Some(((*build).to_string(), names.get(of)?.clone())))
            .collect();
    }

    /// All that the scripts of the build say of the versions of `p`, with at
    /// most `left` statements of other scripts than its own.
    fn said(&self, p: &Project, left: &mut usize) -> Said {
        let reach = self.reach_of(p);
        let mut out = Said::default();
        let mut deps: Vec<(usize, &Project, &RawGradleDep, bool, bool)> = Vec::new();
        let mut strategies: Vec<(usize, &Strategy, bool)> = Vec::new();
        let mut unread = reach.unread || p.perhaps;
        // Where anything can hold, whatever the package is.
        let mut open: Vec<Option<Paths>> = Vec::new();
        let mut platforms: Vec<(Paths, Vec<String>)> = Vec::new();
        for r in &reach.scripts {
            let Some(sc) = self.scripts.get(r.script) else {
                continue;
            };
            let q = r.cross.and_then(|q| self.projects.get(q)).unwrap_or(p);
            let counts = |spread: &Option<Spread>| {
                let certain = self.is_for(q, p, spread.as_ref())?;
                Some(r.sometimes || !certain)
            };
            let runs = |given: &[Pred]| self.runs_in(q, given);
            let f = &sc.facts;
            let of_plugins = (f.plugged.iter()).filter(|a| self.manages(p, &a.by));
            let of_plugins = of_plugins.map(|a| &a.spread);
            if (of_plugins.chain(&f.managed)).any(|sp| counts(sp).is_some()) && open.is_empty() {
                open.push(None);
            }
            out.configurations.fixtures |= f.applied.iter().any(|id| id == "java-test-fixtures")
                || f.deps.iter().any(|d| d.config.starts_with("testFixtures"));
            let other = r.script != p.script;
            let of = if r.cross.is_some() {
                &f.vars.cross
            } else {
                &f.vars.shared
            };
            let read = match r.cross {
                Some(_) => f.for_others.iter().map(Vec::len).sum(),
                None => f.deps.len() + f.constraints.len() + f.strategies.len(),
            };
            // What is shared is read again for every project.
            let read = read + of.len() + f.extends.pairs.len() + f.extends.made.len();
            if other && read >= *left {
                unread = true;
                break;
            }
            if other {
                *left -= read + 1;
                out.elsewhere.extend(of.keys().cloned());
            }
            let [of_deps, of_constraints, of_strategies] = match r.cross {
                Some(_) => f.for_others.clone(),
                None => [&f.deps.len(), &f.constraints.len(), &f.strategies.len()]
                    .map(|n| (0..*n).collect()),
            };
            for (all, of, dependency) in [
                (&f.deps, of_deps, true),
                (&f.constraints, of_constraints, false),
            ] {
                let of = of.into_iter().filter_map(|k| all.get(k));
                for d in of.filter(|d| runs(&d.given)) {
                    if let Some(sometimes) = counts(&d.spread) {
                        deps.push((r.script, q, d, dependency, sometimes));
                    }
                }
            }
            for s in of_strategies
                .into_iter()
                .filter_map(|k| f.strategies.get(k))
                .filter(|s| runs(&s.given))
            {
                let run = s
                    .run_for
                    .as_ref()
                    .map_or(Some(true), |sp| self.any_of(q, sp));
                if let Some((sometimes, run)) = counts(&s.spread).zip(run) {
                    let sometimes = sometimes || !run;
                    // Each package and each step of a rule is one more.
                    let more = match &s.rule {
                        StrategyRule::Free(Some(of)) => of.len(),
                        StrategyRule::Steps(steps) => steps.len(),
                        _ => 0,
                    };
                    if more > 0 {
                        let Some(rest) = left.checked_sub(more) else {
                            unread = true;
                            break;
                        };
                        *left = rest;
                    }
                    strategies.push((r.script, s, sometimes));
                }
            }
            if r.cross.is_none() || !f.extends.made.is_empty() || !f.extends.pairs.is_empty() {
                (out.configurations).add(&f.extends, r.cross.is_none() && !r.sometimes);
            }
        }
        // Those of settings, for the projects of the build.
        let settings = self.settings.get(&p.root).copied();
        if let Some(sc) = settings.and_then(|s| self.scripts.get(s)) {
            // Neither is what they apply to a project.
            let applied = (sc.facts.apply_from.iter().map(|a| &a.spread))
                .chain(sc.facts.plugged.iter().map(|a| &a.spread));
            unread |= applied
                .flatten()
                .any(|sp| self.covers(None, p, sp).is_some());
            let mut all: Vec<(usize, &Script<'_>, bool)> =
                vec![(settings.unwrap_or_default(), sc, false)];
            // The scripts that they are applied to can configure projects too.
            for a in sc.facts.apply_from.iter().filter(|a| a.spread.is_none()) {
                let root = self.root_project(&p.root).unwrap_or(p);
                match self.script_at(root, &a.from) {
                    Some(t) => {
                        let sc = self.scripts.get(t);
                        all.extend(sc.map(|sc| (t, sc, a.sometimes)));
                    }
                    None => unread = true,
                }
            }
            for (k, (script, sc, sometimes)) in all.into_iter().enumerate() {
                let [of_deps, of_constraints, _] = &sc.facts.for_others;
                unread |= k > 0
                    && (!of_deps.is_empty()
                        || !of_constraints.is_empty()
                        || sc.facts.plugged.iter().any(|a| a.spread.is_some())
                        || !sc.facts.apply_from.is_empty());
                for s in &sc.facts.strategies {
                    let covered = s.spread.as_ref().and_then(|sp| self.covers(None, p, sp));
                    if let Some(certain) = covered.filter(|_| *left > 0) {
                        *left -= 1;
                        strategies.push((script, s, !certain || sometimes));
                    }
                }
            }
        }
        if unread {
            // The build script of a project is its own.
            strategies.extend(Strategy::UNREAD.iter().map(|s| (p.script, s, true)));
        }
        let mut paths: HashMap<(&str, bool, Option<&str>), Paths> = HashMap::new();
        for (script, q, d, dependency, sometimes) in deps {
            self.at.set(Some(script));
            let on = paths
                .entry((&d.config, d.buildscript, d.place.as_deref()))
                .or_insert_with(|| {
                    (out.configurations).paths(&d.config, d.buildscript, d.place.as_deref())
                });
            let enforced = self.is_enforced(p, d);
            // Too many to tell them apart.
            if open.len() + platforms.len() > MAX_STATED_OPEN {
                open = vec![None];
                platforms.clear();
            }
            let mut reached = |on: &Paths| {
                let on = Some(on.clone());
                if !open.contains(&on) {
                    open.push(on);
                }
            };
            // What a platform of the script itself has is read with its facts.
            let own = |a: &Vec<Tok>| a.first().is_some_and(|t| t.is_id("enforcedPlatform"));
            let mut of_itself = None;
            let here = script == p.script && d.spread.is_none();
            if enforced && here && d.args.iter().any(own) {
                platforms.push((on.clone(), Vec::new()));
                of_itself = platforms.last_mut().map(|(_, names)| names);
            } else if enforced {
                reached(on);
            }
            let reads = if d.of_the_script { q } else { p };
            for (n, _) in self.notations(reads, d, Scope::Compile, &mut Vec::new()) {
                // What the project enforces holds for what depends on it too.
                let passed_on = match self.depends_on(p, &n) {
                    Some(Some(target)) => self.passes.get(target) == Some(&true),
                    Some(None) => false,
                    // One of its own build.
                    None => {
                        let mut all = self.projects.iter().zip(&self.passes);
                        all.any(|(q, passes)| *passes && q.build == p.build)
                    }
                };
                if passed_on {
                    reached(on);
                }
                let Some((group, name, version)) = coordinate(&n) else {
                    continue;
                };
                let package = maven_coord(&group, &name).name;
                if let Some(names) = &mut of_itself {
                    names.push(package.clone());
                }
                let stated = out.stated.entry(package).or_default();
                stated.push(Stated {
                    // An enforced platform is as strict as `strictly`.
                    raw: version.map(|v| v.raw.replace("force=", "strictly=")),
                    on: Some(on.clone()),
                    sometimes: d.sometimes || sometimes,
                    dependency,
                });
            }
        }
        let read = |strategies: &[(usize, &Strategy, bool)], of: &Configurations| {
            let mut pins = self.pins(p, strategies, of);
            pins.extend(open.iter().cloned().map(Pin::open));
            let mut pins = Pins::new(pins);
            pins.composed = self.composed.get(&p.build).cloned().unwrap_or_default();
            pins
        };
        out.pins = read(&strategies, &out.configurations);
        // Each package is held against every rule for more than one.
        let work = out.pins.weight().saturating_mul(out.stated.len());
        if work > *left {
            let any = [(p.script, &Strategy::UNREAD[0], true)];
            out.pins = read(&any, &out.configurations);
        } else if out.pins.wide.len() > 1 {
            *left -= work;
        }
        for (name, all) in &mut out.stated {
            all.extend(out.pins.of(name).iter().map(|pin| pin.stated()));
            // A platform says nothing of its own version but that.
            let others = platforms.iter().filter(|(_, own)| !own.contains(name));
            all.extend(others.map(|(on, _)| Pin::open(Some(on.clone())).stated()));
        }
        out
    }

    /// Interpret one argument expression of a dependency declaration.
    fn interpret(
        &self,
        p: &Project,
        expr: &[Tok],
        scope: Scope,
        depth: usize,
        out: &mut Vec<(Notation, Scope)>,
        notes: &mut Vec<(DiagCode, String)>,
    ) {
        if depth > self.limits.max_indirection || expr.is_empty() {
            return;
        }
        // Strip `project.dependencies.` / `dependencies.` qualifiers.
        let mut e = expr;
        while let [q, dot, rest @ ..] = e {
            if (q.is_id("project") || q.is_id("dependencies") || q.is_id("rootProject"))
                && dot.is_p('.')
                && rest.first().is_some_and(|t| t.kind == Kind::Ident)
            {
                e = rest;
            } else {
                break;
            }
        }
        let Some(head) = e.first() else {
            return;
        };
        if let Some(ns) = self.catalog_helper(p, e, notes) {
            out.extend(ns.into_iter().map(|n| (n, scope)));
            return;
        }
        let call_inner = || -> Option<Vec<Vec<Tok>>> {
            if !e.get(1)?.is_p('(') {
                return None;
            }
            let m = matching(e);
            let close = *m.get(1)?;
            if close == NO_MATCH {
                return None;
            }
            Some(split_commas(e.get(2..close)?))
        };
        // The closure of the call itself: `platform("g:a:1.5") { ... }`.
        let own_closure = || -> Option<Vec<Vec<Tok>>> {
            let close = *matching(e).get(1).filter(|close| **close != NO_MATCH)?;
            let after = e.get(close + 1..)?;
            after.first()?.is_p('{').then(|| vec![after.to_vec()])
        };
        let with_own_closure = |added: &mut [(Notation, Scope)]| {
            let Some(closure) = own_closure() else {
                return;
            };
            for (n, _) in added {
                if let Notation::Coord { version, .. } = n {
                    *version = with_closure(version.take(), &closure);
                }
            }
        };
        if head.kind == Kind::Str {
            if e.len() > 1 {
                out.push(match concatenated(e) {
                    Some(text) => (self.string_notation(p, &text), scope),
                    None => (self.computed(e), scope),
                });
                return;
            }
            out.push((self.string_notation(p, head), scope));
            return;
        }
        if head.kind != Kind::Ident {
            out.push((self.computed(e), scope));
            return;
        }
        match head.text.as_str() {
            "platform" | "enforcedPlatform" => {
                if let Some(inner) = call_inner().and_then(|a| a.into_iter().next()) {
                    let from = out.len();
                    self.interpret(p, &inner, Scope::Import, depth + 1, out, notes);
                    // An enforced platform's version wins over a higher one.
                    let enforced = head.text == "enforcedPlatform";
                    for (n, _) in out.iter_mut().skip(from).filter(|_| enforced) {
                        if let Notation::Coord {
                            version: Some(v), ..
                        } = n
                            && !v.raw.contains('=')
                        {
                            v.raw = format!("force={}", v.raw);
                        }
                    }
                    with_own_closure(out.get_mut(from..).unwrap_or_default());
                }
            }
            "testFixtures" | "variantOf" => {
                if let Some(inner) = call_inner().and_then(|a| a.into_iter().next()) {
                    let from = out.len();
                    self.interpret(p, &inner, scope, depth + 1, out, notes);
                    with_own_closure(out.get_mut(from..).unwrap_or_default());
                }
            }
            "project" if e.get(1).is_some_and(|t| t.is_p('(')) => {
                let args = call_inner().unwrap_or_default();
                let path_tok = args.iter().find_map(|a| match a.as_slice() {
                    [s] if s.kind == Kind::Str => Some(s.clone()),
                    [k, sep, s]
                        if k.is_id("path")
                            && (sep.is_p(':') || sep.is_p('='))
                            && s.kind == Kind::Str =>
                    {
                        Some(s.clone())
                    }
                    _ => None,
                });
                let mut path = None;
                if let Some(t) = path_tok {
                    let (expanded, bad) = self.expand(p, &t.text, t.interp, 0);
                    if bad.is_empty() {
                        path = Some(expanded);
                    } else {
                        let raw = format!("project({:?})", t.text.replace(ESCAPED_DOLLAR, "$"));
                        out.push((
                            Notation::Coord {
                                group: String::new(),
                                artifact: raw.clone(),
                                version: None,
                                raw,
                                coord_reason: Some(format!(
                                    "project path needs evaluation: {}",
                                    bad.iter()
                                        .map(|b| format!("${{{b}}}"))
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                )),
                                source: DepSource::Declared,
                            },
                            scope,
                        ));
                        return;
                    }
                }
                match path {
                    Some(path) => out.push((
                        Notation::Project {
                            target: self.find_project(p, &path),
                            bare: self.find_bare(p, &path),
                            raw: format!("project({path:?})"),
                        },
                        scope,
                    )),
                    None => out.push((self.computed(e), scope)),
                }
            }
            "kotlin" if e.get(1).is_some_and(|t| t.is_p('(')) => {
                let args = call_inner().unwrap_or_default();
                let strs: Vec<&Tok> = args
                    .iter()
                    .filter_map(|a| match a.as_slice() {
                        [s] if s.kind == Kind::Str => Some(s),
                        _ => None,
                    })
                    .collect();
                match strs.as_slice() {
                    [m, rest @ ..] => {
                        let version = rest.first().map(|v| {
                            let (s, bad) = self.expand(p, &v.text, v.interp, 0);
                            let (c, reason) = version_constraint(&s);
                            Versioned {
                                raw: if bad.is_empty() {
                                    c.raw
                                } else {
                                    v.text.clone()
                                },
                                reason: if bad.is_empty() {
                                    reason
                                } else {
                                    Some(format!("unresolved {}", bad.join(", ")))
                                },
                            }
                        });
                        out.push((
                            Notation::Coord {
                                group: "org.jetbrains.kotlin".into(),
                                artifact: format!("kotlin-{}", m.text),
                                version,
                                raw: format!("kotlin({:?})", m.text),
                                coord_reason: None,
                                source: DepSource::Declared,
                            },
                            scope,
                        ));
                    }
                    [] => out.push((self.computed(e), scope)),
                }
            }
            "files" | "fileTree" | "gradleApi" | "gradleTestKit" | "localGroovy" | "zipTree"
            | "layout" | "sourceSets" | "configurations" | "components" | "npm" => {}
            "projects" if e.get(1).is_some_and(|t| t.is_p('.')) => {
                let chain = ident_chain(e.get(2..).unwrap_or(&[]));
                let want = chain
                    .iter()
                    .filter(|s| !matches!(s.as_str(), "dependencyProject" | "get"))
                    .map(|s| loose(s))
                    .collect::<Vec<_>>()
                    .join(".");
                let unique = |m: &HashMap<(String, String), Vec<usize>>, k: String| match m
                    .get(&(p.root.clone(), k))
                    .map(Vec::as_slice)
                {
                    Some([i]) => Some(*i),
                    _ => None,
                };
                // Flat accessors for nested directories (custom settings
                // DSLs) fall back to a unique leaf name.
                let target = unique(&self.by_accessor, want.clone()).or_else(|| {
                    (chain.len() == 1)
                        .then(|| unique(&self.by_leaf, want.clone()))
                        .flatten()
                });
                out.push((
                    Notation::Project {
                        target,
                        bare: self.bare_by_accessor(p, &want),
                        raw: format!("projects.{}", chain.join(".")),
                    },
                    scope,
                ));
            }
            name if e.get(1).is_some_and(|t| t.is_p('.')) && self.is_catalog_name(p, name) => {
                let Some(cat) = self.catalog(p, name) else {
                    return;
                };
                let mut chain = ident_chain(e.get(2..).unwrap_or(&[]));
                while chain
                    .last()
                    .is_some_and(|s| matches!(s.as_str(), "get" | "asProvider"))
                {
                    chain.pop();
                }
                let raw = format!("{name}.{}", chain.join("."));
                match chain.first().map(String::as_str) {
                    Some("bundles") => {
                        let key = alias_key(&chain.get(1..).unwrap_or(&[]).join("."));
                        match cat.bundles.get(&key) {
                            Some(members) => {
                                for m in members {
                                    match cat.libs.get(m) {
                                        Some(l) => out.push((catalog_coord(l, &raw), scope)),
                                        None => notes.push((
                                            DiagCode::UnknownCatalogAlias,
                                            format!("bundle {raw} names unknown library {m:?}"),
                                        )),
                                    }
                                }
                            }
                            None => {
                                notes.push((
                                    DiagCode::UnknownCatalogAlias,
                                    format!("{raw} is not a bundle of catalog {name}"),
                                ));
                                out.push((unknown_alias(&raw), scope));
                            }
                        }
                    }
                    Some("versions") => {}
                    Some("plugins") => {
                        let key = alias_key(&chain.get(1..).unwrap_or(&[]).join("."));
                        if let Some(pl) = cat.plugins.get(&key) {
                            out.push((
                                plugin_coord(
                                    &pl.id,
                                    pl.version.clone(),
                                    &raw,
                                    DepSource::VersionCatalog,
                                ),
                                scope,
                            ));
                        }
                    }
                    _ => {
                        let key = alias_key(&chain.join("."));
                        match cat.libs.get(&key) {
                            Some(l) => out.push((catalog_coord(l, &raw), scope)),
                            None => {
                                notes.push((
                                    DiagCode::UnknownCatalogAlias,
                                    format!("{raw} is not in catalog {name}"),
                                ));
                                out.push((unknown_alias(&raw), scope));
                            }
                        }
                    }
                }
            }
            _ => {
                // Map notation inside one expression is handled by the
                // caller; non-coordinate file collections are skipped.
                let t = text_of(e);
                if t.ends_with(".output") || t.ends_with(".outputs") || t.contains("sourceSets") {
                    return;
                }
                // `libraries.a` with `ext.libraries = [a: "g:a:1.5"]`.
                if e.iter().all(|t| t.kind == Kind::Ident || t.is_p('.')) {
                    self.budget.set(EXPANSION_BUDGET);
                    self.cap_hit.set(false);
                    let text = self.resolve_expr(p, &t, 0).filter(|v| v.contains(':'));
                    if let Some(text) = text {
                        let text = Tok {
                            text,
                            kind: Kind::Str,
                            interp: false,
                            line: head.line,
                        };
                        out.push((self.string_notation(p, &text), scope));
                        return;
                    }
                }
                out.push((self.computed(e), scope));
            }
        }
    }

    /// `helper("alias")` where `"alias"` names an entry of the catalog:
    /// repo-defined lookups such as `library("x")`, `dependencyFromLibs("x")`
    /// or `libs.findLibrary("x").get()`. A guess, so it is noted.
    fn catalog_helper(
        &self,
        p: &Project,
        e: &[Tok],
        notes: &mut Vec<(DiagCode, String)>,
    ) -> Option<Vec<Notation>> {
        const NOT_HELPERS: &[&str] = &[
            "project",
            "kotlin",
            "platform",
            "enforcedPlatform",
            "testFixtures",
            "files",
            "fileTree",
            "npm",
            "add",
        ];
        let j = (0..e.len()).find(|&j| {
            e.get(j).is_some_and(|t| t.kind == Kind::Ident)
                && e.get(j + 1).is_some_and(|t| t.is_p('('))
                && e.get(j + 2).is_some_and(|t| t.kind == Kind::Str)
                && e.get(j + 3).is_some_and(|t| t.is_p(')'))
        })?;
        let callee = e.get(j)?;
        let alias = e.get(j + 2)?;
        if NOT_HELPERS.contains(&callee.text.as_str()) || alias.text.contains('$') {
            return None;
        }
        let qualifier_ok = e
            .get(..j)?
            .iter()
            .all(|t| t.kind == Kind::Ident || t.is_p('.'));
        let tail_ok = e
            .get(j + 4..)?
            .iter()
            .all(|t| t.is_p('.') || t.is_p('(') || t.is_p(')') || t.is_p('!') || t.is_id("get"));
        if !qualifier_ok || !tail_ok {
            return None;
        }
        let cat_name = e
            .first()
            .filter(|t| j > 0 && self.is_catalog_name(p, &t.text))
            .map_or("libs", |t| t.text.as_str());
        let cat = self.catalog(p, cat_name)?;
        let key = alias_key(&alias.text);
        let raw = text_of(e);
        let found: Vec<Notation> = if callee.text.to_lowercase().contains("bundle") {
            cat.bundles
                .get(&key)?
                .iter()
                .filter_map(|m| cat.libs.get(m))
                .map(|l| catalog_coord(l, &raw))
                .collect()
        } else {
            vec![catalog_coord(cat.libs.get(&key)?, &raw)]
        };
        notes.push((
            DiagCode::UnevaluatedExpression,
            format!(
                "{raw}: read as catalog alias {:?} of {cat_name} through helper {}",
                alias.text, callee.text
            ),
        ));
        Some(found)
    }

    fn computed(&self, e: &[Tok]) -> Notation {
        let t = text_of(e);
        Notation::Coord {
            group: String::new(),
            artifact: t.clone(),
            version: None,
            raw: t.clone(),
            coord_reason: Some(format!("computed Gradle notation: {t}")),
            source: DepSource::Declared,
        }
    }

    /// `"g:a[:v[:classifier]][@ext]"`, with templates.
    fn string_notation(&self, p: &Project, s: &Tok) -> Notation {
        let parts = split_notation(&s.text);
        let mut exp: Vec<(String, Vec<String>)> = parts
            .iter()
            .map(|x| self.expand(p, x, s.interp, 0))
            .collect();
        if let Some(last) = exp.last_mut() {
            if let Some(i) = last.0.find('@') {
                last.0.truncate(i);
            }
        }
        let raw = s.text.replace(ESCAPED_DOLLAR, "$");
        // `group:artifact[:version[:classifier]][@ext]`: at most four parts.
        let (g, a) = match (exp.first(), exp.get(1)) {
            (Some(g), Some(a)) if exp.len() <= 4 => (g, a),
            _ => {
                return Notation::Coord {
                    group: String::new(),
                    artifact: raw.clone(),
                    version: None,
                    raw: raw.clone(),
                    coord_reason: Some(format!("not group:artifact notation: {raw:?}")),
                    source: DepSource::Declared,
                };
            }
        };
        let mut bad: Vec<String> = g.1.clone();
        bad.extend(a.1.iter().cloned());
        let coord_reason = (!bad.is_empty()).then(|| {
            format!(
                "group or artifact needs evaluation: {}",
                bad.iter()
                    .map(|b| format!("${{{b}}}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        });
        let version = exp.get(2).filter(|v| !v.0.is_empty()).map(|(v, vbad)| {
            if vbad.is_empty() {
                let (c, reason) = version_constraint(v);
                Versioned { raw: c.raw, reason }
            } else {
                Versioned {
                    raw: parts
                        .get(2)
                        .cloned()
                        .unwrap_or_default()
                        .replace(ESCAPED_DOLLAR, "$"),
                    reason: Some(format!(
                        "version needs evaluation: {}",
                        vbad.iter()
                            .map(|b| format!("${{{b}}}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )),
                }
            }
        });
        Notation::Coord {
            group: g.0.clone(),
            artifact: a.0.clone(),
            version,
            raw,
            coord_reason,
            source: DepSource::Declared,
        }
    }

    /// Map notation `group: 'g', name: 'a', version: 'v'` (Groovy `:`,
    /// Kotlin `=`), spread over the call's arguments.
    fn map_notation(&self, p: &Project, args: &[Vec<Tok>]) -> Option<Notation> {
        let mut fields: HashMap<String, &[Tok]> = HashMap::new();
        for a in args {
            if let [k, sep, v @ ..] = a.as_slice() {
                if k.kind == Kind::Ident && (sep.is_p(':') || sep.is_p('=')) {
                    fields.insert(k.text.clone(), v);
                }
            }
        }
        let name = fields.get("name")?;
        let get = |k: &str| -> Option<Result<String, String>> {
            fields.get(k).map(|v| self.resolve_val(p, &val_of(v)))
        };
        let g = get("group").unwrap_or(Ok(String::new()));
        let a = self.resolve_val(p, &val_of(name));
        let raw = args
            .iter()
            .map(|a| text_of(a))
            .collect::<Vec<_>>()
            .join(", ");
        let coord_reason = match (&g, &a) {
            (Ok(_), Ok(_)) => None,
            (Err(e), _) | (_, Err(e)) => Some(format!("map notation needs evaluation: {e}")),
        };
        let version = get("version").map(|v| match v {
            Ok(s) => {
                let (c, reason) = version_constraint(&s);
                // Only the text of a notation can end with `!!`; here that is
                // a part of the version.
                let raw = if c.raw.ends_with("!!") {
                    format!("require={}", c.raw)
                } else {
                    c.raw
                };
                Versioned { raw, reason }
            }
            Err(e) => Versioned {
                raw: fields
                    .get("version")
                    .map(|t| text_of(t))
                    .unwrap_or_default(),
                reason: Some(e),
            },
        });
        Some(Notation::Coord {
            group: g.clone().unwrap_or_default(),
            artifact: a.clone().unwrap_or_else(|_| text_of(name)),
            version,
            raw,
            coord_reason,
            source: DepSource::Declared,
        })
    }

    /// Effective group / version for `p`, with the reason a value could
    /// not be found when a computed one was in the way.
    fn coordinate_of(&self, p: &Project) -> (Option<String>, Option<String>, Vec<String>) {
        let mut notes = Vec::new();
        let script = self.scripts.get(p.script);
        let facts = script.map(|s| &s.facts);
        let root = self.root_project(&p.root);
        let root_facts = root
            .and_then(|r| self.scripts.get(r.script))
            .map(|s| &s.facts);
        let conventions = self.conventions_of(p.script);

        let mut pick = |label: &str, cands: Vec<Option<&(Val, u32)>>| -> Option<String> {
            for v in cands.into_iter().flatten() {
                match self.resolve_val(p, &v.0) {
                    Ok(s) if !s.is_empty() => return Some(s),
                    Ok(_) => {}
                    Err(e) => {
                        if label == "group" {
                            if let Some(g) = self.name_rule_group(p, &v.0) {
                                return Some(g);
                            }
                        }
                        notes.push(format!("{label} of {}: {e}", p.path));
                    }
                }
            }
            None
        };
        let conv_group: Vec<Option<&(Val, u32)>> = conventions
            .iter()
            .filter_map(|&c| self.scripts.get(c))
            .map(|s| s.facts.group.as_ref())
            .collect();
        let conv_version: Vec<Option<&(Val, u32)>> = conventions
            .iter()
            .filter_map(|&c| self.scripts.get(c))
            .map(|s| s.facts.version.as_ref())
            .collect();
        let not_root = root.is_some_and(|r| r.script != p.script);

        let mut gc = vec![
            facts.and_then(|f| f.pub_group.as_ref()),
            facts.and_then(|f| f.group.as_ref()),
        ];
        gc.extend(conv_group);
        gc.push(root_facts.and_then(|f| f.all_group.as_ref()));
        let mut group = pick("group", gc);
        if group.is_none() {
            group = self.prop(p, &["GROUP", "group"], false);
        }
        if group.is_none() && not_root {
            group = pick("group", vec![root_facts.and_then(|f| f.group.as_ref())]);
        }

        let mut vc = vec![
            facts.and_then(|f| f.pub_version.as_ref()),
            facts.and_then(|f| f.version.as_ref()),
        ];
        vc.extend(conv_version);
        vc.push(root_facts.and_then(|f| f.all_version.as_ref()));
        let mut version = pick("version", vc);
        if version.is_none() {
            version = self.prop(p, &["VERSION_NAME", "version"], false);
        }
        if version.is_none() && not_root {
            version = pick("version", vec![root_facts.and_then(|f| f.version.as_ref())]);
        }
        (group, version, notes)
    }

    /// A computed group that names exactly one build-logic name rule
    /// (`group = artifactGroup`, `x.getOrElse(artifactGroup)`): the rule
    /// applied to the project name.
    fn name_rule_group(&self, p: &Project, v: &Val) -> Option<String> {
        let text = match v {
            Val::Ref(r) | Val::Computed(r) => r.as_str(),
            Val::Lit { .. } => return None,
        };
        let mut hits: Vec<&NameRule> = idents_of(text)
            .filter_map(|id| self.name_rules.get(id))
            .collect();
        hits.dedup();
        match hits.as_slice() {
            [r] => r.apply(&p.name).filter(|g| !g.is_empty()),
            _ => None,
        }
    }

    /// Plugin ids a script applies, with `alias(libs.plugins.x)` resolved
    /// through the catalog that serves `p`.
    fn plugin_ids(&self, p: &Project, script: usize) -> Vec<String> {
        let Some(sc) = self.scripts.get(script) else {
            return Vec::new();
        };
        let mut ids = sc.facts.applied.clone();
        for u in &sc.facts.plugins {
            let Some(alias) = &u.alias else { continue };
            let chain = ident_chain(alias);
            if let (Some(cat), Some("plugins")) = (chain.first(), chain.get(1).map(String::as_str))
            {
                if let Some(pl) = self.catalog(p, cat).and_then(|c| {
                    c.plugins
                        .get(&alias_key(&chain.get(2..).unwrap_or(&[]).join(".")))
                }) {
                    ids.push(pl.id.clone());
                }
            }
        }
        ids
    }

    /// Whether `p` visibly publishes, from the publishing paths that reach
    /// it: a publishing plugin or block in its script, an applied convention
    /// or script plugin, or the root's `allprojects` / `subprojects` /
    /// `configure(...)`. A path through an `if` / `else` / `when` branch is
    /// conditional; a `configure(subprojects.filter { ... })` path that
    /// visibly rules the project out does not reach it.
    fn publishing_signal(&self, p: &Project) -> PubSignal {
        let mut paths: Vec<Option<String>> = Vec::new();
        let mut filtered: Vec<String> = Vec::new();
        let mut app = false;
        let mut scripts = self.var_scripts(p);
        scripts.retain(|&s| {
            self.root_project(&p.root)
                .is_none_or(|r| r.script != s || r.script == p.script)
        });
        let mut reached: Vec<(usize, Option<String>)> =
            scripts.iter().map(|&s| (s, None)).collect();
        for &s in &scripts {
            reached.extend(self.conventions_cond(s, None));
        }
        for (s, cond) in &reached {
            paths.extend(self.direct_publishing(p, *s, cond));
            app |= self
                .plugin_ids(p, *s)
                .iter()
                .any(|i| APP_PLUGINS.contains(&i.as_str()));
        }
        if let Some(rf) = self
            .root_project(&p.root)
            .filter(|r| r.script != p.script)
            .and_then(|r| self.scripts.get(r.script))
            .map(|s| &s.facts)
        {
            if rf.all_publishing {
                paths.push(None);
            }
            for (id, excl) in &rf.all_applied_filters {
                if let Some(why) = self.excluded(p, excl) {
                    filtered.push(why);
                    continue;
                }
                let cond = rf
                    .cond_applied
                    .iter()
                    .find(|(c, _)| c == id)
                    .map(|(_, c)| c.clone());
                if PUBLISH_PLUGINS.contains(&id.as_str()) {
                    paths.push(cond.clone());
                }
                if let Some(&c) = self.conventions.get(id) {
                    let mut via = vec![(c, cond.clone())];
                    via.extend(self.conventions_cond(c, cond.clone()));
                    for (s, cond) in &via {
                        paths.extend(self.direct_publishing(p, *s, cond));
                    }
                }
            }
        }
        if paths.iter().any(Option::is_none) {
            return PubSignal {
                publish: true,
                app,
                reason: None,
            };
        }
        if paths.is_empty() {
            filtered.sort();
            filtered.dedup();
            return PubSignal {
                publish: false,
                app,
                reason: filtered.first().cloned(),
            };
        }
        // Only conditional paths: settle the condition statically, or not at
        // all.
        let mut conds: Vec<String> = paths.into_iter().flatten().collect();
        conds.sort();
        conds.dedup();
        let mut unknown = false;
        let mut falses = Vec::new();
        for c in &conds {
            match self.eval_cond(p, c) {
                Some((true, _)) => {
                    return PubSignal {
                        publish: true,
                        app,
                        reason: None,
                    };
                }
                Some((false, why)) => falses.push(why),
                None => unknown = true,
            }
        }
        if !unknown {
            return PubSignal {
                publish: false,
                app,
                reason: Some(falses.join("; ")),
            };
        }
        if looks_unpublished(&p.name) {
            return PubSignal {
                publish: false,
                app,
                reason: Some(format!(
                    "publishing is applied only under `if ({})`, which is not evaluated, \
                     and the project name {:?} names a test / docs / sample / benchmark project",
                    conds.join(" | "),
                    p.name
                )),
            };
        }
        PubSignal {
            publish: true,
            app,
            reason: None,
        }
    }

    /// The publishing paths that script `s` (reached under `cond`) adds: a
    /// publishing block or plugin of its own.
    fn direct_publishing(
        &self,
        p: &Project,
        s: usize,
        cond: &Option<String>,
    ) -> Vec<Option<String>> {
        let Some(sc) = self.scripts.get(s) else {
            return Vec::new();
        };
        let f = &sc.facts;
        let mut out = Vec::new();
        if f.publishing_block {
            out.push(if f.uncond_publishing_block {
                cond.clone()
            } else {
                cond.clone().or_else(|| f.cond_publishing.clone())
            });
        }
        for id in self.plugin_ids(p, s) {
            if PUBLISH_PLUGINS.contains(&id.as_str()) {
                out.push(cond.clone().or_else(|| own_cond(f, &id)));
            }
        }
        out
    }

    /// Convention plugins applied by `script`, transitively, with the first
    /// branch condition on the way (`None`: reached unconditionally; an
    /// unconditional route wins over a conditional one).
    fn conventions_cond(
        &self,
        script: usize,
        cond: Option<String>,
    ) -> Vec<(usize, Option<String>)> {
        let mut best: HashMap<usize, Option<String>> = HashMap::new();
        let mut order = Vec::new();
        let mut frontier = vec![(script, cond, 0usize)];
        while let Some((s, c, d)) = frontier.pop() {
            if d > self.limits.max_indirection {
                continue;
            }
            let Some(sc) = self.scripts.get(s) else {
                continue;
            };
            for id in &sc.facts.applied {
                let Some(&next) = self.conventions.get(id) else {
                    continue;
                };
                let nc = c.clone().or_else(|| own_cond(&sc.facts, id));
                let improves = match best.get(&next) {
                    None => true,
                    Some(Some(_)) => nc.is_none(),
                    Some(None) => false,
                };
                if improves {
                    if !best.contains_key(&next) {
                        order.push(next);
                    }
                    best.insert(next, nc.clone());
                    frontier.push((next, nc, d + 1));
                }
            }
        }
        order
            .into_iter()
            .map(|s| (s, best.get(&s).cloned().flatten()))
            .collect()
    }

    /// Why `excl` rules project `p` out, if it does.
    fn excluded(&self, p: &Project, excl: &[Excl]) -> Option<String> {
        for e in excl {
            match e {
                Excl::Name(n) if *n == p.name => {
                    return Some(
                        "excluded by name from the publishing `configure(subprojects.filter { ... })`"
                            .to_string(),
                    );
                }
                Excl::NameRef(r) if self.consts.get(r) == Some(&p.name) => {
                    return Some(format!(
                        "excluded from the publishing `configure(subprojects.filter {{ ... }})` by `{r}`"
                    ));
                }
                Excl::Set(set) => {
                    let hit = self.name_sets.get(set).is_some_and(|elems| {
                        elems.iter().any(|t| {
                            plain_str(t)
                                .or_else(|| self.consts.get(&t.text).cloned())
                                .is_some_and(|n| n == p.name)
                        })
                    });
                    if hit {
                        return Some(format!(
                            "listed in the build-logic name set `{set}`, which the publishing \
                             `configure(subprojects.filter {{ ... }})` rules out"
                        ));
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// Settle a branch condition for `p`: `project.isX` / `isX` / `X` where
    /// the settings include helper has a Boolean parameter `x` (JUnit's
    /// `includeProject(name, mavenized = true)` behind `project.isMavenized`).
    /// `None` when the condition is anything else.
    fn eval_cond(&self, p: &Project, cond: &str) -> Option<(bool, String)> {
        let c = cond.trim();
        let c = c
            .strip_prefix("project.")
            .or_else(|| c.strip_prefix("this."))
            .unwrap_or(c);
        if c.is_empty() || !c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
            return None;
        }
        let stem = c
            .strip_prefix("is")
            .filter(|r| r.starts_with(|ch: char| ch.is_ascii_uppercase()))
            .unwrap_or(c);
        let mut chars = stem.chars();
        let param: String = chars
            .next()
            .map(|f| f.to_ascii_lowercase())
            .into_iter()
            .chain(chars)
            .collect();
        let settings = self
            .settings
            .get(&p.root)
            .and_then(|&s| self.scripts.get(s))?;
        let (path, flags, line) = settings
            .facts
            .helper_calls
            .iter()
            .find(|(path, _, _)| *path == p.path)?;
        let &(_, v) = flags.iter().find(|(n, _)| *n == param)?;
        let cite = format!("{}#L{line}", settings.file.path);
        Some((
            v,
            format!(
                "publishing is applied only under `if ({cond})`, and the settings include of {path} \
                 leaves `{param}` {v} ({cite})"
            ),
        ))
    }

    /// Convention plugins applied by `script`, transitively, nearest first.
    fn conventions_of(&self, script: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut frontier = vec![(script, 0usize)];
        while let Some((s, d)) = frontier.pop() {
            if d > self.limits.max_indirection {
                continue;
            }
            let Some(sc) = self.scripts.get(s) else {
                continue;
            };
            for id in &sc.facts.applied {
                if let Some(&c) = self.conventions.get(id) {
                    if seen.insert(c) {
                        out.push(c);
                        frontier.push((c, d + 1));
                    }
                }
            }
        }
        out
    }

    /// The convention plugins that `p` gets: those that its own script applies
    /// to it, nearest first, then those that others do.
    fn conventions_for(&self, p: &Project) -> Vec<usize> {
        let mut found: Vec<usize> = Vec::new();
        let get = |found: &mut Vec<usize>, script: usize, q: &Project, own: bool| {
            for a in self
                .scripts
                .get(script)
                .map_or(&[][..], |s| &s.facts.plugged)
            {
                let gets = match &a.spread {
                    None => own,
                    Some(sp) => {
                        sp.over != Over::Any && self.seems_to_cover(Some(q), p, sp).is_some()
                    }
                };
                let (all, known) = if gets {
                    self.plugged(p, &a.by)
                } else {
                    continue;
                };
                found.extend(all.into_iter().filter(|_| known));
            }
        };
        get(&mut found, p.script, p, true);
        for crosser in self.crossers.get(&p.root).into_iter().flatten() {
            let q = self.projects.get(crosser.project);
            let Some(q) = q.filter(|q| q.script != p.script) else {
                continue;
            };
            let scripts = crosser.scripts.iter();
            let steps = |s: usize| self.scripts.get(s).map_or(0, |s| s.facts.plugged.len());
            for (s, _) in scripts.filter(|(s, _)| self.spend(1 + steps(*s))) {
                get(&mut found, *s, q, false);
            }
        }
        // Each of them once, with those that it applies.
        let mut seen: HashSet<usize> = HashSet::new();
        found.retain(|s| seen.insert(*s));
        let mut next = 0;
        while let Some(&script) = found.get(next) {
            next += 1;
            let mut more = Vec::new();
            get(&mut more, script, p, true);
            found.extend(more.into_iter().filter(|s| seen.insert(*s)));
        }
        let mut out: Vec<usize> = self.conventions_of(p.script);
        out.retain(|s| seen.remove(s));
        out.extend(found.into_iter().filter(|s| seen.remove(s)));
        out
    }

    /// The artifactId of `p`, whether it is exact, and the line that
    /// declares it: the `POM_ARTIFACT_ID` property, the publication's
    /// `artifactId` / `archivesName` in the project's script, or else the
    /// settings line that names the project (`include(":x")`,
    /// `project(":x").name = ...`, `rootProject.name = ...`).
    fn artifact_of(&self, p: &Project) -> (String, bool, Option<Provenance>) {
        if let Some(a) = self.prop(p, &["POM_ARTIFACT_ID"], true) {
            let at_line = self
                .prop_lines
                .get(&p.dir)
                .and_then(|(f, m)| m.get("POM_ARTIFACT_ID").map(|&l| at(f, l)));
            return (a, false, at_line);
        }
        let sc = self.scripts.get(p.script);
        let facts = sc.map(|s| &s.facts);
        for v in [
            facts.and_then(|f| f.pub_artifact.as_ref()),
            facts.and_then(|f| f.archives_name.as_ref()),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(s) = self.resolve_val(p, &v.0) {
                if !s.is_empty() {
                    return (
                        s,
                        facts.is_some_and(|f| f.pub_exact),
                        sc.map(|sc| at(sc.file, v.1)),
                    );
                }
            }
        }
        (p.name.clone(), false, self.name_provenance(p))
    }

    /// The settings line that gives `p` its name, following the same order
    /// as project discovery: a `project(path).name = ...` rename, the root
    /// project's literal `rootProject.name`, then the `include` of its path.
    /// `None` for a project no settings file names (a build file found with
    /// no settings, or an include that needs evaluation).
    fn name_provenance(&self, p: &Project) -> Option<Provenance> {
        let sc = self
            .settings
            .get(&p.root)
            .and_then(|&i| self.scripts.get(i))?;
        let f = &sc.facts;
        if let Some((_, _, l)) = f.renames.iter().find(|(path, ..)| *path == p.path) {
            return Some(at(sc.file, *l));
        }
        if p.path == ":" {
            return match (&f.root_name, f.root_name_line) {
                (Some(Val::Lit { .. }), Some(l)) => Some(at(sc.file, l)),
                _ => None,
            };
        }
        if let Some((_, l)) = f.includes.iter().find(|(path, _)| *path == p.path) {
            return Some(at(sc.file, *l));
        }
        // The fallbacks below match on a name or directory, not a project
        // path. A bare leaf name names this project only when no other
        // project of the same build shares it (`html/core` and
        // `html/eap/core` are both `core`); the directory relative to the
        // settings file is specific to it.
        let rel = p
            .dir
            .strip_prefix(p.root.as_str())
            .unwrap_or(&p.dir)
            .trim_start_matches('/');
        let rel = (!rel.is_empty()).then_some(rel);
        let leaf_unique = (self.leaves.get(&p.root))
            .and_then(|of| of.get(&p.name))
            .is_none_or(|dir| dir.as_ref() == Some(&p.dir));
        // An include helper (`module("integration/x")`, `includeProject("x")`):
        // its first argument is the project path, or a directory whose last
        // segment is the project name.
        let calls: Vec<u32> = f
            .helper_calls
            .iter()
            .filter(|(path, _, _)| {
                *path == p.path
                    || path.replace('/', ":") == p.path
                    || rel.is_some_and(|r| path.trim_start_matches(':') == r)
                    || (leaf_unique && path.rsplit([':', '/']).next() == Some(p.name.as_str()))
            })
            .map(|(_, _, l)| *l)
            .collect();
        if let [l] = calls.as_slice() {
            return Some(at(sc.file, *l));
        }
        // A custom settings DSL (`+"ktor-server-core"`, `module(":x", "dir")`):
        // the one line that holds the project's name (leaf unique), or else
        // its directory, as a whole string literal.
        let mut quoted = self.quoted.borrow_mut();
        let quoted = (quoted.entry(sc.file.path.as_str())).or_insert_with(|| lines_of(sc.text));
        let unique_line = |lit: &str| {
            let line = quoted.get(lit).copied().flatten()?;
            Some(at(sc.file, line))
        };
        let by_name = leaf_unique.then(|| unique_line(&p.name)).flatten();
        by_name.or_else(|| rel.and_then(unique_line))
    }
}

/// The one line that has each text in quotes. `None`: there are several.
fn lines_of(text: &str) -> HashMap<&str, Option<u32>> {
    let mut out: HashMap<&str, Option<u32>> = HashMap::new();
    for (line, l) in (1..).zip(text.lines()) {
        for quote in ['"', '\''] {
            // What stands before the first one and behind the last one is in
            // none.
            let mut parts = l.split(quote).skip(1).peekable();
            while let Some(part) = parts.next().filter(|_| parts.peek().is_some()) {
                let known = out.entry(part).or_insert(Some(line));
                if *known != Some(line) {
                    *known = None;
                }
            }
        }
    }
    out
}

/// A non-empty Maven groupId / artifactId made only of the characters
/// Maven accepts there (`[A-Za-z0-9_.-]`): a task group such as
/// `"Coverage reports"` or an empty root-project name never is one.
fn maven_id_part(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn ident_chain(toks: &[Tok]) -> Vec<String> {
    let mut out = Vec::new();
    let mut expect_ident = true;
    for t in toks {
        if expect_ident && t.kind == Kind::Ident {
            out.push(t.text.clone());
            expect_ident = false;
        } else if !expect_ident && t.is_p('.') {
            expect_ident = true;
        } else {
            break;
        }
    }
    out
}

/// Lowercase with `-`, `_` and `.` removed (project-accessor matching).
fn loose(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '-' | '_' | '.'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Split a string notation on `:` outside `${...}` templates.
fn split_notation(s: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut depth = 0usize;
    let mut prev = ' ';
    for c in s.chars() {
        if c == '{' && prev == '$' {
            depth += 1;
        } else if c == '}' && depth > 0 {
            depth -= 1;
        }
        if c == ':' && depth == 0 {
            parts.push(String::new());
        } else if let Some(last) = parts.last_mut() {
            last.push(c);
        }
        prev = c;
        if parts.len() > 8 {
            break;
        }
    }
    parts
}

fn catalog_coord(l: &CatLib, raw: &str) -> Notation {
    Notation::Coord {
        group: l.group.clone(),
        artifact: l.artifact.clone(),
        version: l.version.clone(),
        raw: raw.to_string(),
        coord_reason: None,
        source: DepSource::VersionCatalog,
    }
}

fn unknown_alias(raw: &str) -> Notation {
    Notation::Coord {
        group: String::new(),
        artifact: raw.to_string(),
        version: None,
        raw: raw.to_string(),
        coord_reason: Some(format!("unknown catalog alias {raw}")),
        source: DepSource::VersionCatalog,
    }
}

fn plugin_coord(id: &str, version: Option<Versioned>, raw: &str, source: DepSource) -> Notation {
    Notation::Coord {
        group: id.to_string(),
        artifact: format!("{id}.gradle.plugin"),
        version,
        raw: raw.to_string(),
        coord_reason: None,
        source,
    }
}

/// Configurations of code-quality, coverage, documentation and API-check
/// plugins: the tool's own classpath, never part of the artifact
/// (lowercased).
const TOOL_CONFIGS: &[&str] = &[
    "checkstyle",
    "pmd",
    "pmdaux",
    "spotbugs",
    "spotbugsplugins",
    "spotbugsslf4j",
    "codenarc",
    "jacocoagent",
    "jacocoant",
    "detekt",
    "detektplugins",
    "ktlint",
    "ktlintruleset",
    "ktlintreporter",
    "errorprone",
    "errorprone_javac",
    "errorpronejavac",
    "lintchecks",
    "lintpublish",
    "signature",
    "forbiddenapis",
    "pitest",
    "japicmp",
    "revapi",
    "kover",
    "asciidoctor",
    "asciidoctorext",
    "asciidoctorgems",
    "antora",
    "javadocclasspath",
];

/// Map a Gradle configuration name to a scope. Every known configuration is
/// mapped explicitly: the core and plugin configurations, plus the source-set
/// grammar `<sourceSet>{Implementation, Api, CompileOnly, CompileOnlyApi,
/// RuntimeOnly, AnnotationProcessor}` (`commonMainApi`,
/// `jvmMainImplementation`, `debugImplementation`, feature variants).
/// Anything else is a configuration defined in build code (`osgiVerification`,
/// a helper function called inside `dependencies {}`) and maps to
/// [`Scope::Other`], never to compile.
pub(crate) fn config_scope(config: &str, buildscript: bool, test_set: bool) -> Scope {
    let c = config.to_lowercase();
    if buildscript || c == "classpath" {
        return Scope::Build;
    }
    if TOOL_CONFIGS.contains(&c.as_str()) || (c.starts_with("dokka") && c.ends_with("plugin")) {
        return Scope::BuildPlugin;
    }
    if matches!(c.as_str(), "developmentonly" | "testanddevelopmentonly")
        || c.starts_with("jmh")
        || c.contains("benchmark")
    {
        return Scope::Dev;
    }
    if c.contains("test") || test_set {
        return Scope::Test;
    }
    if c.contains("annotationprocessor")
        || c.starts_with("kapt")
        || c.starts_with("ksp")
        || c == "corelibrarydesugaring"
        || c.contains("compilerpluginclasspath")
        || (c.starts_with("kotlin") && c.ends_with("classpath"))
    {
        return Scope::Build;
    }
    // Source-set suffixes keep their camel-case hump, so a custom `openapi`
    // configuration is not read as `<open>Api`.
    let suffix = |s: &str| c == s.to_lowercase() || config.ends_with(s);
    if suffix("CompileOnly") || suffix("CompileOnlyApi") || c.starts_with("provided") {
        return Scope::Provided;
    }
    if suffix("RuntimeOnly") || suffix("RuntimeClasspath") || c == "runtime" || c == "shadow" {
        return Scope::Runtime;
    }
    if suffix("Implementation")
        || suffix("Api")
        || suffix("CompileClasspath")
        || c == "compile"
        // Conventional names for dependencies bundled into the artifact.
        || matches!(c.as_str(), "embedded" | "shadowed" | "shaded" | "bundled")
    {
        return Scope::Compile;
    }
    if c == "optional" {
        return Scope::Optional;
    }
    Scope::Other
}

/// The scope of a `gradle.lockfile` line: the most impact-relevant scope
/// among the configurations it lists (`compileClasspath,testRuntimeClasspath`
/// is compile). An empty list keeps the historical compile default.
pub(crate) fn lock_scope(confs: &str, buildscript: bool) -> Scope {
    if buildscript {
        return Scope::Build;
    }
    confs
        .split(',')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| config_scope(c, false, false))
        .min_by_key(|&s| crate::query::scope_rank(crate::store::kebab(&s).as_str()))
        .unwrap_or(Scope::Compile)
}

// ---------------------------------------------------------------- extract

/// A lockfile and its text.
type Lock<'a> = (&'a SourceFile, &'a str);

/// Read the files of a snapshot, and find the projects.
fn read<'a>(
    files: &[(&'a SourceFile, &'a str)],
    input: &ParseInput<'a>,
    out: &mut Out<'_>,
) -> (Gradle<'a>, Vec<Lock<'a>>) {
    let limits = input.limits;
    let mut g = Gradle {
        limits,
        scripts: Vec::new(),
        settings: BTreeMap::new(),
        conventions: HashMap::new(),
        by_file: HashMap::new(),
        crossers: HashMap::new(),
        contexts: Vec::new(),
        of_root: HashMap::new(),
        at: std::cell::Cell::new(None),
        in_path: std::cell::Cell::new(false),
        steps: std::cell::Cell::new(MAX_STEPS),
        enforces: false,
        enforces_by_name: false,
        passes: Vec::new(),
        old_boot: std::cell::OnceCell::new(),
        composed: HashMap::new(),
        picks: std::cell::RefCell::new(None),
        memo: Default::default(),
        props: HashMap::new(),
        prop_lines: HashMap::new(),
        catalogs: Vec::new(),
        projects: Vec::new(),
        loose: HashMap::new(),
        leaves: HashMap::new(),
        quoted: Default::default(),
        layouts: BTreeMap::new(),
        claims: BTreeMap::new(),
        settings_unread: false,
        bare_at: HashMap::new(),
        bare_accessors: HashMap::new(),
        included: Vec::new(),
        name_rules: HashMap::new(),
        name_sets: HashMap::new(),
        consts: HashMap::new(),
        top_consts: HashMap::new(),
        budget: std::cell::Cell::new(EXPANSION_BUDGET),
        cap_hit: std::cell::Cell::new(false),
        root_of: HashMap::new(),
        by_path: HashMap::new(),
        by_name: HashMap::new(),
        by_accessor: HashMap::new(),
        by_leaf: HashMap::new(),
    };
    let mut build_scripts = Vec::new();
    let mut lockfiles = Vec::new();
    for (f, text) in files {
        let b = basename(&f.path);
        if b == "gradle.properties" {
            g.props
                .insert(dirname(&f.path).to_string(), parse_properties(text));
            g.prop_lines
                .insert(dirname(&f.path).to_string(), (*f, property_lines(text)));
            continue;
        }
        if b.ends_with(".versions.toml") {
            if let Some(c) = parse_catalog(f, text, input, out) {
                g.catalogs.push(c);
            }
            continue;
        }
        if b.ends_with(".lockfile") {
            lockfiles.push((*f, *text));
            continue;
        }
        if b.ends_with(".kt") {
            for (k, r) in scan_name_rules(text, limits.max_nesting) {
                g.name_rules.entry(k).or_insert(r);
            }
            let (sets, consts, top) = scan_name_sets(text, limits.max_nesting);
            for (k, v) in sets {
                g.name_sets.entry(k).or_insert(v);
            }
            for (k, v) in consts {
                g.consts.entry(k).or_insert(v);
            }
            // Two files giving one name different values: neither is used.
            for (k, v) in top {
                g.top_consts
                    .entry(k)
                    .and_modify(|old| {
                        if old.as_deref() != Some(v.as_str()) {
                            *old = None;
                        }
                    })
                    .or_insert(Some(v));
            }
            continue;
        }
        let Some(kind) = script_kind(&f.path) else {
            if b.ends_with(".gradle") || b.ends_with(".gradle.kts") {
                g.loose.insert(f.path.clone(), text);
            }
            // Any settings of the snapshot can use one that is a plugin.
            if !g.settings_unread && (b.ends_with(".gradle") || b.ends_with(".gradle.kts")) {
                let kotlin = b.ends_with(".kts");
                let toks = lex(text, kotlin, limits.max_nesting);
                g.settings_unread = layout(&toks, kotlin).changes();
            }
            continue;
        };
        let kotlin = b.ends_with(".kts");
        let facts = scan(text, kotlin, kind, limits.max_nesting);
        for (line, msg) in &facts.notes {
            out.diag(
                at(f, *line),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                msg.clone(),
            );
        }
        let idx = g.scripts.len();
        match kind {
            ScriptKind::Settings => {
                let dir = dirname(&f.path).to_string();
                for b in &facts.include_builds {
                    if let Some(p) = join(&dir, b) {
                        g.included.push(p);
                    }
                }
                for (name, line, calls) in &facts.helpers {
                    out.diag(
                        at(f, *line),
                        Severity::Info,
                        DiagCode::UnevaluatedExpression,
                        format!(
                            "{calls} include(s) go through helper {name}(...); projects come from build files instead"
                        ),
                    );
                }
                g.settings.insert(dir, idx);
            }
            ScriptKind::Convention => {
                let stem = b
                    .strip_suffix(".gradle.kts")
                    .or_else(|| b.strip_suffix(".gradle"))
                    .unwrap_or(b);
                g.conventions.insert(stem.to_string(), idx);
            }
            ScriptKind::ScriptPlugin => {}
            ScriptKind::Build => build_scripts.push(idx),
        }
        if kind != ScriptKind::Settings {
            g.by_file.insert(f.path.clone(), idx);
        }
        g.scripts.push(Script {
            file: f,
            text,
            facts,
        });
    }

    // Projects.
    g.read_layouts(&build_scripts);
    g.name_scripts(&mut build_scripts);
    g.tell_unread_scripts(&build_scripts, out);
    for &s in &build_scripts {
        let Some(sc) = g.scripts.get(s) else {
            continue;
        };
        let dir = dirname(&sc.file.path).to_string();
        let nearest = g.build_root(&dir);
        let claimed = g
            .claims
            .get(&dir)
            .into_iter()
            .flat_map(|claim| &claim.roots);
        let mut roots = vec![nearest.clone()];
        roots.extend(
            claimed
                .filter(|root| **root != nearest)
                .take(MAX_BUILDS)
                .cloned(),
        );
        for (k, root) in roots.into_iter().enumerate() {
            let settings = g.settings_facts(&root);
            let rel = if root.is_empty() {
                dir.clone()
            } else if !under(&dir, &root) {
                // Beside the settings that have it.
                basename(&dir).to_string()
            } else {
                dir.strip_prefix(&root)
                    .unwrap_or("")
                    .trim_start_matches('/')
                    .to_string()
            };
            let folder = if rel.is_empty() {
                ":".to_string()
            } else {
                format!(":{}", rel.replace('/', ":"))
            };
            let layout = g.layouts.get(&root);
            let found = layout.map(|l| l.of(&dir, &folder));
            let guess = layout.and_then(|l| l.guess(&dir));
            let included = guess.map(|one| one.by.clone());
            let path = included.unwrap_or(folder);
            let name = settings
                .filter(|_| path == ":")
                .and_then(|st| match &st.root_name {
                    Some(Val::Lit { text, .. }) => Some(text.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| basename(&dir).to_string());
            let mut role = classify_role(&sc.file.path);
            if role == ModuleRole::Primary
                && (g.included.iter().any(|inc| under(&dir, inc)) || basename(&root) == "buildSrc")
            {
                role = ModuleRole::BuildLogic;
            }
            // Without settings it is not known which projects there are.
            let at = match &found {
                _ if path == ":" => Some(path.clone()),
                Some(Found::One(one)) => one.at.clone(),
                Some(Found::Folder) => Some(path.clone()),
                Some(Found::Unknown) | None => None,
            };
            let guess = guess.map(|one| one.seems.clone());
            let looks_like = guess.as_ref().filter(|at| *at != ":");
            let looks_like =
                looks_like.and_then(|at| Some(at.rsplit([':', '/']).next()?.to_string()));
            let called = match &at {
                Some(at) if at == ":" => g.layouts.get(&root).and_then(|l| {
                    // One that has no name has that of its folder, which is known
                    // of each but that of the snapshot.
                    let folder = Some(basename(&dir)).filter(|b| !b.is_empty() && !l.root_unread);
                    l.root.clone().or(folder.map(str::to_string))
                }),
                Some(at) => at.rsplit(':').next().map(str::to_string),
                None => None,
            };
            let mut build = root.clone();
            let mut above = Some(dir.as_str()).filter(|d| !d.is_empty());
            // No project of the settings is there, and they have others.
            let left_out = path != ":"
                && layout.is_some_and(|l| !l.all.is_empty() && !l.can_be_in(&dir, &path));
            // Its script can be another one.
            let left_out = left_out || matches!(&found, Some(Found::One(one)) if one.script_unread);
            let perhaps = left_out || g.claims.get(&dir).is_some_and(|claim| claim.perhaps);
            while let Some(d) = above.filter(|d| under(d, &root) && *d != root) {
                if basename(d) == "buildSrc" || g.included.iter().any(|inc| inc == d) {
                    build = d.to_string();
                    break;
                }
                above = Some(dirname(d)).filter(|d| !d.is_empty());
            }
            g.projects.push(Project {
                script: s,
                dir: dir.clone(),
                build,
                known: at.is_some(),
                at: at.or(guess).unwrap_or_else(|| path.clone()),
                root,
                path,
                name: called.clone().or(looks_like).unwrap_or(name),
                called,
                role,
                module: None,
                bare: false,
                placed: true,
                perhaps,
                again: (k > 0).then_some(Again::Beside),
                catalogs: HashMap::new(),
            });
        }
        let of = g.projects.iter().rev().find(|p| p.again.is_none());
        let Some(p) = of.filter(|p| p.dir != p.root) else {
            continue;
        };
        if g.is_a_root_too(&p.dir) {
            let top = ":".to_string();
            g.projects.push(Project {
                script: s,
                dir: p.dir.clone(),
                root: p.dir.clone(),
                build: p.dir.clone(),
                path: top.clone(),
                at: top,
                known: true,
                name: p.name.clone(),
                called: None,
                role: p.role,
                module: None,
                bare: false,
                placed: true,
                perhaps: false,
                again: Some(Again::Root),
                catalogs: HashMap::new(),
            });
        }
    }

    g.index_projects();
    g.add_bare();
    for p in &g.projects {
        let of = g.leaves.entry(p.root.clone()).or_default();
        let dir = of
            .entry(p.name.clone())
            .or_insert_with(|| Some(p.dir.clone()));
        if dir.as_ref() != Some(&p.dir) {
            *dir = None;
        }
    }
    g.index_crossers();
    g.index_enforced();
    g.index_composed();
    (g, lockfiles)
}

/// What the builds of a snapshot say of the versions of each project's
/// packages, by the path of its script.
pub(crate) fn said(
    files: &[(&SourceFile, &str)],
    input: &ParseInput<'_>,
) -> BTreeMap<String, Said> {
    let (g, _) = read(files, input, &mut Out::new(input.limits));
    let mut left = MAX_BESIDE;
    // The projects of one parent inherit the same.
    let mut inherited: HashMap<usize, std::sync::Arc<BTreeSet<String>>> = HashMap::new();
    let mut out = BTreeMap::new();
    for p in g.projects.iter().filter(|p| !p.bare && p.again.is_none()) {
        let Some(sc) = g.scripts.get(p.script) else {
            continue;
        };
        let mut said = g.said(p, &mut left);
        said.root = Some(p.root.clone());
        said.at = p.known.then(|| p.at.clone());
        let parents = g.parents(p);
        if let Some(nearest) = parents.first() {
            let names = inherited.entry(*nearest).or_insert_with(|| {
                let mut names = BTreeSet::new();
                for (i, q) in parents
                    .iter()
                    .filter_map(|i| Some((*i, g.projects.get(*i)?)))
                {
                    let scripts = g.contexts.get(i).into_iter().flatten();
                    let vars = scripts.filter_map(|(s, _)| Some(&g.scripts.get(*s)?.facts.vars));
                    names.extend(vars.flat_map(|v| v.shared.keys().cloned()));
                    // The file of the root project is read as such.
                    if q.path != ":" {
                        names.extend(
                            g.props
                                .get(&q.dir)
                                .into_iter()
                                .flat_map(|m| m.keys().cloned()),
                        );
                    }
                }
                std::sync::Arc::new(names)
            });
            said.inherited = names.clone();
        }
        out.insert(sc.file.path.clone(), said);
    }
    out
}

pub(crate) fn extract(files: &[(&SourceFile, &str)], input: &ParseInput<'_>, out: &mut Out<'_>) {
    let (mut g, lockfiles) = read(files, input, out);
    let limits = input.limits;

    // Modules.
    for i in 0..g.projects.len() {
        let Some(p) = g.projects.get(i).filter(|p| !p.bare && p.again.is_none()) else {
            continue;
        };
        let Some(sc) = g.scripts.get(p.script) else {
            continue;
        };
        let m = out.module(Module {
            ecosystem: Ecosystem::Maven,
            build_system: BuildSystem::Gradle,
            path: p.dir.clone(),
            manifest_path: sc.file.path.clone(),
            name: Some(p.name.clone()),
            role: p.role,
            parent: None,
            // The settings line that names the project (the build script,
            // file-only, when no settings line does).
            provenance: g.name_provenance(p).unwrap_or_else(|| sc.file.at(None)),
        });
        if let Some(p) = g.projects.get_mut(i) {
            p.module = m;
        }
    }
    for p in &g.projects {
        if let (Some(m), Some(Some(r))) = (p.module, g.root_project(&p.root).map(|r| r.module)) {
            out.set_parent(m, r);
        }
    }

    // Publications. A build in which some project visibly publishes
    // (publishing plugin or block, directly or through conventions) only
    // publishes those projects; a build with no visible signal keeps the
    // inferred coordinates, except for applications.
    let scripted = g.projects.iter().filter(|p| !p.bare);
    let signals: Vec<PubSignal> = scripted.map(|p| g.publishing_signal(p)).collect();
    let mut build_publishes: HashSet<&str> = HashSet::new();
    for (p, sig) in g.projects.iter().zip(&signals) {
        if sig.publish {
            build_publishes.insert(p.root.as_str());
        }
    }
    let mut published: HashMap<usize, Coordinate> = HashMap::new();
    let mut by_coord: HashMap<Coordinate, ModuleIdx> = HashMap::new();
    for (i, p) in g.projects.iter().enumerate() {
        let (Some(module), Some(sc)) = (p.module, g.scripts.get(p.script)) else {
            continue;
        };
        let (group, version, notes) = g.coordinate_of(p);
        let (artifact, exact, artifact_at) = g.artifact_of(p);
        let multi = g
            .projects
            .iter()
            .any(|q| q.root == p.root && q.dir != p.dir && !q.bare);
        let is_root = p.path == ":";
        if let Some(gr) = &group {
            published.insert(i, maven_coord(gr, &artifact));
        }
        if p.role != ModuleRole::Primary || (is_root && multi) {
            continue;
        }
        let sig = signals.get(i).cloned().unwrap_or(PubSignal {
            publish: true,
            app: false,
            reason: None,
        });
        // A settled reason (a filter or condition that visibly rules the
        // project out) is itself a publishing signal of the build.
        if !sig.publish
            && (sig.app || sig.reason.is_some() || build_publishes.contains(p.root.as_str()))
        {
            let why = match (&sig.reason, sig.app) {
                (Some(r), _) => format!(": {r}"),
                (None, true) => " is an application and applies no publishing plugin".to_string(),
                (None, false) => {
                    " applies no publishing plugin or block (other projects of this build do)"
                        .to_string()
                }
            };
            out.diag(
                sc.file.at(None),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                format!("project {}{why}; no publication", p.path),
            );
            continue;
        }
        let Some(group) = group else {
            for n in notes {
                out.diag(
                    sc.file.at(None),
                    Severity::Info,
                    DiagCode::UnevaluatedExpression,
                    n,
                );
            }
            out.diag(
                sc.file.at(None),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                format!("no static group for project {}; no publication", p.path),
            );
            continue;
        };
        if !maven_id_part(&group) || !maven_id_part(&artifact) {
            out.diag(
                sc.file.at(None),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                format!(
                    "project {} has no valid Maven coordinate ({group:?}:{artifact:?}); no publication",
                    p.path
                ),
            );
            continue;
        }
        let coord = maven_coord(&group, &artifact);
        for n in notes.iter().filter(|n| n.starts_with("group of")) {
            out.diag(
                sc.file.at(None),
                Severity::Warn,
                DiagCode::UnevaluatedExpression,
                format!("{n}; published as {coord} through a fallback group, which may be wrong"),
            );
        }
        by_coord.entry(coord.clone()).or_insert(module);
        out.publication(Publication {
            module,
            coordinate: coord,
            version,
            confidence: if exact {
                Confidence::Exact
            } else {
                Confidence::Inferred
            },
            // The line that declares the artifactId (TODO: a project that no
            // settings file names, or whose include needs evaluation, still
            // cites its build file without a line).
            provenance: artifact_at.unwrap_or_else(|| sc.file.at(None)),
        });
    }

    // Of a script that is applied by path the rules count, and the versions that
    // it says. What it declares itself is no row of the projects that apply it.
    let mut told: BTreeSet<usize> = BTreeSet::new();
    for p in g.projects.iter().filter(|p| !p.bare) {
        let from = g.scripts.get(p.script).map(|s| &s.facts.apply_from);
        let applied = from.into_iter().flatten().take(MAX_REACHED);
        told.extend(applied.filter_map(|a| g.script_at(p, &a.from)));
    }
    for sc in told.into_iter().filter_map(|s| g.scripts.get(s)) {
        if let Some(d) = sc.facts.deps.iter().find(|d| !d.buildscript) {
            out.diag(
                at(sc.file, d.line),
                Severity::Info,
                DiagCode::UnevaluatedExpression,
                "the dependencies of a script that is applied by path are not listed for the projects that apply it".into(),
            );
        }
    }

    // Dependencies.
    let shape_of = |sc: &Script<'_>| {
        super::gradle_published::shape(sc.text, sc.file.path.ends_with(".kts"), limits.max_nesting)
    };
    // Each project script's shape, read once. A cross-project block in any
    // other project script of the same build (`subprojects {}` of an
    // intermediate parent, `project(":x") {}` or `configure(...) {}` from
    // anywhere) may apply plugins to, or rewrite the publication of, a
    // project: every project of that build loses its rule-based verdicts.
    // The settings script's `gradle.allprojects {}` / `beforeProject {}`
    // counts too.
    let shapes: HashMap<usize, super::gradle_published::Shape> = g
        .projects
        .iter()
        .filter(|p| !p.bare)
        .map(|p| p.script)
        .chain(g.settings.values().copied())
        .filter_map(|i| g.scripts.get(i).map(|sc| (i, shape_of(sc))))
        .collect();
    let cross_scripts: Vec<(&str, usize)> = g
        .projects
        .iter()
        .filter(|p| shapes.get(&p.script).is_some_and(|sh| sh.cross_project))
        .map(|p| (p.root.as_str(), p.script))
        .chain(
            g.settings
                .iter()
                .filter(|(_, i)| {
                    shapes
                        .get(i)
                        .is_some_and(|sh| sh.cross_project || sh.rewrites)
                })
                .map(|(root, i)| (root.as_str(), *i)),
        )
        .collect();
    let mut beside_left = MAX_BESIDE;
    let mut others_left = MAX_BESIDE;
    let plugins: HashSet<usize> = g.conventions.values().copied().collect();
    // Whether no script is found that looks like that of one of the projects
    // which a block names. It is then for each that it can be.
    let lost: std::cell::RefCell<HashMap<*const Spread, bool>> = Default::default();
    let is_lost = |q: &Project, sp: &Spread| {
        let key = std::ptr::from_ref(sp);
        if let Some(known) = lost.borrow().get(&key) {
            return *known;
        }
        let of_one = |path: &String| Spread {
            over: Over::Only(vec![path.clone()]),
            only: Vec::new(),
            ..sp.clone()
        };
        // The one in a folder that is not known can be any script.
        let layout = g.layouts.get(&q.build);
        let anywhere =
            |path: &String| path.starts_with(':') && layout.is_some_and(|l| l.is_anywhere(path));
        let is = match &sp.over {
            Over::Only(paths) if paths.iter().any(anywhere) => true,
            Over::Only(paths) => paths.iter().map(of_one).any(|sp| {
                let looks = |p: &Project| {
                    !p.bare && !p.perhaps && g.seems_to_cover(Some(q), p, &sp).is_some()
                };
                g.spend(g.projects.len()) && !g.projects.iter().any(looks)
            }),
            _ => false,
        };
        lost.borrow_mut().insert(key, is);
        is
    };
    // Script -> what its project is in other builds.
    let mut beside: HashMap<usize, Vec<usize>> = HashMap::new();
    // Script -> the root project that it is of too.
    let mut root_too: HashMap<usize, &Project> = HashMap::new();
    // Build root -> how many scripts of projects it has.
    let mut of_root: HashMap<&str, usize> = HashMap::new();
    for (i, p) in g.projects.iter().enumerate() {
        match p.again {
            Some(Again::Beside) => beside.entry(p.script).or_default().push(i),
            Some(Again::Root) => {
                root_too.insert(p.script, p);
            }
            None => {}
        }
        *of_root.entry(&p.root).or_default() += usize::from(p.module.is_some());
    }
    // Whether a block for others in one of them reaches any project.
    let reached: std::cell::RefCell<HashMap<*const Spread, bool>> = Default::default();
    for p in &g.projects {
        let (Some(module), Some(sc)) = (p.module, g.scripts.get(p.script)) else {
            continue;
        };
        let f = sc.file;
        // Published form (agent-tools §5.1): the project's precondition and
        // its own script's shape. Every input is in this snapshot.
        let own_shape = shapes.get(&p.script).cloned().unwrap_or_default();
        let root_cross = cross_scripts
            .iter()
            .any(|(root, i)| *root == p.root && *i != p.script);
        let mut ids = g.plugin_ids(p, p.script);
        // A catalog alias that names no catalog plugin is an unknown plugin.
        let aliases = sc
            .facts
            .plugins
            .iter()
            .filter(|u| u.alias.is_some())
            .count();
        if ids.len() < sc.facts.applied.len() + aliases {
            ids.push("<unresolved plugin alias>".into());
        }
        let pre = super::gradle_published::precondition(
            &ids,
            !g.conventions_of(p.script).is_empty(),
            !sc.facts.apply_from.is_empty(),
            root_cross,
            &own_shape,
        );
        // Plugins.
        for u in &sc.facts.plugins {
            let note = |out: &mut Out<'_>, n: &Notation| {
                emit(
                    out,
                    &g,
                    module,
                    n,
                    Scope::Build,
                    f,
                    u.line,
                    &published,
                    &by_coord,
                    None,
                )
            };
            if let Some(alias) = &u.alias {
                let chain = ident_chain(alias);
                if let (Some(cat_name), Some("plugins")) =
                    (chain.first(), chain.get(1).map(String::as_str))
                {
                    let raw = chain.join(".");
                    match g.catalog(p, cat_name).and_then(|c| {
                        c.plugins
                            .get(&alias_key(&chain.get(2..).unwrap_or(&[]).join(".")))
                    }) {
                        Some(pl) => {
                            let n = plugin_coord(
                                &pl.id,
                                pl.version.clone(),
                                &raw,
                                DepSource::VersionCatalog,
                            );
                            note(out, &n);
                        }
                        None => {
                            out.diag(
                                at(f, u.line),
                                Severity::Warn,
                                DiagCode::UnknownCatalogAlias,
                                format!("{raw} is not in a catalog"),
                            );
                        }
                    }
                }
                continue;
            }
            let Some(id) = &u.id else {
                continue;
            };
            if !id.contains('.') || g.conventions.contains_key(id) {
                continue; // core or in-repo convention plugin
            }
            let version = u.version.as_ref().map(|v| match g.resolve_val(p, v) {
                Ok(s) => {
                    let (c, reason) = version_constraint(&s);
                    Versioned { raw: c.raw, reason }
                }
                Err(e) => Versioned {
                    raw: match v {
                        Val::Lit { text, .. } => text.clone(),
                        Val::Ref(r) | Val::Computed(r) => r.clone(),
                    },
                    reason: Some(e),
                },
            });
            let n = plugin_coord(id, version, &format!("id({id:?})"), DepSource::Declared);
            note(out, &n);
        }
        // Declarations, then those of applied convention plugins (cited
        // in the convention file), then the build root's cross-project
        // blocks that reach this project (cited in the root script), and
        // those of the other projects. Each project keeps the blocks that
        // include itself, and those that reach no project found in the build
        // (never dropped for want of one).
        // The same project in other builds.
        let same = beside.get(&p.script).into_iter().flatten();
        let beside: Vec<&Project> = same.filter_map(|i| g.projects.get(*i)).collect();
        let as_root = root_too.get(&p.script).copied();
        let reaches_other = |sp: &Spread| {
            // What it says as the root project of a build of its own is for the
            // projects of that.
            let by = |of: &Project, q: &Project| g.seems_to_cover(Some(of), q, sp).is_some();
            g.projects.iter().any(|q| {
                q.script != p.script
                    && (q.module.is_some() || q.again == Some(Again::Beside))
                    && (by(p, q) || as_root.is_some_and(|root| by(root, q)))
            })
        };
        // What a project without a script gets from this one stands here, and
        // what it may get where no other project gets that.
        let bare_of: std::cell::RefCell<HashMap<*const Spread, bool>> = Default::default();
        let reaches_bare = |sp: &Spread| {
            let key = std::ptr::from_ref(sp);
            if let Some(known) = bare_of.borrow().get(&key) {
                return *known;
            }
            let named = |v: &&Project| v.bare && v.name != SOME;
            let reaches = g.spend(g.projects.len())
                && (g.projects.iter().filter(named))
                    .any(|v| g.covers(Some(p), v, sp).is_some_and(|known| known));
            bare_of.borrow_mut().insert(key, reaches);
            reaches
        };
        // The same of a plugin that other projects get too.
        let applied_reaches = |s: usize, sp: &Spread| {
            let key = std::ptr::from_ref(sp);
            if let Some(known) = reached.borrow().get(&key) {
                return *known;
            }
            let all = g.crossers.get(&p.root).map_or(&[][..], Vec::as_slice);
            let with = (all.iter()).filter(|c| c.scripts.iter().any(|(of, _)| *of == s));
            let mut with = with.filter_map(|c| g.projects.get(c.project));
            let reaches = g.spend(all.len())
                && with.any(|q| g.any_covered(q, sp, Gradle::seems_to_cover).is_some());
            reached.borrow_mut().insert(key, reaches);
            reaches
        };
        let mut sources: Vec<usize> = vec![p.script];
        sources.extend(g.conventions_for(p));
        // Whether what the script `s` of this project says is for it.
        let for_own = |s: usize, spread: &Option<Spread>| {
            (spread.as_ref()).is_none_or(|sp| {
                sp.over == Over::Any
                    || g.seems_to_cover(Some(p), p, sp).is_some()
                    || (s == p.script && reaches_bare(sp))
                    || !(if s == p.script {
                        reaches_other(sp)
                    } else {
                        applied_reaches(s, sp)
                    })
            })
        };
        let from = |script: usize, q: &Project, p: &Project, d: &RawGradleDep| {
            let covered = |sp: &Spread| {
                // One that is not known may be any that the script is above of.
                // What a plugin says so is for those that get it.
                if sp.over == Over::Any {
                    let above = q.at == ":"
                        || (p.at.strip_prefix(&q.at)).is_some_and(|rest| rest.starts_with(':'));
                    return script == q.script && above && q.build == p.build;
                }
                sp.over != Over::Any
                    && (g.seems_to_cover(Some(q), p, sp).is_some()
                        || (!p.known && is_lost(q, sp) && g.covers(Some(q), p, sp).is_some()))
            };
            g.runs_in(q, &d.given) && d.spread.as_ref().is_some_and(covered)
        };
        let runs = |given: &[Pred]| g.runs_in(p, given);
        let own = sources
            .iter()
            .filter_map(|&s| Some((s, g.scripts.get(s)?)))
            .flat_map(|(i, s)| {
                (s.facts.deps.iter())
                    .filter(move |d| runs(&d.given) && for_own(i, &d.spread))
                    .map(move |d| (i, p, d, s.file))
            });
        let mut inherited: Vec<(usize, &Project, &RawGradleDep, &SourceFile)> = Vec::new();
        let mut of_others: Vec<(usize, &Project, &RawGradleDep, &SourceFile)> = Vec::new();
        for p in beside.iter().copied().chain([p]) {
            let root = g.root_project(&p.root).filter(|r| r.script != p.script);
            if let Some((r, rs)) = root.and_then(|r| Some((r, g.scripts.get(r.script)?))) {
                let deps = rs.facts.deps.iter().filter(|d| from(r.script, r, p, d));
                inherited.extend(deps.map(|d| (r.script, r, d, rs.file)));
            }
            for crosser in g.crossers.get(&p.root).into_iter().flatten() {
                let q = g.projects.get(crosser.project);
                let Some(q) = q.filter(|q| q.script != p.script) else {
                    continue;
                };
                // Its own script, and the convention plugins that it gets.
                let own = (q.path != ":").then_some(q.script);
                let gets =
                    (crosser.scripts.iter().map(|(s, _)| *s)).filter(|s| plugins.contains(s));
                let scripts = own.into_iter().chain(gets);
                let of = |s: usize| Some((s, g.scripts.get(s)?));
                let scripts: Vec<(usize, &Script<'_>)> = scripts.filter_map(of).collect();
                let count = |s: &Script<'_>| s.facts.for_others[0].len();
                let more = scripts.iter().map(|(_, s)| count(s)).sum();
                let Some(left) = others_left.checked_sub(more) else {
                    out.diag(
                    sc.file.at(None),
                    Severity::Warn,
                    DiagCode::CountCap,
                    "too many blocks for other projects; some of their dependencies are left out"
                        .to_string(),
                );
                    break;
                };
                others_left = left;
                for (script, qs) in scripts {
                    let [deps, _, _] = &qs.facts.for_others;
                    let deps = deps.iter().filter_map(|k| qs.facts.deps.get(*k));
                    of_others.extend(
                        deps.filter(|d| from(script, q, p, d))
                            .map(|d| (script, q, d, qs.file)),
                    );
                }
            }
        }
        // A plugin that several projects get says the same once.
        // The projects without a script whose rows are kept here, and what the
        // project is in other builds.
        let mut bare: Vec<&Project> = beside.clone();
        let mut bare_known: HashSet<usize> = HashSet::new();
        let mut bare_unread = false;
        let mut last_spread: Option<&Spread> = None;
        // The packages of which it is not known that this project, or one
        // without a script whose rows are kept here, has them.
        let mut unplaced: BTreeSet<String> = BTreeSet::new();
        let mut placed: BTreeSet<String> = BTreeSet::new();
        let reaches_any_other = of_root.get(p.root.as_str()).is_some_and(|n| *n > 1);
        let has_settings = g.layouts.contains_key(&p.root);
        let is_placed = |q: &Project, sp: &Spread, looked: bool| {
            let named = matches!(sp.over, Over::Only(_)) && !looked;
            // One that can be that of a script counts there. One that may not be
            // in the build has what is said of it alone.
            let at_home = |v: &Project| {
                v.bare
                    && v.placed
                    && (!v.perhaps || named)
                    && g.covers(Some(q), v, sp) == Some(true)
            };
            let here = |p: &Project| g.covers(Some(q), p, sp) == Some(true);
            // What is not known to be for another project is for the one whose
            // script it is, unless that is there to say something of others.
            let of_itself = sp.over == Over::Any
                && q.script == p.script
                && !(q.path == ":" && q.script == p.script && reaches_any_other);
            of_itself
                || (!p.perhaps && (here(p) || beside.iter().any(|t| here(t))))
                || (q.script == p.script
                    && (!has_settings
                        || (g.spend(g.projects.len()) && g.projects.iter().any(at_home))))
        };
        let mut last_placed: Option<(*const Spread, bool, bool)> = None;
        let mut said_once: HashSet<*const RawGradleDep> = HashSet::new();
        let mut named: BTreeSet<String> = BTreeSet::new();
        let all = own.chain(inherited).chain(of_others);
        for (script, q, d, f) in all.filter(|(_, _, d, _)| said_once.insert(std::ptr::from_ref(*d)))
        {
            // Of what other scripts say for others nothing is kept here.
            let here = d.spread.as_ref().filter(|sp| sp.over != Over::Any);
            let here = here.filter(|_| sources.contains(&script));
            if let Some(sp) = here.filter(|sp| last_spread.replace(*sp) != Some(*sp)) {
                // Too many of them to look at each.
                bare_unread |= !g.spend(g.projects.len());
                let own = g.seems_to_cover(Some(p), p, sp).is_some();
                for v in g.projects.iter().filter(|_| !bare_unread) {
                    if !v.bare || g.covers(Some(p), v, sp).is_none() {
                        continue;
                    }
                    // Only where no other is known.
                    if v.name == SOME && (own || reaches_bare(sp) || reaches_other(sp)) {
                        continue;
                    }
                    if bare_known.insert(v.script) {
                        bare.push(v);
                    }
                }
            }
            let holds = |cond: &Pred| g.meets(q, cond) == Some(true);
            let looked = d.given.iter().any(Pred::looks_first);
            let is_known = match (&d.spread, last_placed) {
                _ if !d.given.iter().all(holds) => false,
                (None, _) => true,
                (Some(sp), Some((last, of, known))) if std::ptr::eq(last, sp) && of == looked => {
                    known
                }
                (Some(sp), _) => {
                    let known = is_placed(q, sp, looked);
                    last_placed = Some((sp, looked, known));
                    known
                }
            };
            g.at.set(Some(script));
            let scope = config_scope(&d.config, d.buildscript, d.test_set);
            let mut notes: Vec<(DiagCode, String)> = Vec::new();
            if scope == Scope::Other {
                notes.push((
                    DiagCode::UnevaluatedExpression,
                    format!(
                        "configuration {:?} is not a known Gradle configuration (defined in build code?); scope other",
                        d.config
                    ),
                ));
            }
            let ns = g.notations(if d.of_the_script { q } else { p }, d, scope, &mut notes);
            g.at.set(None);
            for (code, msg) in notes {
                let sev = if code == DiagCode::UnevaluatedExpression {
                    Severity::Info
                } else {
                    Severity::Warn
                };
                out.diag(at(f, d.line), sev, code, msg);
            }
            let verdict = match &pre {
                _ if d.buildscript || d.test_set => None,
                None => None,
                // A row from a convention plugin or the root's
                // cross-project block: the precondition already failed.
                Some(_) if f.path != sc.file.path => Some(Published::unchecked(
                    crate::model::published_why::CONVENTION_PLUGIN,
                    Vec::new(),
                )),
                Some(pre) => {
                    super::gradle_published::row_verdict(pre, &own_shape, &d.config, d.line)
                }
            };
            for (n, s) in ns {
                let package = Some(row_name(&g, &n, &published));
                let of = if is_known { &mut placed } else { &mut unplaced };
                of.extend(package.clone());
                named.extend(package);
                // Platform rows keep today's verdict (`not_computed`).
                let v = verdict.clone().filter(|_| s != Scope::Import);
                emit(out, &g, module, &n, s, f, d.line, &published, &by_coord, v);
            }
        }
        if bare_unread {
            for name in named {
                out.together(module, name, vec![Together::unknown()]);
            }
            continue;
        }
        for name in unplaced.difference(&placed) {
            out.together(module, name.clone(), vec![Together::unknown()]);
            named.remove(name);
        }
        let own = g.said(p, &mut beside_left).stated;
        if bare.is_empty() {
            for (name, stated) in own {
                if named.contains(&name)
                    && stated.iter().any(|s| s.dependency)
                    && let Some(together) = together(&stated)
                {
                    out.together(module, name, together);
                }
            }
            continue;
        }
        // Each of those projects can take another version.
        let mut all = vec![own];
        all.extend(bare.iter().map(|v| g.said(v, &mut beside_left).stated));
        for name in named {
            let of = all.iter().filter_map(|said| said.get(&name));
            let of = of.filter(|stated| stated.iter().any(|s| s.dependency));
            let of: Vec<&[Stated]> = of.map(Vec::as_slice).collect();
            if let Some(together) = together_of(&of).filter(|_| !of.is_empty()) {
                out.together(module, name, together);
            }
        }
    }

    // Lockfiles.
    for (f, text) in lockfiles {
        let dir = dirname(&f.path);
        let Some(module) = g
            .projects
            .iter()
            .find(|p| p.dir == dir)
            .and_then(|p| p.module)
        else {
            out.diag(
                f.at(None),
                Severity::Info,
                DiagCode::ParseError,
                crate::model::unclaimed_lock::GRADLE.into(),
            );
            continue;
        };
        let buildscript = basename(&f.path).starts_with("buildscript");
        for (n, line) in text.lines().enumerate() {
            let line_no = u32::try_from(n + 1).unwrap_or(u32::MAX);
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') || l.starts_with("empty=") {
                continue;
            }
            let (gav, confs) = l.split_once('=').unwrap_or((l, ""));
            let mut it = gav.split(':');
            let (Some(gr), Some(a), Some(v)) = (it.next(), it.next(), it.next()) else {
                out.diag(
                    at(f, line_no),
                    Severity::Warn,
                    DiagCode::ParseError,
                    format!("not a g:a:v lock line: {l:?}"),
                );
                continue;
            };
            let scope = lock_scope(confs, buildscript);
            let coord = maven_coord(gr, a);
            let target = match by_coord.get(&coord) {
                Some(&m) if m != module => Resolution::InternalResolved { module: m },
                _ => Resolution::Pending,
            };
            let mut d = dep(
                module,
                coord,
                format!("{gr}:{a}"),
                None,
                scope,
                DepSource::Locked,
                target,
                at(f, line_no),
            );
            d.locked_version = Some(v.to_string());
            out.dependency(d);
        }
    }
}

/// The name of the coordinate that a row for `n` has.
fn row_name(g: &Gradle<'_>, n: &Notation, published: &HashMap<usize, Coordinate>) -> String {
    match n {
        Notation::Coord {
            group, artifact, ..
        } if group.is_empty() => Coordinate::new(Ecosystem::Maven, artifact).name,
        Notation::Coord {
            group, artifact, ..
        } => maven_coord(group, artifact).name,
        Notation::Project { target, raw, .. } => {
            let of = target.and_then(|t| Some((t, g.projects.get(t)?)));
            match of {
                Some((t, tp)) => project_coordinate(tp, published.get(&t)).name,
                None => Coordinate::new(Ecosystem::Maven, raw).name,
            }
        }
    }
}

/// The coordinate of a project: the one that it publishes, or one by its path.
fn project_coordinate(p: &Project, published: Option<&Coordinate>) -> Coordinate {
    published.cloned().unwrap_or_else(|| {
        let name = format!("{}{}", basename(&p.root), p.path);
        Coordinate::new(Ecosystem::Maven, &name)
    })
}

#[allow(clippy::too_many_arguments)]
fn emit(
    out: &mut Out<'_>,
    g: &Gradle<'_>,
    module: ModuleIdx,
    n: &Notation,
    scope: Scope,
    f: &SourceFile,
    line: u32,
    published: &HashMap<usize, Coordinate>,
    by_coord: &HashMap<Coordinate, ModuleIdx>,
    verdict: Option<Published>,
) {
    match n {
        Notation::Coord {
            group,
            artifact,
            version,
            raw,
            coord_reason,
            source,
        } => {
            let constraint = version.as_ref().map(|v| Constraint {
                raw: v.raw.clone(),
                parsed: v.reason.is_none(),
            });
            let capped = coord_reason
                .iter()
                .chain(version.iter().filter_map(|v| v.reason.as_ref()))
                .any(|r| r.contains(EXPANSION_CAP));
            if capped {
                out.diag(
                    at(f, line),
                    Severity::Warn,
                    DiagCode::DepthCap,
                    format!("{raw}: template expansion hit the work or length cap"),
                );
            }
            if let (Some(v), None) = (version, coord_reason) {
                if let Some(r) = &v.reason {
                    out.diag(
                        at(f, line),
                        Severity::Info,
                        DiagCode::UnevaluatedExpression,
                        format!("{group}:{artifact}: {r}"),
                    );
                }
            }
            let (coordinate, target) = match coord_reason {
                Some(reason) => (
                    if group.is_empty() {
                        Coordinate::new(Ecosystem::Maven, artifact)
                    } else {
                        maven_coord(group, artifact)
                    },
                    Resolution::Unresolved {
                        reason: reason.clone(),
                    },
                ),
                None => {
                    let c = maven_coord(group, artifact);
                    let t = match by_coord.get(&c) {
                        Some(&m) if m != module => Resolution::InternalResolved { module: m },
                        _ => Resolution::Pending,
                    };
                    (c, t)
                }
            };
            let mut d = dep(
                module,
                coordinate,
                raw.clone(),
                constraint,
                scope,
                *source,
                target,
                at(f, line),
            );
            d.published = verdict;
            out.dependency(d);
        }
        Notation::Project { target, raw, .. } => {
            let (coordinate, resolution) =
                match target.and_then(|t| g.projects.get(t).map(|p| (t, p))) {
                    Some((t, tp)) => {
                        let c = project_coordinate(tp, published.get(&t));
                        match tp.module {
                            Some(m) => (c, Resolution::InternalResolved { module: m }),
                            None => (c, Resolution::Pending),
                        }
                    }
                    None => (
                        Coordinate::new(Ecosystem::Maven, raw),
                        Resolution::Unresolved {
                            reason: format!("{raw} matches no project in this build"),
                        },
                    ),
                };
            if matches!(resolution, Resolution::InternalResolved { module: m } if m == module) {
                return;
            }
            let mut d = dep(
                module,
                coordinate,
                raw.clone(),
                None,
                scope,
                DepSource::Declared,
                resolution,
                at(f, line),
            );
            d.published = verdict;
            out.dependency(d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::normalize_path;
    use super::*;

    fn ids(toks: &[Tok]) -> Vec<&str> {
        toks.iter().map(|t| t.text.as_str()).collect()
    }

    #[test]
    fn lexer_handles_strings_templates_and_comments() {
        let src = "// c\n/* a /* b */ x */ api(\"g:a:${v(\"x\")}\") 'lit$' \"\\$no\" `java-library` 1.2\n";
        let t = lex(src, true, 8);
        assert_eq!(
            ids(&t),
            [
                "api",
                "(",
                "g:a:${v(\"x\")}",
                ")",
                "lit$",
                "\u{E000}no",
                "java-library",
                "1.2"
            ]
        );
        assert!(t[2].interp && !t[4].interp);
        assert_eq!(t[0].line, 2);
        // A value ends before the dot in Kotlin.
        let of = |kotlin| lex("\"$a.b:$c.\"", kotlin, 8)[0].text.clone();
        assert_eq!(
            (of(true), of(false)),
            ("${a}.b:$c.".into(), "$a.b:$c.".into())
        );
        // Groovy does not nest block comments.
        let g = lex("/* a /* b */ x", false, 8);
        assert_eq!(ids(&g), ["x"]);
        // Never panics on truncated input.
        let src = "dependencies { implementation(\"a:b:${x}\") '''q''' \"\"\"r\"\"\" }";
        for i in 0..=src.len() {
            if let Some(s) = src.get(..i) {
                let toks = lex(s, true, 8);
                let _ = matching(&toks);
                let _ = scan(s, true, ScriptKind::ScriptPlugin, 8);
                let _ = scan(s, false, ScriptKind::Settings, 8);
            }
        }
    }

    #[test]
    fn split_notation_respects_templates() {
        assert_eq!(split_notation("g:a:${x:y}"), ["g", "a", "${x:y}"]);
        assert_eq!(split_notation("g:a"), ["g", "a"]);
    }

    #[test]
    fn scope_from_configuration_names() {
        assert_eq!(config_scope("implementation", false, false), Scope::Compile);
        assert_eq!(config_scope("api", false, false), Scope::Compile);
        assert_eq!(
            config_scope("testImplementation", false, false),
            Scope::Test
        );
        assert_eq!(
            config_scope("androidTestImplementation", false, false),
            Scope::Test
        );
        assert_eq!(config_scope("compileOnly", false, false), Scope::Provided);
        assert_eq!(config_scope("runtimeOnly", false, false), Scope::Runtime);
        assert_eq!(config_scope("kapt", false, false), Scope::Build);
        assert_eq!(config_scope("ksp", false, false), Scope::Build);
        assert_eq!(
            config_scope("annotationProcessor", false, false),
            Scope::Build
        );
        assert_eq!(config_scope("classpath", true, false), Scope::Build);
        assert_eq!(config_scope("implementation", false, true), Scope::Test);
        // Legacy and source-set configurations.
        assert_eq!(config_scope("compile", false, false), Scope::Compile);
        assert_eq!(config_scope("testCompile", false, false), Scope::Test);
        assert_eq!(config_scope("commonMainApi", false, false), Scope::Compile);
        assert_eq!(
            config_scope("jvmMainImplementation", false, false),
            Scope::Compile
        );
        assert_eq!(
            config_scope("debugImplementation", false, false),
            Scope::Compile
        );
        assert_eq!(
            config_scope("compileOnlyApi", false, false),
            Scope::Provided
        );
        assert_eq!(
            config_scope("jvmMainCompileOnly", false, false),
            Scope::Provided
        );
        assert_eq!(
            config_scope("providedCompile", false, false),
            Scope::Provided
        );
        assert_eq!(config_scope("runtime", false, false), Scope::Runtime);
        assert_eq!(config_scope("shadow", false, false), Scope::Runtime);
        assert_eq!(config_scope("shadowed", false, false), Scope::Compile);
        assert_eq!(config_scope("optional", false, false), Scope::Optional);
        assert_eq!(config_scope("testFixturesApi", false, false), Scope::Test);
        // Tooling and development-only configurations are never compile.
        for tool in [
            "checkstyle",
            "pmd",
            "spotbugsPlugins",
            "jacocoAgent",
            "detektPlugins",
        ] {
            assert_eq!(
                config_scope(tool, false, false),
                Scope::BuildPlugin,
                "{tool}"
            );
        }
        assert_eq!(
            config_scope("dokkaHtmlPlugin", false, false),
            Scope::BuildPlugin
        );
        assert_eq!(config_scope("developmentOnly", false, false), Scope::Dev);
        assert_eq!(config_scope("jmh", false, false), Scope::Dev);
        assert_eq!(config_scope("jmhImplementation", false, false), Scope::Dev);
        // Configurations defined in build code are not guessed.
        for custom in ["osgiVerification", "openapi", "javaagent", "myHelper"] {
            assert_eq!(config_scope(custom, false, false), Scope::Other, "{custom}");
        }
    }

    #[test]
    fn lockfile_scope_takes_the_strongest_configuration() {
        assert_eq!(
            lock_scope("compileClasspath,testRuntimeClasspath", false),
            Scope::Compile
        );
        assert_eq!(lock_scope("runtimeClasspath", false), Scope::Runtime);
        assert_eq!(
            lock_scope("testCompileClasspath,testRuntimeClasspath", false),
            Scope::Test
        );
        assert_eq!(lock_scope("checkstyle", false), Scope::BuildPlugin);
        assert_eq!(lock_scope("osgiVerification", false), Scope::Other);
        assert_eq!(lock_scope("", false), Scope::Compile);
        assert_eq!(lock_scope("compileClasspath", true), Scope::Build);
    }

    #[test]
    fn script_kinds_from_paths() {
        assert_eq!(script_kind("build.gradle.kts"), Some(ScriptKind::Build));
        assert_eq!(script_kind("a/build.gradle"), Some(ScriptKind::Build));
        assert_eq!(script_kind("settings.gradle"), Some(ScriptKind::Settings));
        assert_eq!(
            script_kind("junit-bom/junit-bom.gradle.kts"),
            Some(ScriptKind::Build)
        );
        assert_eq!(
            script_kind("build-logic/src/main/kotlin/okhttp.base-conventions.gradle.kts"),
            Some(ScriptKind::Convention)
        );
        assert_eq!(
            script_kind("gradle/publish.gradle"),
            Some(ScriptKind::ScriptPlugin)
        );
        assert_eq!(script_kind("x/y.settings.gradle.kts"), None);
        assert_eq!(script_kind("pom.xml"), None);
    }

    #[test]
    fn properties_parse() {
        let p = parse_properties("# c\nGROUP=com.x\nVERSION_NAME : 1.0\nlong=a\\\n  b\n!bang\n");
        assert_eq!(p.get("GROUP").map(String::as_str), Some("com.x"));
        assert_eq!(p.get("VERSION_NAME").map(String::as_str), Some("1.0"));
        assert_eq!(p.get("long").map(String::as_str), Some("ab"));
        assert_eq!(p.len(), 3);
    }

    #[test]
    fn normalize_helpers() {
        assert_eq!(normalize_path("a/./b/../c").as_deref(), Some("a/c"));
        assert_eq!(normalize_path("../x"), None);
        assert_eq!(
            loose("mockwebserver3-junit5"),
            loose("mockwebserver3Junit5")
        );
        assert_eq!(alias_key("okhttp-client"), alias_key("okhttp.client"));
        assert_eq!(alias_key("kotlin_stdLib"), "kotlin.stdlib");
    }
}
