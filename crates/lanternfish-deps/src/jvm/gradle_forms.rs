//! The forms of a Gradle rule that are understood in full.
//!
//! A rule counts for one package, one project or one configuration only where
//! each token of it belongs to one of the forms in this file: the statements
//! and conditions of a rule's closure ([`Closure`]), the members of what the
//! closure is run on ([`is_known_member`]), and the blocks that surely run
//! ([`runs_once`]). There is no list of forms that are refused. A token that
//! is in none of the lists here takes away all that the rule says of itself:
//! it may then hold for anything.
//!
//! Nothing is evaluated. What a condition asks beside the group and the name
//! of a package is kept as one that may hold or not.

use std::collections::HashMap;
use std::sync::Arc;

use super::gradle::{Kind, NO_MATCH, Tok, lex, split_commas};
use super::gradle_receivers::split_twice;
use super::gradle_scripts::Package;

// ---------------------------------------------------------------- the lists

/// Calls that read a value and change nothing, whatever they are called on.
const READS: &[&str] = &[
    "startsWith",
    "endsWith",
    "contains",
    "containsKey",
    "equals",
    "equalsIgnoreCase",
    "matches",
    "isEmpty",
    "isNotEmpty",
    "isBlank",
    "isNotBlank",
    "isNullOrEmpty",
    "toString",
    "trim",
    "toLowerCase",
    "toUpperCase",
    "lowercase",
    "uppercase",
    "substring",
    "replace",
    "replaceFirst",
    "replaceAll",
    "removePrefix",
    "removeSuffix",
    "split",
    "tokenize",
    "size",
    "get",
    "getAt",
    "getValue",
    "getOrNull",
    "getOrElse",
    "getOrDefault",
    "orNull",
    "hasProperty",
    "findProperty",
    "property",
    "getProperty",
    "gradleProperty",
    "findVersion",
    "findLibrary",
    "listOf",
    "setOf",
    "mapOf",
    "getRequested",
    "getCandidate",
    "getGroup",
    "getName",
    "getModule",
    "getVersion",
    "getModuleIdentifier",
];

/// Words between two values.
const BETWEEN: &[&str] = &["in", "instanceof", "is", "as", "to"];

/// Words that are no value, and so none that a condition or an argument has.
const NO_VALUE: &[&str] = &[
    "if",
    "else",
    "for",
    "while",
    "do",
    "when",
    "switch",
    "case",
    "default",
    "try",
    "catch",
    "finally",
    "throw",
    "return",
    "assert",
    "new",
    "break",
    "continue",
    "def",
    "val",
    "var",
    "fun",
    "class",
    "object",
    "synchronized",
];

/// Calls that only write a text.
const WRITES: &[&str] = &["println", "print"];
const LOGS: &[&str] = &["lifecycle", "info", "debug", "warn", "quiet", "error"];

/// Parts of `substitute module("g:a") using module("g:b:1") because "x"`.
const SUBSTITUTES: &[&str] = &[
    "substitute",
    "using",
    "with",
    "because",
    "module",
    "project",
    "platform",
    "withClassifier",
    "withoutClassifier",
    "withoutArtifactSelectors",
];

/// What a `ResolutionStrategy` has. Those that say something of versions are
/// read where they stand.
const OF_A_STRATEGY: &[&str] = &[
    "force",
    "forcedModules",
    "setForcedModules",
    "eachDependency",
    "dependencySubstitution",
    "componentSelection",
    "failOnVersionConflict",
    "failOnDynamicVersions",
    "failOnChangingVersions",
    "failOnNonReproducibleResolution",
    "activateDependencyLocking",
    "deactivateDependencyLocking",
    "disableDependencyVerification",
    "enableDependencyVerification",
    "cacheDynamicVersionsFor",
    "cacheChangingModulesFor",
    "sortArtifacts",
    "useGlobalDependencySubstitutionRules",
];

/// What a `Configuration` has. Those that say something of versions are read
/// where they stand.
const OF_A_CONFIGURATION: &[&str] = &[
    "resolutionStrategy",
    "exclude",
    "extendsFrom",
    "setExtendsFrom",
    "attributes",
    "outgoing",
    "incoming",
    "artifacts",
    "allArtifacts",
    "dependencies",
    "allDependencies",
    "dependencyConstraints",
    "allDependencyConstraints",
    "withDependencies",
    "defaultDependencies",
    "description",
    "setDescription",
    "setTransitive",
    "setVisible",
    "setCanBeResolved",
    "setCanBeConsumed",
    "setCanBeDeclared",
    "getName",
    "name",
    "files",
    "fileCollection",
    "resolve",
    "resolvedConfiguration",
    "hierarchy",
    "asPath",
    "singleFile",
    "isEmpty",
    "isCanBeResolved",
    "isCanBeConsumed",
    "transitive",
    "visible",
    "canBeResolved",
    "canBeConsumed",
];

/// Calls that say something wherever they are, and nothing of versions.
const ANYWHERE: &[&str] = &[
    "println",
    "print",
    "file",
    "files",
    "zipTree",
    "tarTree",
    "withVariantsFromConfiguration",
    "addVariantsFromConfiguration",
    "uri",
    "listOf",
    "setOf",
    "module",
    "project",
    "let",
    "also",
    "run",
    "apply",
    "with",
    "takeIf",
    "takeUnless",
    "runCatching",
    "add",
    "afterEvaluate",
];

/// Members of the first receiver that are known to leave what is said of
/// versions as it is, or are read where they stand.
pub(super) fn is_known_member(of_a_strategy: bool, name: &str) -> bool {
    // `isDeprecated()` only asks.
    let asks = |is: &str| {
        name.strip_prefix(is)
            .is_some_and(|rest| rest.starts_with(char::is_uppercase))
    };
    asks("is")
        || ANYWHERE.contains(&name)
        || NO_VALUE.contains(&name)
        || if of_a_strategy {
            OF_A_STRATEGY.contains(&name)
        } else {
            OF_A_CONFIGURATION.contains(&name)
        }
}

/// Blocks that run once, where they stand, whenever the script does. Those of
/// projects and configurations are not here: what they are run on is read.
const RUN_ONCE: &[&str] = &[
    "ext",
    "extra",
    "java",
    "javaPlatform",
    "kotlin",
    "groovy",
    "scala",
    "android",
    "sourceSets",
    "repositories",
    "publishing",
    "publications",
    "components",
    "modules",
    "attributesSchema",
    "artifacts",
    "tasks",
    "task",
    "base",
    "application",
    "testing",
    "suites",
    "toolchain",
    "dependencyLocking",
    "pluginManagement",
    "dependencyResolutionManagement",
    "versionCatalogs",
    "plugins",
    "gradlePlugin",
    "jvmToolchain",
    "version",
    "attributes",
    "capabilities",
    "exclude",
    "because",
    "artifact",
    "extensions",
    "getting",
    "creating",
];

