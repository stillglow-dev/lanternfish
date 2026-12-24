//! The places of a Gradle script that can declare a dependency without a
//! statement of a `dependencies` block, and whose block it is.
//!
//! As in [`super::rule`], what is understood is listed and everything else is
//! disclosed:
//!
//! 1. **Whose block.** The rows of a `dependencies { ... }` block go to the
//!    project that [`super::Scanner::on`] finds. That holds for a block at the
//!    top of the script and in the blocks of [`SAME`], [`OTHERS`] and
//!    [`WITHIN`], and when it is called on `project`, on a project by path, or
//!    on the variable of a closure over projects. A block in a function, in a
//!    closure that is kept, in any other block or on any other value is for a
//!    project that is not known.
//! 2. **A test suite** (`testing.suites`) has the framework that a method of
//!    it names, and one that is made has a framework by default. In a suite
//!    only [`SUITE`] adds nothing.
//! 3. **A configuration** has methods of its own. Those in
//!    [`CONFIGURATION`] add nothing.
//!
//! One pass over the tokens; every look around one is bounded.

use std::collections::BTreeSet;

use super::rule::{Own, View, is_keyword};
use super::{Kind, Tok, stmt_start};
use crate::work::step;

/// Blocks that run their code for the same project, beside those of
/// [`is_control`].
const SAME: &[&str] = &[
    "afterEvaluate",
    "also",
    "beforeEvaluate",
    "buildscript",
    "each",
    "eachWithIndex",
    "forEach",
    "forEachIndexed",
    "ifPresent",
    "let",
    "onEach",
    "projectsEvaluated",
    "repeat",
    "times",
    "withId",
    "withPlugin",
];

/// Blocks for the project they are called on. Without one, or on `project`,
/// this is the project of the script.
const ON_IT: &[&str] = &["apply", "run", "tap", "with"];

/// Blocks for other projects, which the scanner knows.
const OTHERS: &[&str] = &["allprojects", "configure", "project", "subprojects"];

/// Blocks in which every other block is of the same project: source sets.
const WITHIN: &[&str] = &["dependencyManagement", "kotlin", "sourceSets"];

/// What a test suite has that adds nothing.
const SUITE: &[&str] = &[
    "dependencies",
    "description",
    "sources",
    "targets",
    "testType",
];

/// How the container of the test suites gives one that is there.
const SUITES: &[&str] = &[
    "all",
    "configureEach",
    "existing",
    "getByName",
    "getting",
    "matching",
    "named",
    "withType",
];

/// Methods of a configuration, and of the container of them, that add no
/// dependency to one. Those that lead out of it are in [`PAST`].
const CONFIGURATION: &[&str] = &[
    "add",
    "addAll",
    "all",
    "any",
    "collect",
    "configure",
    "configureEach",
    "consumable",
    "contains",
    "copy",
    "copyRecursive",
    "create",
    "creating",
    "dependencyScope",
    "disableConsistentResolution",
    "each",
    "empty",
    "extendsFrom",
    "filter",
    "find",
    "findAll",
    "findByName",
    "flatMap",
    "forEach",
    "get",
    "getAt",
    "getByName",
    "getName",
    "getting",
    "isCanBeConsumed",
    "isCanBeResolved",
    "map",
    "matching",
    "maybeCreate",
    "named",
    "register",
    "registering",
    "remove",
    "resolvable",
    "set",
    "setCanBeConsumed",
    "setCanBeDeclared",
    "setCanBeResolved",
    "setDescription",
    "setExtendsFrom",
    "setFrom",
    "setTransitive",
    "setVisible",
    "shouldResolveConsistentlyWith",
    "whenObjectAdded",
    "withType",
];

/// What a configuration leads to that is no configuration: files, variants
/// and versions.
const PAST: &[&str] = &[
    "allArtifacts",
    "artifacts",
    "asFileTree",
    "asPath",
    "attributes",
    "elements",
    "exclude",
    "files",
    "getAttributes",
    "getIncoming",
    "getOutgoing",
    "getResolutionStrategy",
    "incoming",
    "name",
    "outgoing",
    "resolutionStrategy",
    "resolve",
    "resolvedConfiguration",
    "singleFile",
];

/// What runs a closure over the files of a configuration.
const OVER_FILES: &[&str] = &[
    "any", "collect", "each", "every", "filter", "find", "findAll", "flatMap", "forEach", "map",
    "none",
];

/// Functions of a script that give files or tasks.
const FILES: &[&str] = &["file", "fileTree", "tarTree", "tasks", "zipTree"];

/// Most links of one chain that are looked at.
const MAX_CHAIN: usize = 24;

/// What a block is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum In {
    #[default]
    Any,
    Testing,
    Suites,
    Suite,
    Configurations,
    Configuration,
}

#[derive(Debug, Clone, Copy, Default)]
struct Place<'t> {
    /// Whether the project of the code is not known.
    lost: bool,
    /// In one of [`WITHIN`], or in the filter of a fat jar.
    within: bool,
    of: In,
    /// The variable of the nearest closure, and whether it is a project that
    /// the scanner knows.
    var: Option<(&'t str, bool)>,
}

/// What stands before the bracket at `i`.
pub(in crate::jvm) struct Head {
    /// The place of the word that is called; `None` for no word.
    pub(in crate::jvm) word: Option<usize>,
    /// The place of the first token of the chain that ends in it.
    pub(in crate::jvm) start: usize,
}

impl<'t> View<'t> {
    /// The word that the bracket or closure at `i` is an argument of, also
    /// behind its other arguments and behind `<T>`.
    pub(in crate::jvm) fn head(&self, i: usize) -> Head {
        let none = Head {
            word: None,
            start: i,
        };
        let Some(mut at) = i.checked_sub(1) else {
            return none;
        };
        if self.p(i, '{') && self.p(at, ')') {
            let Some(o) = self.pair(at).and_then(|o| o.checked_sub(1)) else {
                return none;
            };
            at = o;
        }
        if self.p(at, '>') && !(at > 0 && self.p(at - 1, '-')) {
            let mut deep = 0usize;
            let mut k = at;
            for _ in 0..MAX_CHAIN {
                step(1);
                deep += usize::from(self.p(k, '>'));
                deep -= usize::from(self.p(k, '<'));
                let Some(b) = k.checked_sub(1) else {
                    return none;
                };
                k = b;
                if deep == 0 {
                    break;
                }
            }
            if deep > 0 {
                return none;
            }
            at = k;
        }
        if self.toks.get(at).is_none_or(|t| t.kind == Kind::Punct) {
            return none;
        }
        Head {
            word: Some(at),
            start: self.chain_start(at),
        }
    }

    /// The first token of the chain `a.b(c).d` that ends at `at`.
    pub(super) fn chain_start(&self, at: usize) -> usize {
        let mut k = at;
        for _ in 0..MAX_CHAIN {
            step(1);
            let Some(mut b) = k.checked_sub(1).filter(|&d| self.p(d, '.')) else {
                break;
            };
            while b > 0 && ['?', '!', '*'].iter().any(|&c| self.p(b - 1, c)) {
                b -= 1;
            }
            let Some(mut b) = b.checked_sub(1) else { break };
            while self.p(b, ')') || self.p(b, ']') || self.p(b, '}') {
                match self
                    .pair(b)
                    .filter(|&o| o < b)
                    .and_then(|o| o.checked_sub(1))
                {
                    Some(o) => b = o,
                    None => return b,
                }
            }
            k = b;
        }
        k
    }

    /// The arrow after the parameters of the closure at `i`, or `i` for a
    /// closure without any.
    fn params_end(&self, i: usize) -> usize {
        let part = |t: &Tok| {
            t.kind == Kind::Ident || [',', ':', '.', '?', '<', '>'].iter().any(|&c| t.is_p(c))
        };
        let names = self.toks.get(i + 1..).unwrap_or(&[]).iter();
        let n = names.take(MAX_CHAIN).take_while(|t| part(t)).count();
        step(n);
        let arrow = n > 0 && self.p(i + 1 + n, '-') && self.p(i + 2 + n, '>');
        if arrow { i + 1 + n } else { i }
    }