/// Blocks whose elements are named by the script itself: `sourceSets { it {`.
const NAMED_BY_THE_SCRIPT: &[&str] = &["sourceSets", "suites", "publications", "versionCatalogs"];

/// Calls that give one element of such a container, which there is then.
const ONE_OF_THEM: &[&str] = &["getByName", "named", "create", "register", "maybeCreate"];

/// Whether the block of the call `name` surely runs, whose callee has no
/// receiver that is read, in the block of the call `around`.
pub(super) fn runs_once(name: &str, around: &str, of_a_container: impl Fn(&str) -> bool) -> bool {
    RUN_ONCE.contains(&name)
        || (NAMED_BY_THE_SCRIPT.contains(&around)
            && (ONE_OF_THEM.contains(&name) || !of_a_container(name)))
}

// ---------------------------------------------------------------- conditions

/// What a condition asks of a text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Is {
    Text(String),
    Starts(String),
    Ends(String),
    Has(String),
}

impl Is {
    fn of(&self, text: &str) -> bool {
        match self {
            Is::Text(t) => t == text,
            Is::Starts(t) => text.starts_with(t.as_str()),
            Is::Ends(t) => text.ends_with(t.as_str()),
            Is::Has(t) => text.contains(t.as_str()),
        }
    }
}

/// A condition on a requested package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cond {
    Group(Is),
    Name(Is),
    /// Of `g:a`.
    Module(Is),
    // Shared, as each step below a condition has it.
    Not(Arc<Cond>),
    All(Vec<Arc<Cond>>),
    One(Vec<Arc<Cond>>),
    /// It goes by the group and the name, and is not read.
    ByName,
    /// It is the package that an expression names, as `libs.x.get()`.
    Of(Vec<Tok>),
    /// It may hold for some requests of a package and not for others.
    Open,
}

/// Whether a condition holds for a package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holds {
    Yes,
    No,
    Maybe,
    /// For some requests of it, and not for others.
    ByRequest,
}

impl Cond {
    pub(crate) fn holds(&self, group: &str, name: &str) -> Holds {
        let sure = |yes| if yes { Holds::Yes } else { Holds::No };
        // `end` ends the search, and else the least certain counts.
        let search = |all: &[Arc<Cond>], end: Holds, other: Holds| {
            let mut out = other;
            for one in all {
                match one.holds(group, name) {
                    h if h == end => return end,
                    Holds::ByRequest => out = Holds::ByRequest,
                    Holds::Maybe if out == other => out = Holds::Maybe,
                    _ => {}
                }
            }
            out
        };
        match self {
            Cond::Group(is) => sure(is.of(group)),
            Cond::Name(is) => sure(is.of(name)),
            Cond::Module(is) => sure(is.of(&format!("{group}:{name}"))),
            Cond::Not(one) => match one.holds(group, name) {
                Holds::Yes => Holds::No,
                Holds::No => Holds::Yes,
                other => other,
            },
            Cond::All(all) => search(all, Holds::No, Holds::Yes),
            Cond::One(all) => search(all, Holds::Yes, Holds::No),
            Cond::ByName => Holds::Maybe,
            Cond::Of(_) | Cond::Open => Holds::ByRequest,
        }
    }

    /// That it is this package, as far as it is known.
    pub(crate) fn package(of: &Package) -> Cond {
        let is = |t: &String| match t.strip_suffix('*') {
            Some(start) => Is::Starts(start.to_string()),
            None => Is::Text(t.clone()),
        };
        let group = of.group.as_ref().map(|g| Cond::Group(is(g)));
        let name = of.name.as_ref().map(|n| Cond::Name(is(n)));
        Cond::All(group.into_iter().chain(name).map(Arc::new).collect())
    }

    /// The same with the packages that expressions name. `None`: one of them
    /// is not known.
    pub(crate) fn named(
        self: &Arc<Cond>,
        read: &dyn Fn(&[Tok]) -> Option<Package>,
    ) -> Option<Arc<Cond>> {
        if !self.has_names() {
            return Some(self.clone());
        }
        let all = |of: &[Arc<Cond>]| of.iter().map(|c| c.named(read)).collect::<Option<Vec<_>>>();
        Some(Arc::new(match &**self {
            Cond::Of(expr) => Cond::package(&read(expr)?),
            Cond::Not(one) => Cond::Not(one.named(read)?),
            Cond::All(of) => Cond::All(all(of)?),
            Cond::One(of) => Cond::One(all(of)?),
            other => other.clone(),
        }))
    }

    fn has_names(&self) -> bool {
        match self {
            Cond::Of(_) => true,
            Cond::Not(one) => one.has_names(),
            Cond::All(all) | Cond::One(all) => all.iter().any(|c| c.has_names()),
            _ => false,
        }
    }

    /// How many conditions it is made of.
    pub(crate) fn size(&self) -> usize {
        match self {
            Cond::Not(one) => 1 + one.size(),
            Cond::All(all) | Cond::One(all) => 1 + all.iter().map(|c| c.size()).sum::<usize>(),
            _ => 1,
        }
    }

    /// Whether all of it is read.
    pub(crate) fn is_read(&self) -> bool {
        match self {
            Cond::Group(_) | Cond::Name(_) | Cond::Module(_) => true,
            Cond::Not(one) => one.is_read(),
            Cond::All(all) | Cond::One(all) => all.iter().all(|c| c.is_read()),
            Cond::ByName | Cond::Of(_) | Cond::Open => false,
        }
    }

    /// The group and the name, where only one of each can meet it.
    pub(crate) fn only(&self) -> (Option<&str>, Option<&str>) {
        match self {
            Cond::Group(Is::Text(g)) => (Some(g), None),
            Cond::Name(Is::Text(n)) => (None, Some(n)),
            Cond::Module(Is::Text(m)) => match m.split_once(':') {
                Some((g, n)) => (Some(g), Some(n)),
                None => (None, None),
            },
            Cond::All(all) => all.iter().fold((None, None), |(g, n), one| {
                let (group, name) = one.only();
                (g.or(group), n.or(name))
            }),
            _ => (None, None),
        }
    }
}

// ---------------------------------------------------------------- closures

/// What a rule does with a package that is asked for.
#[derive(Debug, Clone)]
pub(crate) enum Does {
    /// `useVersion(...)`, with its argument.
    Version(Vec<Tok>),
    /// It may put any version or package there, or refuse it.
    Open,
}

/// One step of a rule: what it does where the condition holds.
#[derive(Debug, Clone)]
pub(crate) struct Step {
    pub when: Arc<Cond>,
    pub does: Does,
    pub line: u32,
}

/// Which closure it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Of {
    /// `eachDependency {`
    Requests,
    /// `dependencySubstitution {`
    Substitutions,
    /// `all {` in that.
    Substituted,
    /// `componentSelection {`
    Selections,
    /// `all {` and `withModule("g:a") {` in that.
    Selected,
}

/// What a local name stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Alias {
    /// What is asked for, as `it.requested`.
    Requested,
    Group,
    Name,
    /// Any other value.
    Value,
}