    /// Whether the word at `at` runs a closure over the files of one
    /// configuration, in a chain from the word at `start`:
    /// `configurations.x.collect { ... }`.
    fn over_files(&self, start: usize, at: usize) -> bool {
        #[derive(PartialEq)]
        enum Is {
            /// The container.
            All,
            Provider,
            Files,
        }
        let mut k = start;
        while self.id(k, "project") && self.p(k + 1, '.') {
            k += 2;
        }
        if !self.id(k, "configurations") {
            return false;
        }
        let mut is = Is::All;
        for _ in 0..MAX_CHAIN {
            step(1);
            // What is behind the word at `k`.
            let mut next = k + 1;
            while ['(', '[', '{'].iter().any(|&c| self.p(next, c)) {
                if is == Is::All && k + 1 == next && self.p(next, '[') {
                    is = Is::Files;
                }
                match self.pair(next).filter(|&c| c > next) {
                    Some(c) => next = c + 1,
                    None => return false,
                }
            }
            while self.p(next, '?') || self.p(next, '!') {
                next += 1;
            }
            if !self.p(next, '.') {
                return false;
            }
            k = next + 1;
            let word = self.text(k);
            is = match is {
                Is::Files if OVER_FILES.contains(&word) => {
                    if k == at {
                        return true;
                    }
                    Is::Files
                }
                Is::All if ["findByName", "getAt", "getByName"].contains(&word) => Is::Files,
                Is::All if word == "named" => Is::Provider,
                Is::All if !CONFIGURATION.contains(&word) => {
                    // An accessor of Kotlin gives the configuration later.
                    match self.kotlin {
                        true => Is::Provider,
                        false => Is::Files,
                    }
                }
                Is::Provider if word == "get" => Is::Files,
                _ => return false,
            };
        }
        false
    }

    pub(super) fn text(&self, i: usize) -> &'t str {
        self.toks.get(i).map_or("", |t| t.text.as_str())
    }

    /// Whether a definition of a function ends in the word at `start`:
    /// `def f`, `fun f`, `void f`, `Type f`.
    fn is_definition(&self, start: usize) -> bool {
        let line = self.toks.get(start).map(|t| t.line);
        self.back(start, 1).is_some_and(|b| {
            b.kind == Kind::Ident
                && Some(b.line) == line
                && !["else", "do", "return", "in", "by", "to"]
                    .iter()
                    .any(|w| b.is_id(w))
        })
    }

    /// Whether the chain from `from` up to the word at `at` is a project that
    /// the scanner knows, or nothing: `project`, `project(":a")`,
    /// `subprojects`, the variable of the closure around it.
    fn known_project(&self, from: usize, at: usize, place: &Place<'t>) -> bool {
        if from == at {
            return true;
        }
        let first = self.text(from);
        // One link: what follows it is the dot before `at`.
        let mut next = from + 1;
        let call = self.p(next, '(');
        if call {
            next = self.pair(next).map_or(next, |c| c + 1);
        }
        while self.p(next, '*') || self.p(next, '?') || self.p(next, '!') {
            next += 1;
        }
        if !self.p(next, '.') || next + 1 != at {
            // `project.buildscript.dependencies`.
            let inner = !call && ["project", "this", "buildscript"].contains(&first);
            return inner && self.p(next, '.') && self.known_project(next + 1, at, place);
        }
        match first {
            "project" => true,
            "allprojects" | "buildscript" | "childProjects" | "rootProject" | "subprojects"
            | "this" => !call,
            _ => !call && place.var == Some((first, true)),
        }
    }
}

/// The first line of the script that may add a dependency in one of these
/// places. With `blocks`, the `dependencies` blocks are of a build script.
pub(super) fn first_unread(v: &View<'_>, own: &Own<'_>, blocks: bool) -> Option<u32> {
    let mut open: Vec<(Place<'_>, usize)> = Vec::new();
    let mut now = Place::default();
    let mut line = 0u32;
    // In an `import`, up to the end of its line or a `;`.
    let mut import = false;
    // The parameters of the last closure end here.
    let mut params = 0usize;
    for (i, t) in v.toks.iter().enumerate() {
        step(1);
        if t.kind == Kind::Punct {
            if t.is_p('{') || t.is_p('(') || t.is_p('[') {
                // `f({ ... })`, `f(x, { ... })`: the bracket it stands in.
                let outer = open.last().map(|o| o.1).filter(|&o| v.p(o, '('));
                open.push((now, i));
                if t.is_p('{') {
                    params = v.params_end(i);
                    let argument = i > 0 && (v.p(i - 1, '(') || v.p(i - 1, ','));
                    let at = outer.filter(|_| argument).unwrap_or(i);
                    let Some(next) = enter(v, i, at, &now, own, blocks) else {
                        return Some(t.line);
                    };
                    now = next;
                }
            } else if t.is_p('}') || t.is_p(')') || t.is_p(']') {
                now = open.pop().map(|o| o.0).unwrap_or_default();
            }
            import &= !t.is_p(';');
            continue;
        }
        if t.line != line {
            line = t.line;
            import = t.is_id("import") || t.is_id("package");
        }
        if t.kind != Kind::Ident || import || i < params {
            continue;
        }
        if suite(v, i, now.of) || configuration(v, i, now.of, own) {
            return Some(t.line);
        }
    }
    None
}

/// The place inside the `{` at `i`, which is an argument of the call before
/// the bracket `call`; `None` for a `dependencies` block whose
/// project is not known.
fn enter<'t>(
    v: &View<'t>,
    i: usize,
    call: usize,
    out: &Place<'t>,
    own: &Own<'_>,
    blocks: bool,
) -> Option<Place<'t>> {
    let head = v.head(call);
    let word = head.word.map_or("", |w| v.text(w));
    let at = head.word.unwrap_or(i);
    let kept = Place {
        lost: true,
        of: In::Any,
        ..*out
    };
    // `x -> { ... }` of a `when`.
    if i > 1 && v.p(i - 1, '>') && v.p(i - 2, '-') {
        return Some(*out);
    }
    let of_script = !(v.is_definition(head.start) || own.functions.contains(word));
    if word == "dependencies" {
        if !blocks {
            return Some(Place {
                of: In::Any,
                ..*out
            });
        }
        let begins = stmt_start(v.toks, head.start)
            || v.back(head.start, 1).is_some_and(|b| {
                b.is_id("else") || [')', '>', ':', '{'].iter().any(|&c| b.is_p(c))
            });
        let first = v.text(head.start);
        let sets = out.within || WITHIN.contains(&first) || first == "kotlinExtension";
        let whose = sets || v.known_project(head.start, at, out);
        let is = of_script && begins && !out.lost && whose;
        return is.then_some(Place {
            of: In::Any,
            ..*out
        });
    }
    if !of_script {
        return Some(Place {
            within: false,
            var: variable(v, i, false),
            ..kept
        });
    }
    let single = head.start == at;
    let before = |s: &str| at >= 2 && v.p(at - 1, '.') && v.id(at - 2, s);
    let of = match (word, out.of) {
        ("testing", _) => In::Testing,
        ("suites", In::Testing) if single => In::Suites,
        ("suites", _) if before("testing") => In::Suites,
        // The blocks of an `if` or a loop.
        (w, of) if is_control(w) => of,
        (_, In::Suites) => In::Suite,
        _ if before("suites") => In::Suite,
        (_, In::Suite) if ["sources", "targets", "testType"].contains(&v.text(head.start)) => {
            In::Any
        }
        (_, In::Suite) => In::Suite,
        ("configurations", _) => In::Configurations,
        _ if v.over_files(head.start, at) => In::Any,
        (w, In::Configurations | In::Configuration)
            if PAST.contains(&w)
                || PAST.contains(&v.text(head.start))
                || FILES.contains(&v.text(head.start)) =>
        {
            In::Any
        }
        (_, In::Configurations | In::Configuration) => In::Configuration,
        (w, _) if v.text(head.start) == "configurations" || before("configurations") => {
            match PAST.contains(&w) {
                true => In::Any,
                false => In::Configuration,
            }
        }
        _ => In::Any,
    };
    let jar = {
        let args = v.toks.get(head.start..i.min(head.start + MAX_CHAIN));
        let jar = |t: &Tok| t.text.ends_with("hadowJar");
        args.unwrap_or(&[]).iter().any(jar)
    };
    let over = ["allprojects", "childProjects", "subprojects"];
    let receiver = v.text(head.start);
    let direct = single || (at == head.start + 2 && v.p(at - 1, '.'));
    let mut next = Place {
        lost: out.lost,
        within: out.within || jar || WITHIN.contains(&word),
        of,
        var: out.var,
    };
    if is_control(word) {
        return Some(next);
    }
    let mut project = false;
    if next.within || matches!(of, In::Testing | In::Suites | In::Suite) {
        // The project stays the same.
    } else if OTHERS.contains(&word) {
        project = true;
        let known = receiver != "rootProject" && v.known_project(head.start, at, out);
        next.lost |= !known;
    } else if ON_IT.contains(&word) {
        // `with(x) { ... }`: on its argument.
        let arg = v.p(at + 1, '(') && !v.p(at + 2, ')') && !v.p(at + 2, '{');
        let own = !arg || (v.id(at + 2, "project") || v.id(at + 2, "this")) && v.p(at + 3, ')');
        let on = single || (direct && ["project", "this"].contains(&receiver));
        next.lost |= !(own && on);
    } else if SAME.contains(&word) {
        project = direct && over.contains(&receiver);
        let evaluated = word.ends_with("Evaluate");
        // `project(":a").plugins.withId("x") { ... }` is for that one.
        let mine = ["buildscript", "pluginManager", "plugins", "this"].contains(&receiver)
            || (receiver == "project" && !v.p(head.start + 1, '('));
        let of_project = evaluated || ["withId", "withPlugin"].contains(&word);
        next.lost |= of_project && !single && !mine;
        project |= evaluated && (single || receiver == "project");
    } else {
        next.lost = true;
    }
    next.var = variable(v, i, project && !next.lost);
    Some(next)
}