/// Longest closure that is read, in tokens, most steps of one, and how deep
/// its blocks and conditions go.
const MAX_BODY: usize = 4096;
const MAX_STEPS: usize = 128;
const MAX_DEPTH: usize = 16;

/// Most conditions that are kept around one step.
const MAX_PATH: usize = 64;

/// The conditions around a step.
type Path = [Arc<Cond>];

/// The condition that always holds.
fn always() -> Arc<Cond> {
    Arc::new(Cond::All(Vec::new()))
}

/// The one that never does.
fn never() -> Cond {
    Cond::One(Vec::new())
}

fn not(cond: &Arc<Cond>) -> Arc<Cond> {
    Arc::new(Cond::Not(cond.clone()))
}

struct Closure<'t> {
    toks: &'t [Tok],
    m: &'t [usize],
    kotlin: bool,
    of: Of,
    /// The name of the parameter; `None`: `it`, and in Kotlin `this`.
    param: Option<String>,
    names: HashMap<String, Alias>,
    out: Vec<Step>,
}

/// The steps of the closure `toks[a..b]`. `None`: some token of it is in no
/// form that is understood, and it may do anything. `declared` says whether
/// the script gives a name a meaning of its own.
pub(crate) fn steps(
    toks: &[Tok],
    m: &[usize],
    (a, b): (usize, usize),
    of: Of,
    kotlin: bool,
    declared: &dyn Fn(&str) -> bool,
) -> Option<Vec<Step>> {
    if b.saturating_sub(a) > MAX_BODY {
        return None;
    }
    // What has another meaning here than it seems to have.
    const OWN: &[&str] = &[
        "useVersion",
        "useTarget",
        "because",
        "reject",
        "substitute",
        "module",
        "using",
        "withModule",
        "all",
    ];
    if OWN.iter().any(|name| declared(name)) {
        return None;
    }
    // A function of the script that has the name of a known one.
    let calls = |k: usize| toks.get(k + 1).is_some_and(|t| t.is_p('('));
    let own = |k: usize| {
        toks.get(k).is_some_and(|t| {
            let known = READS.contains(&t.text.as_str());
            t.kind == Kind::Ident && known && calls(k) && declared(&t.text)
        })
    };
    if (a..b).any(own) {
        return None;
    }
    let mut names = HashMap::new();
    for name in ["requested", "candidate", "it"] {
        if declared(name) {
            names.insert(name.to_string(), Alias::Value);
        }
    }
    let mut closure = Closure {
        toks,
        m,
        kotlin,
        of,
        param: None,
        names,
        out: Vec::new(),
    };
    closure.whole(a, b, &[])?;
    Some(closure.out)
}