pub(in crate::jvm) fn is_control(word: &str) -> bool {
    [
        "catch", "do", "else", "finally", "for", "if", "switch", "try", "when", "while",
    ]
    .contains(&word)
}

/// The variable of the closure that starts at `i`: `it`, or its only
/// parameter.
fn variable<'t>(v: &View<'t>, i: usize, project: bool) -> Option<(&'t str, bool)> {
    let arrow = |k: usize| v.p(k, '-') && v.p(k + 1, '>');
    let name = v.toks.get(i + 1).filter(|t| t.kind == Kind::Ident);
    match name {
        Some(n) if arrow(i + 2) => Some((&n.text, project)),
        // `Project p ->`, `p, n ->`, `p: Project ->`: the project is the
        // first, or the one that has the type.
        Some(n) if v.toks.get(i + 2).is_some_and(|t| t.kind == Kind::Ident) && arrow(i + 3) => {
            Some((v.text(i + 2), project && n.text == "Project"))
        }
        Some(n) if v.p(i + 2, ':') && arrow(i + 4) => Some((&n.text, project)),
        _ => Some(("it", project)),
    }
}

/// Whether the word at `i` gives a test suite a framework, or takes the
/// suites in a way that is not read.
fn suite(v: &View<'_>, i: usize, of: In) -> bool {
    let word = v.text(i);
    let member = v.back(i, 1).is_some_and(|b| b.is_p('.'));
    let called = v.called(i) || v.p(i + 1, '{') || v.p(i + 1, '<');
    match word {
        "useJUnitJupiter" | "useKotlinTest" | "useSpock" | "TestingExtension"
        | "JvmTestSuitePlugin" => return true,
        "useJUnit" | "useTestNG" => {
            // A task has these too, with a closure at most.
            let closure = v.p(i + 1, '(') && (v.p(i + 2, ')') || v.p(i + 2, '{'));
            let root = v.text(v.chain_start(i));
            return of == In::Suite || !closure && v.called(i) || root == "testing";
        }
        "testing" if !member || v.id(i.wrapping_sub(2), "project") => {
            // `def t = testing`, `f(testing)`.
            let given = v
                .back(i, 1)
                .is_some_and(|b| ['=', '(', ','].iter().any(|&c| b.is_p(c)));
            return given && !v.p(i + 1, '.') && !v.p(i + 1, ':') && !v.p(i + 1, '=');
        }
        "suites" if (member && v.id(i.wrapping_sub(2), "testing")) || of == In::Testing => {
            if v.p(i + 1, '{') {
                return false;
            }
            let link = v.p(i + 1, '.') && v.toks.get(i + 2).is_some_and(|t| t.kind == Kind::Ident);
            return !link || calls_other(v, i + 2, SUITES);
        }
        _ => {}
    }
    match of {
        In::Testing => word != "suites" && called && !is_keyword(word),
        In::Suites => {
            let makes = ["creating", "registering"].contains(&word);
            // `test { ... }` is the suite of that name.
            makes || (!member && !is_keyword(word) && calls_other(v, i, SUITES))
        }
        In::Suite => {
            let starts = v.begins(i) && !is_keyword(word);
            (starts && !SUITE.contains(&word))
                || (called && !member && !SUITE.contains(&word) && !is_keyword(word))
        }
        _ => false,
    }
}

/// Whether the word at `i` is called with arguments and is not in `list`.
fn calls_other(v: &View<'_>, i: usize, list: &[&str]) -> bool {
    let called = v.called(i) || v.p(i + 1, '<');
    called && !list.contains(&v.text(i))
}

/// Whether the word at `i` starts a chain on a configuration with a method
/// that is not known.
fn configuration(v: &View<'_>, i: usize, of: In, own: &Own<'_>) -> bool {
    let word = v.text(i);
    if word == "fromDependencyCollector" {
        return !v.defined_here(i);
    }
    if word == "configurations" {
        // The scanner reads `configurations["x"](...)` in its block.
        let index = v.p(i + 1, '[').then(|| v.pair(i + 1)).flatten();
        let mut dot = index.map_or(i, |c| c.max(i)) + 1;
        while v.p(dot, '?') || v.p(dot, '!') || v.p(dot, '*') {
            dot += 1;
        }
        return v.p(dot, '.') && chain(v, dot + 1);
    }
    let inside = matches!(of, In::Configurations | In::Configuration);
    let named = v.toks.get(i + 1).is_some_and(|n| n.is_p('.'));
    // `it.extendsFrom(x)`, `api.extendsFrom x`, `exclude group: 'x'`.
    inside
        && v.begins(i)
        && !is_keyword(word)
        && !["println", "print", "logger"].contains(&word)
        && !PAST.contains(&word)
        // A value of the script that a closure works with.
        && !(named && own.variables.contains(word))
        && match named {
            true => chain(v, i + 2),
            false => chain(v, i),
        }
}

/// Whether a link of the chain from the word at `i` on is called with
/// arguments and is not known.
fn chain(v: &View<'_>, i: usize) -> bool {
    let mut k = i;
    for _ in 0..MAX_CHAIN {
        step(1);
        let Some(t) = v.toks.get(k).filter(|t| t.kind == Kind::Ident) else {
            return false;
        };
        if PAST.contains(&t.text.as_str()) || super::rule::is_handler(&t.text) {
            return false;
        }
        // `api()` is no method of a configuration, `api { ... }` is one.
        if calls_other(v, k, CONFIGURATION) {
            return true;
        }
        k += 1;
        if v.p(k, '<') {
            let mut deep = 0usize;
            let close = (k..k + MAX_CHAIN).find(|&c| {
                step(1);
                deep += usize::from(v.p(c, '<'));
                deep -= usize::from(v.p(c, '>'));
                deep == 0
            });
            k = close.map_or(k, |c| c + 1);
        }
        while v.p(k, '(') || v.p(k, '[') || v.p(k, '{') {
            match v.pair(k).filter(|&c| c > k) {
                Some(c) => k = c + 1,
                None => return false,
            }
        }
        while v.p(k, '?') || v.p(k, '!') || v.p(k, '*') {
            k += 1;
        }
        if !v.p(k, '.') {
            return false;
        }
        k += 1;
    }
    true
}

/// The other projects that the code of a script may add to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::jvm) struct Others {
    /// By path, as the script writes it.
    pub(in crate::jvm) paths: BTreeSet<String>,
    /// Those below the project that has the script.
    pub(in crate::jvm) below: bool,
    /// Any of the build.
    pub(in crate::jvm) any: bool,
}

/// What a script reads of another project, or has done there, that adds
/// nothing to it. What follows one is looked at.
const OF_PROJECT: &[&str] = &[
    "buildDir",
    "configurations",
    "displayName",
    "extensions",
    "file",
    "fileTree",
    "files",
    "group",
    "isolated",
    "layout",
    "name",
    "path",
    "projectDir",
    "sourceSets",
    "tasks",
    "the",
    "version",
];