impl Closure<'_> {
    fn tok(&self, k: usize) -> Option<&Tok> {
        self.toks.get(k)
    }

    fn is(&self, k: usize, c: char) -> bool {
        self.tok(k).is_some_and(|t| t.is_p(c))
    }

    fn id(&self, k: usize) -> Option<&str> {
        self.tok(k)
            .filter(|t| t.kind == Kind::Ident)
            .map(|t| t.text.as_str())
    }

    fn close(&self, k: usize) -> Option<usize> {
        self.m.get(k).copied().filter(|c| *c != NO_MATCH && *c > k)
    }

    /// The closure whose body is `toks[a..b]`, with its parameter.
    fn whole(&mut self, a: usize, b: usize, path: &Path) -> Option<()> {
        let mut from = a;
        // `d ->`, `DependencyResolveDetails d ->`, `d: X ->`
        let head = (a..b.min(a + 12)).find(|k| {
            let part = |t: &Tok| t.kind == Kind::Ident || t.is_p(':') || t.is_p('.');
            !self.tok(*k).is_some_and(part)
        });
        let arrow = head.filter(|k| self.is(*k, '-') && self.is(k + 1, '>'));
        if let Some(arrow) = arrow {
            let parts: Vec<&Tok> = self.toks.get(a..arrow)?.iter().collect();
            // With another type it is not called.
            let ty = match self.of {
                Of::Requests => "DependencyResolveDetails",
                Of::Substitutions => "DependencySubstitutions",
                Of::Substituted => "DependencySubstitution",
                Of::Selections => "ComponentSelectionRules",
                Of::Selected => "ComponentSelection",
            };
            let is_type = |of: &[&Tok]| {
                let named = of.iter().all(|t| t.kind == Kind::Ident || t.is_p('.'));
                named
                    && of
                        .last()
                        .is_some_and(|t| t.is_id(ty) || (of.len() == 1 && t.is_id("def")))
            };
            let name = match &parts[..] {
                [] => None,
                [name] if name.kind == Kind::Ident => Some(name),
                [name, colon, of @ ..]
                    if self.kotlin
                        && name.kind == Kind::Ident
                        && colon.is_p(':')
                        && is_type(of) =>
                {
                    Some(name)
                }
                [of @ .., name] if !self.kotlin && name.kind == Kind::Ident && is_type(of) => {
                    Some(name)
                }
                _ => return None,
            };
            self.param = Some(name.map_or(String::new(), |t| t.text.clone()));
            if let Some(name) = name {
                self.names.remove(&name.text);
            }
            from = arrow + 2;
        }
        self.block(from, b, path, 0).map(|_| ())
    }

    /// The statements of `toks[a..b]`, which run where all of `path` holds.
    /// Gives back where they are left early: the conditions of each `return`.
    fn block(&mut self, a: usize, b: usize, path: &Path, depth: usize) -> Option<Vec<Arc<Cond>>> {
        if depth > MAX_DEPTH || path.len() > MAX_PATH {
            return None;
        }
        // What a block declares is known in it alone.
        let names = self.names.clone();
        let mut path = path.to_vec();
        let mut left = Vec::new();
        let mut k = a;
        while k < b {
            if self.is(k, ';') {
                k += 1;
                continue;
            }
            let (end, more) = self.statement(k, b, &path, depth)?;
            // What comes next starts a new line or comes behind a `;`.
            let line = end.checked_sub(1).and_then(|k| self.tok(k)).map(|t| t.line);
            let next = self.tok(end).filter(|_| end < b);
            if next.is_some_and(|n| !n.is_p(';') && Some(n.line) == line) {
                return None;
            }
            path.extend(more.iter().map(not));
            left.extend(more);
            if path.len() > MAX_PATH || left.len() > MAX_PATH {
                return None;
            }
            k = end;
        }
        self.names = names;
        Some(left)
    }

    /// A block in brackets, or one statement.
    fn branch(
        &mut self,
        k: usize,
        b: usize,
        path: &Path,
        depth: usize,
    ) -> Option<(usize, Vec<Arc<Cond>>)> {
        if self.is(k, '{') {
            let end = self.close(k).filter(|c| *c < b)?;
            let left = self.block(k + 1, end, path, depth + 1)?;
            return Some((end + 1, left));
        }
        if k >= b || depth > MAX_DEPTH {
            return None;
        }
        self.statement(k, b, path, depth + 1)
    }

    /// The statement at `k`. Gives back where it ends, and the conditions
    /// under which it leaves the closure.
    fn statement(
        &mut self,
        k: usize,
        b: usize,
        path: &Path,
        depth: usize,
    ) -> Option<(usize, Vec<Arc<Cond>>)> {
        let word = self.id(k)?.to_string();
        match word.as_str() {
            "if" => return self.condition(k, b, path, depth),
            "when" if self.kotlin => return self.when(k, b, path, depth),
            "return" => return self.leave(k, b, path, depth),
            "throw" => return self.refuse(k, b, path),
            _ => {}
        }
        if let Some(end) = self.declaration(k, b)? {
            return Some((end, Vec::new()));
        }
        // `println "x"`, `logger.info("x")`
        let call = if word == "logger" && self.is(k + 1, '.') {
            self.id(k + 2).filter(|n| LOGS.contains(n))?;
            Some(k + 2)
        } else {
            WRITES.contains(&word.as_str()).then_some(k)
        };
        if let Some(call) = call {
            let (args, end) = self.arguments(call, b)?;
            // What the closure is called with can be written too.
            let details = |a: usize| self.id(a).is_some_and(|name| self.is_details(name));
            let read = |(a, b): &(usize, usize)| {
                a == b || self.is_read(*a, *b) || (*b == a + 1 && details(*a))
            };
            return args.iter().all(read).then_some((end, Vec::new()));
        }
        // `rules.all { ... }` in `componentSelection { rules -> ... }`
        let on_it = self.is(k + 1, '.') && self.is_details(&word);
        let first = if on_it { k + 2 } else { k };
        match self.of {
            Of::Substitutions => self.substitution(first, b, path),
            Of::Selections => self.selection(first, b, path),
            _ => self.action(k, b, path),
        }
        .map(|end| (end, Vec::new()))
    }

    /// `if (x) a else b`
    fn condition(
        &mut self,
        k: usize,
        b: usize,
        path: &Path,
        depth: usize,
    ) -> Option<(usize, Vec<Arc<Cond>>)> {
        let close = self
            .close(k + 1)
            .filter(|c| self.is(k + 1, '(') && *c < b)?;
        let cond = Arc::new(self.cond(k + 2, close, 0)?);
        let mut of = path.to_vec();
        of.push(cond.clone());
        let (end, left) = self.branch(close + 1, b, &of, depth)?;
        let both = |cond: &Arc<Cond>, left: Vec<Arc<Cond>>| {
            let all = left.into_iter();
            all.map(|c| Arc::new(Cond::All(vec![cond.clone(), c])))
                .collect::<Vec<_>>()
        };
        let mut out = both(&cond, left);
        // `else` can be behind a `;` in Groovy.
        let next = if self.is(end, ';') { end + 1 } else { end };
        if next < b && self.id(next) == Some("else") {
            let other = not(&cond);
            let mut of = path.to_vec();
            of.push(other.clone());
            let (end, left) = self.branch(next + 1, b, &of, depth)?;
            out.extend(both(&other, left));
            return Some((end, out));
        }
        Some((end, out))
    }

    /// `when (requested.group) { "g" -> a; else -> b }`
    fn when(
        &mut self,
        k: usize,
        b: usize,
        path: &Path,
        depth: usize,
    ) -> Option<(usize, Vec<Arc<Cond>>)> {
        let subject = self
            .close(k + 1)
            .filter(|c| self.is(k + 1, '(') && *c < b)?;
        let of = self.alias(k + 2, subject)?;
        let end = (self.close(subject + 1)).filter(|c| self.is(subject + 1, '{') && *c < b)?;
        let mut path = path.to_vec();
        let mut out = Vec::new();
        let mut k = subject + 2;
        while k < end {
            if self.is(k, ';') {
                k += 1;
                continue;
            }
            let arrow = (k..end).find(|k| self.is(*k, '-') && self.is(k + 1, '>'))?;
            let cond = if self.id(k) == Some("else") && arrow == k + 1 {
                always()
            } else {
                let texts = split_commas(self.toks.get(k..arrow)?);
                let each = texts.iter().map(|t| match (&t[..], of) {
                    ([one], Alias::Group) => Some(Arc::new(Cond::Group(Is::Text(plain(one)?)))),
                    ([one], Alias::Name) => Some(Arc::new(Cond::Name(Is::Text(plain(one)?)))),
                    _ => None,
                });
                Arc::new(Cond::One(each.collect::<Option<Vec<_>>>()?))
            };
            let mut of = path.clone();
            of.push(cond.clone());
            let (next, left) = self.branch(arrow + 2, end, &of, depth)?;
            let line = next
                .checked_sub(1)
                .and_then(|k| self.tok(k))
                .map(|t| t.line);
            let after = self.tok(next).filter(|_| next < end);
            if after.is_some_and(|n| !n.is_p(';') && Some(n.line) == line) {
                return None;
            }
            let left = left.into_iter();
            out.extend(left.map(|c| Arc::new(Cond::All([&path[..], &[cond.clone(), c]].concat()))));
            path.push(not(&cond));
            if path.len() > MAX_PATH || out.len() > MAX_PATH {
                return None;
            }
            k = next;
        }
        Some((end + 1, out))
    }

    /// `throw new GradleException("x")`: what is asked for is refused.
    fn refuse(&mut self, k: usize, b: usize, path: &Path) -> Option<(usize, Vec<Arc<Cond>>)> {
        let line = self.tok(k)?.line;
        let class = k + 1 + usize::from(self.id(k + 1) == Some("new"));
        self.id(class)
            .filter(|name| name.starts_with(char::is_uppercase))?;
        let (args, end) = self.arguments(class, b)?;
        if !args.iter().all(|(a, b)| self.is_read(*a, *b)) {
            return None;
        }
        self.step(path, None, Does::Open, line)?;
        Some((end, vec![always()]))
    }

    /// `return`, `return@eachDependency`, `return useVersion("1.5")`
    fn leave(
        &mut self,
        k: usize,
        b: usize,
        path: &Path,
        depth: usize,
    ) -> Option<(usize, Vec<Arc<Cond>>)> {
        let line = self.tok(k)?.line;
        let mut next = k + 1;
        if self.is(next, '@') {
            // Another label may be that of a block around the rule.
            let known = ["eachDependency", "all", "withModule"];
            self.id(next + 1).filter(|n| known.contains(n))?;
            next += 2;
        }
        let goes_on = self
            .tok(next)
            .filter(|t| next < b && t.line == line && !t.is_p(';') && !t.is_id("else"));
        let always = vec![always()];
        if goes_on.is_none() {
            return Some((next, always));
        }
        let end = self.end_of(next, b);
        if self.is_read(next, end) {
            return Some((end, always));
        }
        let (end, _) = self.statement(next, b, path, depth + 1)?;
        Some((end, always))
    }

    /// `def v = "1.5"`, `val r = it.requested`. `Some(None)`: it is none.
    fn declaration(&mut self, k: usize, b: usize) -> Option<Option<usize>> {
        let first = self.id(k).unwrap_or_default();
        let assigns = |k: usize| self.is(k, '=') && !self.is(k + 1, '=');
        let keyword = if self.kotlin {
            ["val", "var"].contains(&first)
        } else {
            ["def", "final"].contains(&first)
        };
        let name = if keyword && self.id(k + 1).is_some() && self.id(k + 2).is_some() {
            // `def String v = ...`
            k + 2
        } else {
            k + 1
        };
        let line = |k: usize| self.tok(k).map(|t| t.line);
        let named = self.id(name).is_some() && line(name) == line(k);
        let mut eq = name + 1;
        if self.kotlin && self.is(eq, ':') && self.id(eq + 1).is_some() {
            eq += 2;
            if self.is(eq, '?') {
                eq += 1;
            }
        }
        if !(named && assigns(eq) && (keyword || !self.kotlin)) {
            return if keyword { None } else { Some(None) };
        }
        let end = self.end_of(eq + 1, b);
        if !self.is_read(eq + 1, end) {
            return None;
        }
        let of = self.alias(eq + 1, end).unwrap_or(Alias::Value);
        // One that can be given another value says nothing of its first.
        let name = self.id(name)?.to_string();
        self.names.insert(name, of);
        Some(Some(end))
    }

    /// Where the expression at `k` ends: at a line end, `;`, `,` or `else`.
    fn end_of(&self, k: usize, b: usize) -> usize {
        let mut at = k;
        while at < b {
            let Some(t) = self.tok(at) else {
                return b;
            };
            if at > k && (t.is_p(';') || t.is_p(',') || t.is_id("else")) {
                return at;
            }
            let last = if t.is_p('(') || t.is_p('[') || t.is_p('{') {
                self.close(at).unwrap_or(b)
            } else {
                at
            };
            let line = self.tok(last).map_or(0, |t| t.line);
            let goes_on = |t: &Tok| {
                ['.', '=', '+', '?', ':', '&', '|', '!']
                    .iter()
                    .any(|c| t.is_p(*c))
            };
            let next = self.tok(last + 1);
            if next.is_some_and(|n| n.line > line && !n.is_p('.') && !n.is_p('?'))
                && !self.tok(last).is_some_and(goes_on)
            {
                return (last + 1).min(b);
            }
            at = last + 1;
        }
        b
    }

    /// The arguments of the call at `k`, with brackets or, in Groovy, without.
    fn arguments(&self, k: usize, b: usize) -> Option<(Vec<(usize, usize)>, usize)> {
        let (from, to, end) = if self.is(k + 1, '(') {
            let close = self.close(k + 1).filter(|c| *c < b)?;
            (k + 2, close, close + 1)
        } else {
            let line = self.tok(k)?.line;
            let next = self.tok(k + 1).filter(|t| k + 1 < b && t.line == line)?;
            if self.kotlin || next.kind == Kind::Punct {
                return None;
            }
            (k + 1, b, b)
        };
        let mut out = Vec::new();
        let mut at = from;
        while at < to {
            let stop = if end == b && to == b {
                self.end_of(at, to)
            } else {
                // In brackets a line end says nothing.
                self.comma(at, to)
            };
            out.push((at, stop));
            at = stop;
            if self.is(at, ',') && at < to {
                at += 1;
            } else {
                break;
            }
        }
        let end = if to == b { at } else { end };
        Some((out, end))
    }

    fn comma(&self, from: usize, to: usize) -> usize {
        let mut k = from;
        while k < to {
            if self.is(k, ',') {
                return k;
            }
            k = self.close(k).unwrap_or(k) + 1;
        }
        to
    }

    // ------------------------------------------------------------ values

    /// Whether `name` is what the closure is called with.
    fn is_details(&self, name: &str) -> bool {
        match &self.param {
            Some(param) => param == name,
            None => {
                !self.names.contains_key(name)
                    && (name == "it" && !self.kotlin || name == "this" && self.kotlin)
            }
        }
    }

    /// Whether `toks[a..b]` only reads values: nothing in it can call what is
    /// not known, or hands on what the closure is called with.
    fn is_read(&self, a: usize, b: usize) -> bool {
        self.toks
            .get(a..b)
            .is_some_and(|toks| self.only_reads(toks, 0))
    }

    fn only_reads(&self, toks: &[Tok], depth: usize) -> bool {
        if toks.is_empty() || depth > 3 {
            return false;
        }
        let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
        let mut k = 0;
        while let Some(t) = toks.get(k) {
            let before = k.checked_sub(1).and_then(|k| toks.get(k));
            let next = toks.get(k + 1);
            let value = |t: &Tok| {
                (t.kind != Kind::Punct && !BETWEEN.contains(&t.text.as_str()))
                    || t.is_p(')')
                    || t.is_p(']')
            };
            match t.kind {
                Kind::Ident => {
                    let word = t.text.as_str();
                    let member = before.is_some_and(|p| p.is_p('.'));
                    if BETWEEN.contains(&word) && !member {
                        k += 1;
                        continue;
                    }
                    // `(X) it.requested`
                    let cast = !self.kotlin
                        && is(k.wrapping_sub(1), ')')
                        && is(k.wrapping_sub(3), '(')
                        && toks
                            .get(k.wrapping_sub(2))
                            .is_some_and(|t| t.text.starts_with(char::is_uppercase))
                        && !k
                            .checked_sub(4)
                            .and_then(|k| toks.get(k))
                            .is_some_and(value);
                    if NO_VALUE.contains(&word)
                        || (before.is_some_and(value) && !cast)
                        || word.contains('$')
                        || (is(k + 1, '(') && !READS.contains(&word))
                    {
                        return false;
                    }
                    // `it.requested`, and nothing else of `it`.
                    if !member && self.is_details(word) {
                        let read = |t: &Tok| {
                            let of = t.text.strip_prefix("get").unwrap_or(&t.text);
                            ["requested", "candidate", "target"].contains(&&*of.to_lowercase())
                        };
                        if !is(k + 1, '.') || !toks.get(k + 2).is_some_and(read) {
                            return false;
                        }
                    }
                }
                Kind::Str | Kind::Num => {
                    if before.is_some_and(value) || (t.interp && !self.template(t, depth)) {
                        return false;
                    }
                }
                Kind::Punct => {
                    let twice = |a, b| t.is_p(a) && next.is_some_and(|n| n.is_p(b));
                    if t.is_p('=') || t.is_p('!') || t.is_p('<') || t.is_p('>') {
                        // `==`, `===`, `!=`, `<=`, and no `=` alone.
                        if next.is_some_and(|n| n.is_p('=')) {
                            k += if is(k + 2, '=') { 3 } else { 2 };
                            if is(k, '~') {
                                return false;
                            }
                            continue;
                        }
                        if t.is_p('=') || twice('<', '<') || twice('>', '>') {
                            return false;
                        }
                    }
                    let known = [
                        '.', '!', '&', '|', '?', ':', '(', ')', '[', ']', ',', '<', '>', '+', '-',
                    ];
                    if !known.iter().any(|c| t.is_p(*c)) {
                        return false;
                    }
                    let changes = [('+', '+'), ('-', '-'), ('+', '='), ('-', '='), ('-', '>')];
                    if changes.into_iter().any(|(a, b)| twice(a, b)) {
                        return false;
                    }
                    // `x(...)` behind a value that is no name is a call too.
                    if t.is_p('(')
                        && before.is_some_and(|p| p.kind == Kind::Str || p.is_p(')') || p.is_p(']'))
                    {
                        return false;
                    }
                }
            }
            k += 1;
        }
        true
    }

    /// Whether the parts `${...}` of a text only read values.
    fn template(&self, t: &Tok, depth: usize) -> bool {
        let mut rest = t.text.as_str();
        while let Some((_, after)) = rest.split_once("${") {
            let Some((inner, more)) = after.split_once('}') else {
                return false;
            };
            if !self.only_reads(&lex(inner, self.kotlin, 4), depth + 1) {
                return false;
            }
            rest = more;
        }
        true
    }

    /// What `toks[a..b]` stands for, where it is what is asked for or a part
    /// of that.
    fn alias(&self, a: usize, b: usize) -> Option<Alias> {
        let mut toks = self.toks.get(a..b)?;
        // `(X) it.requested`, `it.requested as X`
        if let [open, ty, close, rest @ ..] = toks
            && open.is_p('(')
            && ty.kind == Kind::Ident
            && close.is_p(')')
            && rest.first().is_some_and(|t| t.kind == Kind::Ident)
        {
            toks = rest;
        }
        if let [rest @ .., cast, ty] = toks
            && cast.is_id("as")
            && ty.kind == Kind::Ident
        {
            toks = rest;
        }
        self.field(toks)
    }

    /// The same without a cast.
    fn field(&self, toks: &[Tok]) -> Option<Alias> {
        // `getRequested().getGroup()` is `requested.group`.
        let mut names: Vec<String> = Vec::new();
        let mut k = 0;
        while let Some(t) = toks.get(k) {
            let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
            if t.kind != Kind::Ident {
                return None;
            }
            let called = is(k + 1, '(') && is(k + 2, ')');
            let name = t.text.strip_prefix("get").filter(|_| called);
            if called && name.is_none() {
                return None;
            }
            names.push(name.map_or(t.text.clone(), |n| {
                let mut chars = n.chars();
                let first = chars.next().map(|c| c.to_ascii_lowercase());
                first.into_iter().chain(chars).collect()
            }));
            k += if called { 3 } else { 1 };
            if k < toks.len() {
                if !is(k, '.') || k + 1 == toks.len() {
                    return None;
                }
                k += 1;
            }
        }
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let asked = match self.of {
            Of::Requests | Of::Substituted => "requested",
            Of::Selected => "candidate",
            _ => return None,
        };
        let rest = match &names[..] {
            [on, what, rest @ ..] if self.is_details(on) && *what == asked => rest,
            [name, rest @ ..] => match self.names.get(*name) {
                Some(Alias::Requested) => rest,
                Some(of) if rest.is_empty() && *of != Alias::Value => return Some(*of),
                Some(_) => return None,
                None if *name == asked && self.param.as_deref() != Some(asked) => rest,
                None => return None,
            },
            [] => return None,
        };
        let by_module = self.of == Of::Requests;
        match rest {
            [] => Some(Alias::Requested),
            ["group"] => Some(Alias::Group),
            ["name"] if by_module => Some(Alias::Name),
            ["module"] if !by_module => Some(Alias::Name),
            // What has the one has not the other.
            [of, part]
                if *of
                    == if by_module {
                        "module"
                    } else {
                        "moduleIdentifier"
                    } =>
            {
                match *part {
                    "group" => Some(Alias::Group),
                    "name" => Some(Alias::Name),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    // ------------------------------------------------------------ conditions

    fn cond(&self, a: usize, b: usize, depth: usize) -> Option<Cond> {
        let toks = self.toks.get(a..b)?;
        self.only_reads(toks, 0).then(|| self.read(toks, depth))
    }

    /// The condition `toks`, which only reads values.
    fn read(&self, toks: &[Tok], depth: usize) -> Cond {
        if depth > MAX_DEPTH || toks.is_empty() {
            return Cond::Open;
        }
        let mut nesting = 0usize;
        let mut top = Vec::new();
        for (k, t) in toks.iter().enumerate() {
            if t.is_p(')') || t.is_p(']') {
                nesting = nesting.saturating_sub(1);
            }
            if nesting == 0 && t.kind == Kind::Punct {
                top.push(k);
            }
            if t.is_p('(') || t.is_p('[') {
                nesting += 1;
            }
        }
        let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
        // `a ? b : c`, `a ?: b`
        if top.iter().any(|k| is(*k, '?') && !is(k + 1, '.')) {
            return Cond::Open;
        }
        for (op, one) in [('|', true), ('&', false)] {
            let parts = split_twice(toks, op);
            if parts.len() > 1 {
                let all = parts.iter().map(|t| Arc::new(self.read(t, depth + 1)));
                let all = all.collect();
                return if one { Cond::One(all) } else { Cond::All(all) };
            }
        }
        // `(a && b)`
        if is(0, '(') && top.get(1) == Some(&(toks.len() - 1)) && is(toks.len() - 1, ')') {
            return self.read(toks.get(1..toks.len() - 1).unwrap_or_default(), depth + 1);
        }
        let compares = top
            .iter()
            .any(|k| ['=', '<', '>'].iter().any(|c| is(*k, *c)));
        let not = |c: Cond| Cond::Not(Arc::new(c));
        // `!(...)`, `!requested.name.startsWith("x")`
        let whole = is(1, '(') && top == [0, 1, toks.len() - 1];
        if is(0, '!') && (whole || (!compares && !toks.iter().any(|t| t.is_id("in")))) {
            return not(self.read(toks.get(1..).unwrap_or_default(), depth + 1));
        }
        if let Some(cond) = self.term(toks) {
            return cond;
        }
        // Each name in it starts at what is asked for.
        let by_name = |(k, t): (usize, &Tok)| match t.kind {
            Kind::Ident if k > 0 && is(k - 1, '.') => {
                READS.contains(&t.text.as_str())
                    || ["requested", "group", "name", "module"].contains(&t.text.as_str())
            }
            Kind::Ident => match self.names.get(&t.text) {
                Some(of) => *of != Alias::Value,
                None => t.is_id("requested") || t.is_id("in") || self.is_details(&t.text),
            },
            Kind::Str => !t.interp || !t.text.contains('$'),
            _ => true,
        };
        // `property("x")` goes by something else.
        let other = ["property", "Property", "Version"];
        let other = |t: &Tok| other.iter().any(|o| t.text.contains(o)) && t.kind == Kind::Ident;
        if toks.iter().enumerate().all(by_name) && !toks.iter().any(other) {
            Cond::ByName
        } else {
            Cond::Open
        }
    }

    /// `requested.group == "g"` and the like.
    fn term(&self, toks: &[Tok]) -> Option<Cond> {
        let not = |c: Cond| Cond::Not(Arc::new(c));
        let on = |of: Alias, is: Is| match of {
            Alias::Group => Some(Cond::Group(is)),
            Alias::Name => Some(Cond::Name(is)),
            _ => None,
        };
        // `exact`: by `equals` and what goes by it. In Groovy a text with a
        // value in it is no `String` then, and equal to none.
        let equal = |lhs: &[Tok], rhs: &[Tok], exact: bool| -> Option<Cond> {
            let one = |a: &[Tok], b: &[Tok]| {
                let [text] = b else {
                    return None;
                };
                let text = plain(text)?;
                match a {
                    [t] if is_filled(t) => {
                        if (exact && !self.kotlin) || self.never_is(&t.text, &text) {
                            return Some(never());
                        }
                        self.filled(&t.text, text)
                    }
                    a => on(self.field(a)?, Is::Text(text)),
                }
            };
            one(lhs, rhs).or_else(|| one(rhs, lhs))
        };
        let among = |lhs: &[Tok], list: &[Tok]| -> Option<Cond> {
            let inner = match list {
                [open, inner @ .., close] if open.is_p('[') && close.is_p(']') => inner,
                [make, open, inner @ .., close]
                    if (make.is_id("listOf") || make.is_id("setOf"))
                        && open.is_p('(')
                        && close.is_p(')') =>
                {
                    inner
                }
                _ => return None,
            };
            let each = split_commas(inner).into_iter().map(|e| match &e[..] {
                [text] => {
                    plain(text)?;
                    equal(lhs, std::slice::from_ref(text), true).map(Arc::new)
                }
                _ => None,
            });
            Some(Cond::One(each.collect::<Option<Vec<_>>>()?))
        };
        match toks {
            [lhs @ .., open, text, close]
                if open.is_p('(')
                    && close.is_p(')')
                    && lhs.len() > 2
                    && lhs.get(lhs.len() - 2).is_some_and(|t| t.is_p('.')) =>
            {
                let (call, on_what) = (lhs.last()?, lhs.get(..lhs.len() - 2)?);
                if call.is_id("equals") {
                    return equal(on_what, std::slice::from_ref(text), true);
                }
                // `["g:a"].contains("${requested.group}:${requested.name}")`
                if call.is_id("contains") && is_filled(text) {
                    return among(std::slice::from_ref(text), on_what);
                }
                let text = plain(text)?;
                let is = match call.text.as_str() {
                    "startsWith" => Is::Starts(text),
                    "endsWith" => Is::Ends(text),
                    "contains" => Is::Has(text),
                    _ => return None,
                };
                on(self.field(on_what)?, is)
            }
            // `["g", "h"].contains(requested.group)`
            [.., close] if close.is_p(')') && toks.iter().any(|t| t.is_id("contains")) => {
                let at = toks.iter().position(|t| t.is_id("contains"))?;
                let list = toks.get(..at.checked_sub(1)?)?;
                let arg = toks.get(at + 2..toks.len() - 1)?;
                self.field(arg)?;
                among(arg, list)
            }
            _ => {
                if let Some(at) = toks.iter().position(|t| t.is_id("in")) {
                    let negated = at > 0 && toks.get(at - 1)?.is_p('!');
                    let lhs = toks.get(..at - usize::from(negated))?;
                    let of = among(lhs, toks.get(at + 1..)?)?;
                    return Some(if negated { not(of) } else { of });
                }
                let eq = toks.iter().position(|t| t.is_p('=') || t.is_p('!'))?;
                let rhs = toks.get(eq + 2..).filter(|_| toks[eq + 1].is_p('='))?;
                let of = equal(toks.get(..eq)?, rhs, false)?;
                Some(if toks[eq].is_p('!') { not(of) } else { of })
            }
        }
    }

    /// That the text `of`, which has values in it, is `text`: it can be the
    /// group, the name, or `${requested.group}:${requested.name}`.
    fn filled(&self, of: &str, text: String) -> Option<Cond> {
        let parts = self.parts(of)?;
        let field = |part: &Part| match part {
            Part::Value(value) => self.field(&lex(value, self.kotlin, 4)),
            Part::Text(_) => None,
        };
        match &parts[..] {
            [one] => match field(one)? {
                Alias::Group => Some(Cond::Group(Is::Text(text))),
                Alias::Name => Some(Cond::Name(Is::Text(text))),
                _ => None,
            },
            [group, Part::Text(colon), name] if colon == ":" => {
                let is = field(group) == Some(Alias::Group) && field(name) == Some(Alias::Name);
                is.then_some(Cond::Module(Is::Text(text)))
            }
            _ => None,
        }
    }

    /// Whether the text `of` can not come to be `text`, as what stands around
    /// its values is not in that.
    fn never_is(&self, of: &str, text: &str) -> bool {
        let Some(parts) = self.parts(of) else {
            return false;
        };
        let mut rest = text;
        for part in &parts {
            if let Part::Text(part) = part {
                match rest.split_once(part.as_str()) {
                    Some((_, after)) => rest = after,
                    None => return true,
                }
            }
        }
        false
    }

    /// The parts of a text: what it says itself and its values. `None`: they
    /// cannot be told apart.
    fn parts(&self, of: &str) -> Option<Vec<Part>> {
        let mut out: Vec<Part> = Vec::new();
        let mut rest = of;
        while let Some((before, after)) = rest.split_once('$') {
            if !before.is_empty() {
                out.push(Part::Text(before.to_string()));
            }
            let value = if let Some(inner) = after.strip_prefix('{') {
                let (value, more) = inner.split_once('}')?;
                if value.contains(['{', '"', '\'']) {
                    return None;
                }
                rest = more;
                value
            } else {
                // `$a.b` is one value in Groovy. The lexer has told the dot of
                // Kotlin's apart.
                let word = |c: char| c.is_alphanumeric() || c == '_';
                let mut end = after.find(|c| !word(c)).unwrap_or(after.len());
                while !self.kotlin
                    && let Some(more) = after.get(end..).and_then(|t| t.strip_prefix('.'))
                    && more.starts_with(|c: char| c.is_alphabetic() || c == '_')
                {
                    end = after.len() - more.len() + more.find(|c| !word(c)).unwrap_or(more.len());
                }
                let (value, more) = after.split_at(end);
                rest = more;
                value
            };
            if value.is_empty() {
                return None;
            }
            out.push(Part::Value(value.to_string()));
        }
        if !rest.is_empty() {
            out.push(Part::Text(rest.to_string()));
        }
        Some(out)
    }

    // ------------------------------------------------------------ rules

    fn step(&mut self, path: &Path, more: Option<Cond>, does: Does, line: u32) -> Option<()> {
        let mut all = path.to_vec();
        all.extend(more.map(Arc::new));
        self.out.push(Step {
            when: Arc::new(Cond::All(all)),
            does,
            line,
        });
        (self.out.len() <= MAX_STEPS).then_some(())
    }

    /// `it.useVersion("1.5")`, `useTarget("g:b:1")`, `because("x")`,
    /// `reject("x")`
    fn action(&mut self, k: usize, b: usize, path: &Path) -> Option<usize> {
        let word = self.id(k)?;
        let call = if self.is(k + 1, '.') && self.is_details(word) {
            k + 2
        } else {
            k
        };
        let line = self.tok(call)?.line;
        let name = self.id(call)?.to_string();
        let (args, end) = self.arguments(call, b)?;
        let [(from, to)] = args[..] else {
            return None;
        };
        if !self.is_read(from, to) {
            // `project(":x")` in the place of a package.
            let of_a_project = name == "useTarget"
                && self.id(from) == Some("project")
                && self.is(from + 1, '(')
                && self.close(from + 1) == Some(to - 1)
                && self.is_read(from + 2, to - 1);
            if !of_a_project || self.of != Of::Substituted {
                return None;
            }
            self.step(path, None, Does::Open, line)?;
            return Some(end);
        }
        let arg = self.toks.get(from..to)?.to_vec();
        match (name.as_str(), self.of) {
            ("because", Of::Requests) => {}
            ("useVersion", Of::Requests) => self.step(path, None, Does::Version(arg), line)?,
            ("useTarget", Of::Requests | Of::Substituted) => {
                let to = package(&arg)?;
                self.step(path, None, Does::Open, line)?;
                self.step(&[], Some(to), Does::Open, line)?;
            }
            ("reject", Of::Selected) => self.step(path, None, Does::Open, line)?,
            _ => return None,
        }
        Some(end)
    }

    /// `substitute module("g:a") using module("g:b:1")`, `all { ... }`
    fn substitution(&mut self, k: usize, b: usize, path: &Path) -> Option<usize> {
        if self.id(k) == Some("all") {
            return self.inner(k + 1, b, path, Of::Substituted);
        }
        if self.id(k) != Some("substitute") {
            return None;
        }
        let line = self.tok(k)?.line;
        let end = self.end_of(k, b);
        let mut at = k + 1;
        let mut packages: Vec<Cond> = Vec::new();
        while at < end {
            let t = self.tok(at)?;
            match t.kind {
                Kind::Punct if ['(', ')', '.', ','].iter().any(|c| t.is_p(*c)) => {}
                Kind::Ident if SUBSTITUTES.contains(&t.text.as_str()) => {
                    let (open, text) = if self.is(at + 1, '(') {
                        (true, at + 2)
                    } else {
                        (false, at + 1)
                    };
                    let read = |t: &&Tok| t.kind == Kind::Str && text < end;
                    match t.text.as_str() {
                        "module" if open => {
                            let close = self.close(at + 1).filter(|c| *c < end)?;
                            if !self.is_read(text, close) {
                                return None;
                            }
                            packages.push(package(self.toks.get(text..close)?)?);
                            at = close;
                        }
                        "module" => {
                            let one = self.tok(text).filter(read)?;
                            packages.push(package(std::slice::from_ref(one))?);
                            at = text;
                        }
                        "project" => {
                            // `project(path: ":x")`
                            let named = self.id(text) == Some("path")
                                && (self.is(text + 1, ':') || self.is(text + 1, '='));
                            let text = if named { text + 2 } else { text };
                            let one = self.tok(text).filter(|t| t.kind == Kind::Str)?;
                            if one.interp && !self.template(one, 0) {
                                return None;
                            }
                            at = text;
                        }
                        "because" | "withClassifier" => {
                            let one = self.tok(text).filter(read)?;
                            if one.interp && !self.template(one, 0) {
                                return None;
                            }
                            at = text;
                        }
                        _ => {}
                    }
                }
                _ => return None,
            }
            at += 1;
        }
        let first = self.id(k + 1 + usize::from(self.is(k + 1, '(')))?;
        if !["module", "project", "platform"].contains(&first) {
            return None;
        }
        for one in &packages {
            self.step(path, Some(one.clone()), Does::Open, line)?;
        }
        Some(end)
    }

    /// `withModule("g:a") { ... }`, `all { ... }`
    fn selection(&mut self, k: usize, b: usize, path: &Path) -> Option<usize> {
        match self.id(k)? {
            "all" => self.inner(k + 1, b, path, Of::Selected),
            "withModule" => {
                let close = self
                    .close(k + 1)
                    .filter(|c| self.is(k + 1, '(') && *c < b)?;
                let one = self.tok(k + 2).filter(|_| {
                    // `withModule("g:a", { ... })`
                    close == k + 3 || self.is(k + 3, ',')
                })?;
                let package = Cond::package(&Package::of_text(std::slice::from_ref(one))?);
                let mut path = path.to_vec();
                path.push(Arc::new(package));
                if close == k + 3 {
                    return self.inner(close + 1, b, &path, Of::Selected);
                }
                let end = self.inner(k + 4, close, &path, Of::Selected)?;
                (end == close).then_some(close + 1)
            }
            _ => None,
        }
    }

    /// The closure at `open` of a rule in this one.
    fn inner(&mut self, open: usize, b: usize, path: &Path, of: Of) -> Option<usize> {
        let end = self.close(open).filter(|c| self.is(open, '{') && *c < b)?;
        let mut inner = Closure {
            toks: self.toks,
            m: self.m,
            kotlin: self.kotlin,
            of,
            param: None,
            names: self.names.clone(),
            out: std::mem::take(&mut self.out),
        };
        inner.whole(open + 1, end, path)?;
        self.out = inner.out;
        Some(end + 1)
    }
}

/// A part of a text with values in it.
enum Part {
    Text(String),
    /// The expression whose value is there.
    Value(String),
}

/// Whether something is filled in into a text.
fn is_filled(t: &Tok) -> bool {
    t.kind == Kind::Str && t.interp && t.text.contains('$')
}

/// The package that `"g:a:1.5"` or `libs.x.get().toString()` names.
fn package(arg: &[Tok]) -> Option<Cond> {
    if let Some(one) = Package::of_text(arg) {
        return Some(Cond::package(&one));
    }
    // A text that starts with a value can be of any group.
    let named = arg.first().is_some_and(|t| t.kind == Kind::Ident);
    named.then(|| Cond::Of(arg.to_vec()))
}

/// A text with nothing to be filled in.
fn plain(t: &Tok) -> Option<String> {
    (t.kind == Kind::Str && !t.text.contains('$')).then(|| t.text.clone())
}