/// The projects that the script has at hand outside of the declarations
/// `claims`, in a way that may add to them.
pub(super) fn others(v: &View<'_>, claims: &[(usize, usize)], own: &Own<'_>) -> Others {
    // How many words before each place can add to another project.
    let mut adds = Vec::with_capacity(v.toks.len() + 1);
    let mut n = 0usize;
    adds.push(n);
    // And how many blocks are before it.
    let mut blocks = Vec::with_capacity(v.toks.len() + 1);
    let mut b = 0usize;
    blocks.push(b);
    // Whether a name alone is one of the project of the script.
    let mut mine = true;
    // In the XML of a POM, which has dependencies of its own.
    let mut xml = false;
    let mut around: Vec<(bool, bool)> = Vec::new();
    for (i, t) in v.toks.iter().enumerate() {
        step(1);
        if t.is_p('{') {
            around.push((mine, xml));
            mine &= keeps_project(v, i);
            xml |= v.head(i).word.is_some_and(|w| v.id(w, "withXml"));
        } else if t.is_p('}') {
            (mine, xml) = around.pop().unwrap_or((true, false));
        }
        let own = || mine && t.kind == Kind::Ident && of_script(v, i);
        let suites = ["TestingExtension", "fromDependencyCollector"];
        let word = super::rule::is_handler(&t.text) || t.text == "testing";
        n += usize::from(suites.contains(&t.text.as_str()) || (word && !xml && !own()));
        adds.push(n);
        b += usize::from(t.is_p('{'));
        blocks.push(b);
    }
    let mut out = Others::default();
    let mut claim = claims.iter().peekable();
    let mut end = 0usize;
    let mut open: Vec<usize> = Vec::new();
    for (i, t) in v.toks.iter().enumerate() {
        step(1);
        while let Some(c) = claim.next_if(|c| c.0 <= i) {
            end = c.1;
        }
        if ['(', '[', '{'].iter().any(|&c| t.is_p(c)) {
            open.push(i);
        } else if [')', ']', '}'].iter().any(|&c| t.is_p(c)) {
            open.pop();
        }
        if i < end || t.kind != Kind::Ident {
            continue;
        }
        let words = |k: usize| adds.get(k).copied().unwrap_or(n);
        let call = v.p(i + 1, '(');
        let mut after = i + 1;
        if call {
            after = v.pair(after).map_or(after, |c| c + 1);
        }
        let by_path = match t.text.as_str() {
            "project" | "evaluationDependsOn" if call && after > i + 3 => true,
            "allprojects" | "childProjects" | "findProject" | "getAllprojects"
            | "getChildProjects" | "getParent" | "getRootProject" | "getSubprojects" | "parent"
            | "rootProject" | "subprojects" => false,
            _ => continue,
        };
        let to = chain_end(v, after);
        // With the closure among its arguments.
        let mut adding = words(to) > words(i + 1);
        // What it leads to is a project or a configuration that has a name
        // from here on, or is given to a function of the script.
        let kept = n > 0 && leads(v, after, to) && kept(v, i, to, open.last().copied(), own);
        if v.p(after, '.') && OF_PROJECT.contains(&v.text(after + 1)) {
            // `project(":x").configurations.api.more(y)`.
            adding |= v.id(after + 1, "configurations")
                && (chain(v, after + 1) || blocks.get(to) > blocks.get(after));
            if !adding && !kept {
                continue;
            }
        }
        let path = v.toks.get(i + 2).filter(|s| {
            let alone = v.p(i + 3, ')') || v.p(i + 3, ',');
            by_path && s.kind == Kind::Str && alone && !s.text.contains('$')
        });
        // `project(":x")` as a notation or the end of a task's list.
        let ends = v.p(after, ')') || v.p(after, ',');
        // `f(rootProject)`, `with(project(path))`.
        let given = ends
            && open.last().is_some_and(|&o| {
                let word = v.head(o).word.map_or("", |w| v.text(w));
                // `f(project(path)) { ... }`, `[project(path)].each { ... }`.
                let next = v.pair(o).map_or(after, |c| c + 1);
                let closure = words(chain_end(v, next)) > words(next);
                closure || (v.p(o, '(') && (own.functions.contains(word) || word == "with"))
            });
        if let Some(s) = path {
            // A statement of its own only has the project evaluated.
            let alone = to == after && (v.begins(i) || notation(v, i, own));
            if given || adding || kept || !(ends || alone) {
                out.paths.insert(s.text.clone());
            }
            continue;
        }
        // `childProjects["x"]` and the like lead to the project as well.
        if given || adding || kept {
            let own = of_script(v, i);
            let below = ["allprojects", "childProjects", "subprojects"];
            match own && below.contains(&t.text.as_str()) {
                true => out.below = true,
                false => out.any = true,
            }
        }
    }
    out
}

/// What leads from a project, or several, to others.
const LEADS: &[&str] = &[
    "allprojects",
    "childProjects",
    "collect",
    "filter",
    "find",
    "findAll",
    "findProject",
    "first",
    "get",
    "getAt",
    "matching",
    "parent",
    "project",
    "rootProject",
    "subprojects",
    "toList",
    "values",
];

/// Whether the chain that goes on at `k` behind a project, up to `to`, is
/// still a project, or one of its configurations.
fn leads(v: &View<'_>, k: usize, to: usize) -> bool {
    let mut k = k;
    let mut configurations = false;
    // After the accessor of a project: `childProjects.x`.
    let mut any = ["childProjects", "getChildProjects"].contains(&v.text(k.saturating_sub(1)));
    while k < to.min(v.toks.len()) {
        step(1);
        if ['(', '[', '{'].iter().any(|&c| v.p(k, c)) {
            match v.pair(k).filter(|&c| c > k) {
                Some(c) => k = c + 1,
                None => return true,
            }
            continue;
        }
        let word = v.text(k);
        let punct = v.toks.get(k).is_some_and(|t| t.kind == Kind::Punct);
        k += 1;
        if punct {
            continue;
        }
        match configurations {
            true if PAST.contains(&word) => return false,
            true => {}
            false if word == "configurations" => configurations = true,
            false if any || LEADS.contains(&word) => any = word == "childProjects",
            false => return false,
        }
    }
    true
}

/// Whether the value of the chain that has its first word at `i` and ends at
/// `to` is kept: in a variable, a list or a map, as what a function gives, or
/// as what one of the script `own` is given. `open` is the bracket around it.
fn kept(v: &View<'_>, i: usize, to: usize, open: Option<usize>, own: &Own<'_>) -> bool {
    let start = v.chain_start(i);
    // The first word of the chain says it.
    if start != i && !(v.id(start, "project") && start + 2 == i) {
        return false;
    }
    let block = open.filter(|&o| v.p(o, '{'));
    let word = |o: usize| v.head(o).word.map_or("", |w| v.text(w));
    let gives = |o: usize| {
        let w = word(o);
        ["lazy", "provider"].contains(&w) || own.functions.contains(w) || (o > 0 && v.p(o - 1, '='))
    };
    if v.p(to, '}') && block.is_some_and(gives) {
        return true;
    }
    let Some(b) = v.back(start, 1) else {
        return false;
    };
    if b.is_p('=') {
        // `classpath = ...` of a task is no variable.
        let name = start.checked_sub(2);
        let member = start > 2 && v.p(start - 3, '.');
        let extra = start > 3 && ["ext", "extra"].iter().any(|w| v.id(start - 4, w));
        return name.is_some_and(|n| {
            // `fun f() = `, `x["a"] = `, `val x: T = `.
            v.toks.get(n).is_some_and(|t| t.kind == Kind::Punct)
                || (start > 2 && (v.p(n - 1, ':') || v.p(n - 1, '>')))
                || (own.variables.contains(v.text(n)) && !member)
                || extra
                || block.is_some_and(|o| word(o) == "ext")
        });
    }
    let list = open.is_some_and(|o| v.p(o, '['));
    let given = open.is_some_and(|o| {
        let w = word(o);
        v.p(o, '(') && (own.functions.contains(w) || ["listOf", "mapOf", "setOf"].contains(&w))
    });
    b.is_id("return")
        || (b.is_p('+') || b.is_p('?') || (b.is_p('>') && start > 1 && v.p(start - 2, '-')))
        || b.is_p('[')
        || ((b.is_p(',') || b.is_p(':')) && list)
        || ((b.is_p('(') || b.is_p(',') || b.is_id("to")) && given)
}

/// Whether the project at `i` is what a configuration takes in Groovy:
/// `def d = api project(":x")`.
fn notation(v: &View<'_>, i: usize, own: &Own<'_>) -> bool {
    let line = v.toks.get(i).map(|t| t.line);
    v.back(i, 1).is_some_and(|b| {
        let config = own.configurations.contains(b.text.as_str());
        b.kind == Kind::Ident
            && Some(b.line) == line
            && (config || super::rule::is_configuration(&b.text))
            && !own.functions.contains(b.text.as_str())
    })
}

/// Whether a name in the block at `i` is looked up in the same project as
/// around it: the block of an `if`, and a closure that gets what it is for
/// as its variable, as `each` gives it.
fn keeps_project(v: &View<'_>, i: usize) -> bool {
    const EACH: &[&str] = &[
        "each",
        "eachWithIndex",
        "forEach",
        "forEachIndexed",
        "onEach",
        // This gets the build.
        "projectsEvaluated",
        // These get the plugin.
        "withId",
        "withPlugin",
    ];
    let word = v.head(i).word.map_or("", |w| v.text(w));
    EACH.contains(&word) || is_control(word)
}

/// Whether the word at `i` is one of the project around it: `x`,
/// `project.x`.
fn of_script(v: &View<'_>, i: usize) -> bool {
    let start = v.chain_start(i);
    start == i || (v.id(start, "project") && start + 2 == i)
}

/// The end of the chain that goes on at `k`, with its closures.
fn chain_end(v: &View<'_>, mut k: usize) -> usize {
    for _ in 0..MAX_CHAIN {
        step(1);
        if ['(', '[', '{'].iter().any(|&c| v.p(k, c)) {
            match v.pair(k).filter(|&c| c > k) {
                Some(c) => k = c + 1,
                None => return k,
            }
        } else if ['.', '?', '!', '*'].iter().any(|&c| v.p(k, c)) {
            k += 1;
            if v.toks.get(k).is_some_and(|t| t.kind != Kind::Punct) {
                k += 1;
            }
        } else {
            break;
        }
    }
    k
}
