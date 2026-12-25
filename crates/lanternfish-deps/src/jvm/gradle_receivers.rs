//! What a statement of a Gradle script is said of: which projects of the
//! build, and which of their configurations.
//!
//! `it.resolutionStrategy.force(...)` in `configurations.all {`,
//! `p.dependencies {` in `subprojects.each { p ->`, `apply plugin: "x"` in
//! `configure(subprojects.findAll { it.name != "a" }) {`: each closure hands
//! its body an element, as its receiver, as `it` or under a name. The chain
//! before a statement is read by what its names stand for there.
//!
//! Nothing is evaluated. What cannot be read is [`Thing::Unknown`], and a rule
//! for it may hold for any project and any configuration: it is never dropped.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use super::gradle::{Kind, NO_MATCH, Tok, logical_end, split_commas};
use super::gradle_scripts::{chain_start, is_kept};

/// Which projects of the build a statement is for.
#[derive(Debug, Clone)]
pub(super) struct Spread {
    pub over: Over,
    /// Counted from the root project, whichever script it is in.
    pub of_root: bool,
    /// What each of them has to meet.
    pub only: Vec<Pred>,
    /// It may leave out others too.
    pub partly: bool,
    /// It may be for the project of the script instead.
    pub or_own: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Over {
    /// `allprojects`: the declaring project itself too.
    All,
    Subprojects,
    /// `project(":x")`, by the paths.
    Only(Vec<String>),
    /// Projects that are not known.
    Any,
}

impl Spread {
    pub(super) fn any() -> Spread {
        Spread::of(Over::Any)
    }

    fn of(over: Over) -> Spread {
        Spread {
            over,
            of_root: false,
            only: Vec::new(),
            partly: false,
            or_own: false,
        }
    }

    /// Whether it is that of [`Spread::root`].
    pub(super) fn is_root(&self) -> bool {
        self.of_root && self.over == Over::Only(vec![":".to_string()])
    }

    pub(super) fn root() -> Spread {
        Spread {
            of_root: true,
            ..Spread::of(Over::Only(vec![":".to_string()]))
        }
    }
}

/// A condition on a project, as `it.name != "x"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Pred {
    Name(Text),
    Path(Text),
    /// `it.name in ["a", "b"]`, or a set of build logic by its name.
    NameIn(Result<Vec<Text>, String>),
    PathIn(Vec<Text>),
    NameStarts(String),
    NameEnds(String),
    Not(Box<Pred>),
    All(Vec<Pred>),
    One(Vec<Pred>),
    /// More than is read.
    Unknown,
}

/// A text, or the constant that has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Text {
    Is(String),
    Of(String),
}

/// Where a statement counts.
#[derive(Debug, Clone, Default)]
pub(super) struct Place {
    /// `None`: the project of the script itself.
    pub spread: Option<Spread>,
    /// For the classpath of the build script.
    pub buildscript: bool,
}

impl Place {
    fn any() -> Place {
        Place {
            spread: Some(Spread::any()),
            buildscript: false,
        }
    }
}

/// Which configurations a rule is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Which {
    All,
    One(String),
    /// Each of these, in turn.
    Each(Vec<String>),
    /// Some that are not known.
    Some,
}

/// What a name or a chain stands for.
#[derive(Debug, Clone)]
pub(super) enum Thing {
    /// One project, or each of several.
    Project(Place),
    /// `gradle`
    Build,
    /// `configurations`
    Configurations(Place),
    Configuration(Place, Which),
    Strategy(Place, Which),
    /// `dependencies`
    Dependencies(Place),
    Constraints(Place),
    /// Each of these texts, as in `["a", "b"].each { configurations[it] }`.
    Texts(Vec<String>),
    /// What a closure or a function gets from a caller that is not known.
    Unknown,
    /// Something that has a name here, but no meaning for versions.
    Other,
}

/// What a block means for what is in it.
#[derive(Debug, Clone, Default)]
pub(super) struct Meaning {
    /// Where the block opens.
    pub open: usize,
    /// The name of what it is called on: `all` of `configurations.all {`.
    name: String,
    /// What names without a receiver are read from.
    receiver: Option<Thing>,
    /// What `it` is, where the closure has no parameters.
    it: Option<Thing>,
    /// The parameters of the closure or the function.
    named: Vec<(String, Thing)>,
}

/// Longest chain that is read, in tokens, and how deep one goes into another.
const MAX_CHAIN: usize = 256;
const MAX_DEPTH: usize = 6;

/// Most configurations that one rule is kept for by their names.
const MAX_NAMES: usize = 8;

/// Calls that hand a closure what they are called on.
const SAME: &[&str] = &[
    "with",
    "run",
    "apply",
    "also",
    "let",
    "tap",
    "get",
    "afterEvaluate",
    "beforeEvaluate",
    "toList",
    "toSet",
    "asList",
    "asSequence",
    "stream",
    "sort",
    "sorted",
    "values",
    "iterator",
    "collect",
    "requireNotNull",
];

/// Those among them whose closure has it as `it` alone, in Kotlin.
const AS_IT: &[&str] = &["also", "let", "forEach", "forEachIndexed", "onEach"];

/// Calls that hand a closure each element.
const EACH: &[&str] = &[
    "all",
    "configureEach",
    "whenObjectAdded",
    "each",
    "forEach",
    "onEach",
    "eachWithIndex",
    "forEachIndexed",
];

/// Those that reach every element there will be.
const EACH_EVER: &[&str] = &["all", "configureEach", "whenObjectAdded"];

/// Calls that leave some elements out by a closure.
const FILTERS: &[&str] = &["filter", "findAll", "matching", "grep"];

/// Calls on a container that give one element by its name.
pub(super) const BY_NAME: &[&str] = &[
    "named",
    "getByName",
    "findByName",
    "getAt",
    "maybeCreate",
    "create",
    "register",
];

/// Names in `configurations` that are no configuration.
const OF_THE_CONTAINER: &[&str] = &[
    "names",
    "size",
    "isEmpty",
    "empty",
    "asMap",
    "first",
    "last",
    "find",
    "any",
    "every",
    "count",
    "withType",
    "filterNot",
    "filterIsInstance",
    "minus",
    "plus",
    "flatMap",
    "map",
    "creating",
    "getting",
    "registering",
    "existing",
    "configure",
    "containsKey",
    "contains",
    "detachedConfiguration",
    "resolvable",
    "consumable",
    "dependencyScope",
    "if",
    "else",
    "for",
    "while",
    "when",
    "switch",
    "try",
];

/// Whether `name` in `configurations` is a call or the like, and names no
/// configuration.
pub(super) fn is_of_the_container(name: &str) -> bool {
    [SAME, EACH, FILTERS, BY_NAME, OF_THE_CONTAINER]
        .iter()
        .any(|names| names.contains(&name))
}

/// Blocks of the build itself, whose closures get any of its projects.
pub(super) const OF_THE_BUILD: &[&str] = &[
    "beforeProject",
    "afterProject",
    "projectsLoaded",
    "projectsEvaluated",
];

/// What a project has that is read here.
const OF_A_PROJECT: &[&str] = &[
    "project",
    "findProject",
    "rootProject",
    "buildscript",
    "allprojects",
    "subprojects",
    "childProjects",
    "configurations",
    "dependencies",
    "gradle",
    "plugins",
    "pluginManager",
    "parent",
    "evaluationDependsOn",
];

/// Statements with a block that is no closure: `it` stays what it is.
const NO_CLOSURE: &[&str] = &[
    "if", "else", "for", "while", "when", "switch", "try", "catch", "finally",
];

fn is_word(t: &Tok) -> bool {
    matches!(t.kind, Kind::Ident | Kind::Str)
}

fn plain(t: &Tok) -> Option<String> {
    (t.kind == Kind::Str && !t.text.contains('$')).then(|| t.text.clone())
}

/// `getRootProject()` is `rootProject`.
fn property_of(getter: &str) -> Option<String> {
    let rest = getter.strip_prefix("get")?;
    let mut chars = rest.chars();
    let first = chars.next().filter(char::is_ascii_uppercase)?;
    Some(first.to_ascii_lowercase().to_string() + chars.as_str())
}

pub(super) struct Reader<'t> {
    toks: &'t [Tok],
    m: &'t [usize],
    kotlin: bool,
    /// Variables with one value: where that starts, and where it ends.
    named: HashMap<&'t str, Option<(usize, usize)>>,
    /// Those that something is added to.
    longer: HashSet<&'t str>,
    /// The open blocks, outermost first.
    pub open: Vec<Meaning>,
    /// How many of them count, while the value of a variable is read.
    within: Cell<Option<usize>>,
    /// What the variables stand for that were read.
    values: RefCell<HashMap<String, Thing>>,
}

/// One part of a chain: `.name(args) { closure }`.
struct Part<'t> {
    name: &'t str,
    args: Option<(usize, usize)>,
    closure: Option<(usize, usize)>,
}

impl<'t> Reader<'t> {
    pub(super) fn new(toks: &'t [Tok], m: &'t [usize], kotlin: bool) -> Reader<'t> {
        let mut named: HashMap<&str, Option<(usize, usize)>> = HashMap::new();
        let mut longer: HashSet<&str> = HashSet::new();
        for (i, t) in toks.iter().enumerate() {
            let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
            let before = i.checked_sub(1).and_then(|k| toks.get(k));
            if t.kind != Kind::Ident || before.is_some_and(|p| p.is_p('.')) {
                continue;
            }
            // `list << x`, `list += x`, `list.add(x)`
            let adds = |k: usize| {
                let name = toks.get(k).map_or("", |t| t.text.as_str());
                name.starts_with("add") || name.starts_with("remove") || name.starts_with("put")
            };
            if (is(i + 1, '<') && is(i + 2, '<'))
                || ((is(i + 1, '+') || is(i + 1, '-')) && is(i + 2, '='))
                || (is(i + 1, '.') && adds(i + 2))
            {
                longer.insert(&t.text);
            }
            // `val mine by configurations.creating`
            let mut from = i + 1;
            if is(from, ':') && kotlin {
                from += 2;
            }
            let by = toks.get(from).is_some_and(|t| t.is_id("by"));
            if !by && !(is(from, '=') && !is(from + 1, '=')) {
                continue;
            }
            let declares = before.is_some_and(|p| p.kind == Kind::Ident && p.line == t.line);
            let value = declares.then(|| {
                // No more than is read of it: many can stand on one line.
                let near = toks.get(..from + MAX_CHAIN + 2).unwrap_or(toks);
                let end = logical_end(near, m, from + 1, false);
                (from + 1, end)
            });
            // One that is assigned again has no one value.
            named
                .entry(&t.text)
                .and_modify(|v| *v = None)
                .or_insert(value);
        }
        Reader {
            toks,
            m,
            kotlin,
            named,
            longer,
            open: Vec::new(),
            within: Cell::new(None),
            values: RefCell::default(),
        }
    }

    /// Where the value of a variable is, and `Some(None)` where it has several.
    /// In the value of another one it is not looked up.
    fn value_of(&self, name: &str) -> Option<&Option<(usize, usize)>> {
        self.named.get(name).filter(|_| self.within.get().is_none())
    }

    fn blocks(&self) -> &[Meaning] {
        let all = self.within.get().unwrap_or(self.open.len());
        self.open.get(..all).unwrap_or(&self.open)
    }

    fn tok(&self, k: usize) -> Option<&'t Tok> {
        self.toks.get(k)
    }

    fn is(&self, k: usize, c: char) -> bool {
        self.tok(k).is_some_and(|t| t.is_p(c))
    }

    /// The bracket that closes the one that opens at `k`.
    fn close(&self, k: usize) -> Option<usize> {
        self.m.get(k).copied().filter(|c| *c != NO_MATCH && *c > k)
    }

    // ------------------------------------------------------------ blocks

    /// Read what the block that opens at `i` means, whose innermost open
    /// bracket before it is at `bracket`.
    pub(super) fn enter(&mut self, i: usize, bracket: Option<usize>) {
        let mut found = self.meaning(i, bracket);
        found.open = i;
        let given = found.it.clone().unwrap_or(Thing::Unknown);
        let names = self.parameters(i);
        if !names.is_empty() {
            // The first is the element, and another its index or the like.
            found.it = None;
            for (k, name) in names.into_iter().enumerate() {
                let thing = if k == 0 { given.clone() } else { Thing::Other };
                found.named.push((name, thing));
            }
        }
        self.open.push(found);
    }

    /// The names of `{ a, b ->`, `{ Configuration c ->`, `{ c: Project ->`.
    fn parameters(&self, open: usize) -> Vec<String> {
        let mut parts: Vec<Vec<&Tok>> = vec![Vec::new()];
        for k in open + 1..open + 32 {
            let Some(t) = self.tok(k) else {
                break;
            };
            if t.is_p('-') && self.is(k + 1, '>') {
                let name = |part: &Vec<&Tok>| {
                    let mut names = part.iter().filter(|t| t.kind == Kind::Ident);
                    let one = if self.kotlin {
                        names.next()
                    } else {
                        names.next_back()
                    };
                    one.map(|t| t.text.clone())
                };
                return parts.iter().filter_map(name).collect();
            }
            if t.is_p(',') {
                parts.push(Vec::new());
            } else if t.kind == Kind::Ident || [':', '<', '>', '?', '.'].iter().any(|c| t.is_p(*c))
            {
                if let Some(last) = parts.last_mut() {
                    last.push(t);
                }
            } else {
                break;
            }
        }
        Vec::new()
    }

    fn meaning(&self, i: usize, bracket: Option<usize>) -> Meaning {
        let mut out = Meaning::default();
        let Some(last) = i.checked_sub(1) else {
            return out;
        };
        // The function that has the block for its body.
        if is_kept(self.toks, self.m, i) {
            return self.of_a_function(last);
        }
        // `all({ ... })`: a closure among the arguments.
        let inner = bracket.filter(|b| self.is(*b, '(') && (self.is(last, ',') || last == *b));
        let (name, args) = match inner {
            Some(b) => {
                let args = (last > b).then_some((b + 1, last));
                (b.checked_sub(1), args)
            }
            None if self.is(last, ')') => {
                let start = self.m.get(last).copied().filter(|o| *o < last);
                let before = start.and_then(|o| self.before_types(o.checked_sub(1)?));
                (before, start.map(|o| (o + 1, last)))
            }
            None => (Some(last), None),
        };
        let Some(name) = name else {
            return out;
        };
        // `configurations["x"] {`
        let word = self.tok(name).filter(|t| is_word(t));
        let (start, _) = chain_start(self.toks, self.m, name);
        let text = word.map_or("", |t| t.text.as_str());
        out.name = text.to_string();
        if NO_CLOSURE.contains(&text) {
            // `for (p in subprojects) {`
            if let Some((a, b)) = args.filter(|_| text == "for") {
                out.named.extend(self.of_a_loop(a, b));
            }
            return out;
        }
        let on = (start < name && word.is_some())
            .then(|| self.read(start, self.end_of_receiver(name), 0));
        // Unless it is known, a closure gets something of its own.
        out.it = Some(match &on {
            Some(Thing::Other | Thing::Texts(_)) => Thing::Other,
            _ => Thing::Unknown,
        });
        let around = || on.clone().or_else(|| self.receiver().cloned());
        let both = |out: &mut Meaning, thing: Thing| {
            out.it = Some(thing.clone());
            out.receiver = Some(thing);
        };
        let place = || match &on {
            None => Some(self.place()),
            Some(on) => place_of(on),
        };
        match text {
            "allprojects" | "subprojects" => {
                let all = self.step(on.as_ref(), text, None, None);
                both(&mut out, all);
            }
            "configure" if args.is_none() && on.is_some() => {
                if let Some(of) = on.clone() {
                    both(&mut out, self.element(of, "each"));
                }
            }
            "configure" => {
                let of = args.map(|(a, b)| self.read(a, b, 0));
                both(
                    &mut out,
                    match of {
                        Some(
                            t
                            @ (Thing::Project(_) | Thing::Configuration(..) | Thing::Strategy(..)),
                        ) => t,
                        Some(Thing::Configurations(p)) => Thing::Configuration(p, Which::Some),
                        _ => Thing::Project(Place::any()),
                    },
                );
            }
            "project" if args.is_some() => {
                let one = self.step(on.as_ref(), text, args, None);
                both(&mut out, one);
            }
            "buildscript" => {
                if let Some(p) = place() {
                    let buildscript = Place {
                        buildscript: true,
                        ..p
                    };
                    both(&mut out, Thing::Project(buildscript));
                }
            }
            "dependencies" => match &on {
                Some(Thing::Configuration(..)) => out.receiver = Some(Thing::Other),
                _ => out.receiver = place().map(Thing::Dependencies),
            },
            "constraints" => {
                if let Some(Thing::Dependencies(p)) = around() {
                    out.receiver = Some(Thing::Constraints(p));
                }
            }
            name if OF_THE_BUILD.contains(&name) => both(&mut out, Thing::Project(Place::any())),
            name if SAME.contains(&name) => {
                let of = match (&on, args) {
                    // `with(configurations.a) {`
                    (None, Some((a, b))) if name == "with" => Some(self.read(a, b, 0)),
                    // `apply { plugin("x") }`: of a project it takes no closure
                    // for the project.
                    (None | Some(Thing::Project(_)), _) if name == "apply" => None,
                    (None, _) if name.ends_with("Evaluate") => Some(Thing::Project(self.place())),
                    _ => around(),
                };
                if let Some(of) = of {
                    if !(self.kotlin && AS_IT.contains(&name)) {
                        out.receiver = Some(of.clone());
                    }
                    out.it = Some(of);
                }
            }
            name if EACH.contains(&name) || FILTERS.contains(&name) => {
                if let Some(of) = around().map(|of| self.element(of, name)) {
                    let of_configurations = matches!(
                        of,
                        Thing::Configurations(_) | Thing::Configuration(..) | Thing::Strategy(..)
                    );
                    let own = of_configurations && !AS_IT.contains(&name);
                    out.receiver = own.then(|| of.clone());
                    out.it = Some(of);
                }
            }
            name => match self.read(start, i, 0) {
                t @ (Thing::Configurations(_) | Thing::Configuration(..) | Thing::Strategy(..)) => {
                    both(&mut out, t);
                }
                // `gradle.rootProject {`
                t @ Thing::Project(_) if name == "rootProject" => both(&mut out, t),
                // `configurations.api.map {`: what it is called on, most likely.
                _ => {
                    if let Some(of @ (Thing::Configurations(_) | Thing::Configuration(..))) = on {
                        out.it = Some(self.element(of, "each"));
                    }
                }
            },
        }
        out
    }

    /// A function, or a closure that is only kept, whose head ends at `last`.
    fn of_a_function(&self, last: usize) -> Meaning {
        let mut out = Meaning {
            it: Some(Thing::Unknown),
            ..Meaning::default()
        };
        // `ext.pin = { ... }`: any project may run it.
        if self.is(last, '=') {
            let name = last.checked_sub(1);
            let start = name.map(|n| chain_start(self.toks, self.m, n).0);
            let before = start.and_then(|s| self.tok(s.checked_sub(1)?));
            let line = name.and_then(|n| self.tok(n)).map(|t| t.line);
            let own = before.is_some_and(|t| t.kind == Kind::Ident && Some(t.line) == line);
            if !own {
                out.receiver = Some(Thing::Project(Place::any()));
            }
            return out;
        }
        // `def pin(Configuration c) {`, `fun Project.pin(c: Configuration) {`.
        let end = (0..12)
            .filter_map(|back| last.checked_sub(back))
            .find(|k| self.is(*k, ')'));
        let start = end.and_then(|end| self.m.get(end).copied().filter(|o| *o < end));
        let (Some(start), Some(end)) = (start, end) else {
            return out;
        };
        for part in split_commas(self.toks.get(start + 1..end).unwrap_or_default()) {
            let mut names = part.iter().filter(|t| t.kind == Kind::Ident);
            let name = if self.kotlin {
                names.next()
            } else {
                names.next_back()
            };
            let named = name.map(|name| (name.text.clone(), Thing::Unknown));
            out.named.extend(named);
        }
        let extends = start
            .checked_sub(2)
            .is_some_and(|k| self.is(k, '.') && self.kotlin);
        if extends {
            let of = start.checked_sub(3).and_then(|k| self.tok(k));
            out.receiver = Some(match of.map(|t| t.text.as_str()) {
                Some("Project") => Thing::Project(Place::any()),
                Some("DependencyHandler" | "DependencyHandlerScope") => {
                    Thing::Dependencies(Place::any())
                }
                _ => Thing::Unknown,
            });
        }
        out
    }

    /// The variable of `for (p in subprojects)` and `for (Project p : list)`.
    fn of_a_loop(&self, a: usize, b: usize) -> Option<(String, Thing)> {
        let at =
            (a..b).find(|k| self.is(*k, ':') || self.tok(*k).is_some_and(|t| t.is_id("in")))?;
        let name = self
            .tok(at.checked_sub(1)?)
            .filter(|t| t.kind == Kind::Ident)?;
        let of = self.read(at + 1, b, 0);
        Some((name.text.clone(), self.element(of, "each")))
    }

    /// The callee before `<...>` that ends at `k`.
    fn before_types(&self, mut k: usize) -> Option<usize> {
        if !self.is(k, '>') {
            return Some(k);
        }
        let mut depth = 0usize;
        for _ in 0..32 {
            if self.is(k, '>') {
                depth += 1;
            } else if self.is(k, '<') {
                depth -= 1;
            }
            k = k.checked_sub(1)?;
            if depth == 0 {
                return Some(k);
            }
        }
        None
    }

    /// Where the receiver ends of the name at `k`: before `.`, `?.` or `*.`.
    fn end_of_receiver(&self, k: usize) -> usize {
        let mut end = k.saturating_sub(1);
        while end > 0 && ['?', '*', '!'].iter().any(|c| self.is(end - 1, *c)) {
            end -= 1;
        }
        end
    }

    // ------------------------------------------------------------ names

    /// What names without a receiver are read from.
    fn receiver(&self) -> Option<&Thing> {
        self.blocks().iter().rev().find_map(|b| b.receiver.as_ref())
    }

    /// The project that is meant where none is named.
    fn project(&self) -> Option<&Place> {
        self.blocks().iter().rev().find_map(|b| match &b.receiver {
            Some(Thing::Project(place)) => Some(place),
            _ => None,
        })
    }

    pub(super) fn place(&self) -> Place {
        self.project().cloned().unwrap_or_default()
    }

    /// The configurations that a rule is for where none is named, and their
    /// project.
    fn strategy(&self) -> (Place, Which) {
        for b in self.blocks().iter().rev() {
            for thing in b.receiver.iter().chain(&b.it) {
                match thing {
                    Thing::Strategy(p, w) | Thing::Configuration(p, w) => {
                        return (p.clone(), w.clone());
                    }
                    Thing::Project(p) => return (p.clone(), Which::Some),
                    _ => {}
                }
            }
        }
        (Place::default(), Which::Some)
    }

    /// The configurations that the rule named at `i` is for, as the `force` of
    /// `configurations.a.resolutionStrategy.force(...)`.
    pub(super) fn rule(&self, i: usize) -> (Place, Which) {
        let (start, _) = chain_start(self.toks, self.m, i);
        if start == i {
            return self.strategy();
        }
        match self.read(start, self.end_of_receiver(i), 0) {
            Thing::Strategy(p, w) | Thing::Configuration(p, w) => (p, w),
            Thing::Configurations(p) => (p, Which::Some),
            Thing::Unknown => (Place::any(), Which::Some),
            _ => (self.strategy().0, Which::Some),
        }
    }

    /// The configurations that the call named at `i` is made on, and their
    /// project: `configurations.api.withDependencies {`. `None`: on none.
    pub(super) fn of_configurations(&self, i: usize) -> Option<(Place, Which)> {
        let (start, _) = chain_start(self.toks, self.m, i);
        let on = if start == i {
            self.receiver().cloned()?
        } else {
            self.read(start, self.end_of_receiver(i), 0)
        };
        match on {
            Thing::Configurations(p) => Some((p, Which::Some)),
            Thing::Configuration(p, which) => Some((p, which)),
            Thing::Unknown if start < i => Some((Place::any(), Which::Some)),
            _ => None,
        }
    }

    /// The projects that the statement named at `i` is for, as the `apply` of
    /// `p.apply(plugin = "x")`. `None`: it is said of something else.
    pub(super) fn statement(&self, i: usize) -> Option<Place> {
        let (start, _) = chain_start(self.toks, self.m, i);
        if start == i {
            let mut place = self.place();
            // In a closure inside of that of `subprojects {` the method is
            // that of the script to Groovy 3, and of the subproject to
            // Groovy 4: the project goes by the version of Gradle.
            let closure = |b: &&Meaning| b.it.is_some() || !b.named.is_empty();
            let direct = [
                "allprojects",
                "subprojects",
                "configure",
                "project",
                "rootProject",
            ];
            let nested = (self.blocks().iter().rev().find(closure))
                .is_some_and(|b| !direct.contains(&b.name.as_str()));
            if let Some(spread) = place.spread.as_mut().filter(|_| nested && !self.kotlin) {
                (spread.partly, spread.or_own) = (true, true);
            }
            return Some(place);
        }
        place_of(&self.read(start, self.end_of_receiver(i), 0))
    }

    /// What the name at `i` is called on, whose chain starts at `start`.
    pub(super) fn on(&self, start: usize, i: usize) -> Thing {
        self.read(start, self.end_of_receiver(i), 0)
    }

    /// The projects of the `dependencies` that hold the innermost block, and
    /// whether that is known of it.
    pub(super) fn dependencies(&self) -> Place {
        let of = self.blocks().iter().rev().find_map(|b| match &b.receiver {
            Some(Thing::Dependencies(p) | Thing::Constraints(p)) => Some(p.clone()),
            _ => None,
        });
        of.unwrap_or_else(|| self.place())
    }

    fn element(&self, of: Thing, name: &str) -> Thing {
        match of {
            Thing::Configurations(p) if EACH_EVER.contains(&name) => {
                Thing::Configuration(p, Which::All)
            }
            // `each` misses those that are made later.
            Thing::Configurations(p) => Thing::Configuration(p, Which::Some),
            of => of,
        }
    }

    fn read(&self, a: usize, b: usize, depth: usize) -> Thing {
        if depth > MAX_DEPTH || b <= a || b - a > MAX_CHAIN {
            return Thing::Unknown;
        }
        let mut k = a;
        let mut thing = match self.tok(a) {
            Some(t) if t.is_p('[') => {
                let Some(end) = self.close(a) else {
                    return Thing::Unknown;
                };
                k = end + 1;
                self.list(a + 1, end, depth)
            }
            Some(t) if t.is_p('(') => {
                let Some(end) = self.close(a) else {
                    return Thing::Unknown;
                };
                k = end + 1;
                self.read(a + 1, end, depth + 1)
            }
            Some(t) if t.is_id("this") && self.is(a + 1, '@') => {
                k = a + 3;
                let label = self.tok(a + 2).map_or("", |t| t.text.as_str());
                let of = self.blocks().iter().rev().find(|b| b.name == label);
                (of.and_then(|b| b.receiver.clone())).unwrap_or(Thing::Unknown)
            }
            Some(t)
                if t.kind == Kind::Ident
                    || (depth == 0
                        && matches!(self.receiver(), Some(Thing::Configurations(_)))) =>
            {
                let part = self.part(&mut k);
                self.base(&part, depth)
            }
            _ => return Thing::Other,
        };
        while k < b {
            // `subprojects - project(":x")`
            if self.is(k, '-') {
                return partly(thing);
            }
            if self.is(k, '+') {
                return match thing {
                    Thing::Project(_) => Thing::Project(Place::any()),
                    thing => partly(thing),
                };
            }
            if self.is(k, '[') {
                let Some(end) = self.close(k) else {
                    return Thing::Unknown;
                };
                thing = self.step(Some(&thing), "getAt", Some((k + 1, end)), None);
                k = end + 1;
                continue;
            }
            if self.tok(k).is_some_and(|t| t.is_id("as")) {
                return thing;
            }
            let mut dot = k;
            while ['?', '*', '!'].iter().any(|c| self.is(dot, *c)) {
                dot += 1;
            }
            // `x!!`
            if dot >= b {
                return thing;
            }
            if !self.is(dot, '.') || !self.tok(dot + 1).is_some_and(is_word) {
                return Thing::Unknown;
            }
            k = dot + 1;
            let part = self.part(&mut k);
            thing = self.step(Some(&thing), part.name, part.args, part.closure);
        }
        thing
    }

    /// The part of a chain whose name is at `k`, which moves on behind it.
    fn part(&self, k: &mut usize) -> Part<'t> {
        let name = self.tok(*k).map_or("", |t| t.text.as_str());
        *k += 1;
        let mut within = |open: char| {
            let end = self.close(*k).filter(|_| self.is(*k, open))?;
            let inner = (*k + 1, end);
            *k = end + 1;
            Some(inner)
        };
        let args = within('(');
        let closure = within('{');
        Part {
            name,
            args,
            closure,
        }
    }

    /// The elements of `[a, b]`: projects, or configurations.
    fn list(&self, a: usize, b: usize, depth: usize) -> Thing {
        let mut paths: Vec<String> = Vec::new();
        let mut of_root = true;
        let mut configurations: Option<(Place, Vec<Which>)> = None;
        let elements = split_commas(self.toks.get(a..b).unwrap_or_default());
        let texts = elements.iter().map(|e| match &e[..] {
            [one] => plain(one),
            _ => None,
        });
        if let Some(texts) = texts
            .collect::<Option<Vec<String>>>()
            .filter(|t| !t.is_empty())
        {
            return Thing::Texts(texts);
        }
        let mut from = a;
        let mut k = a;
        while k <= b {
            if k < b && !self.is(k, ',') {
                k = self.close(k).unwrap_or(k) + 1;
                continue;
            }
            let one = (from < k).then(|| self.read(from, k, depth + 1));
            from = k + 1;
            k += 1;
            match one {
                None => {}
                Some(Thing::Project(Place {
                    spread:
                        Some(Spread {
                            over: Over::Only(more),
                            only,
                            partly: false,
                            of_root: root,
                            or_own: false,
                        }),
                    buildscript: false,
                })) if only.is_empty() && configurations.is_none() => {
                    let absolute = more.iter().all(|p| p.starts_with(':'));
                    of_root &= root || absolute;
                    paths.extend(more);
                }
                Some(Thing::Configuration(p, w)) if paths.is_empty() => {
                    configurations.get_or_insert((p, Vec::new())).1.push(w);
                }
                Some(Thing::Project(_)) => return Thing::Project(Place::any()),
                Some(Thing::Other | Thing::Texts(_)) => return Thing::Other,
                Some(_) => return Thing::Unknown,
            }
        }
        match configurations {
            Some((p, which)) => match &which[..] {
                [one] => Thing::Configuration(p, one.clone()),
                _ => Thing::Configuration(p, Which::Some),
            },
            None if paths.is_empty() => Thing::Other,
            None => Thing::Project(Place {
                spread: Some(Spread {
                    of_root,
                    ..Spread::of(Over::Only(paths))
                }),
                buildscript: false,
            }),
        }
    }

    /// What a name stands for where nothing is before it.
    fn base(&self, part: &Part<'_>, depth: usize) -> Thing {
        if part.args.is_none() {
            // The parameters of the blocks around it.
            for b in self.blocks().iter().rev() {
                if let Some((_, thing)) = b.named.iter().find(|(n, _)| n == part.name) {
                    return thing.clone();
                }
                let own = || !self.kotlin || b.receiver.is_none() || AS_IT.contains(&&*b.name);
                if part.name == "it"
                    && let Some(it) = b.it.as_ref().filter(|_| own())
                {
                    return it.clone();
                }
            }
        }
        match (part.name, part.args) {
            ("this", _) if self.kotlin => {
                return self
                    .receiver()
                    .cloned()
                    .unwrap_or_else(|| Thing::Project(Place::default()));
            }
            ("this", _) => return Thing::Project(Place::default()),
            ("delegate", _) => return self.receiver().cloned().unwrap_or(Thing::Unknown),
            ("listOf" | "setOf" | "listOfNotNull", Some((a, b))) => return self.list(a, b, depth),
            ("gradle", None) => return Thing::Build,
            ("resolutionStrategy", _) => {
                let (p, w) = self.strategy();
                return Thing::Strategy(p, w);
            }
            _ => {}
        }
        // Inside of `configurations {`.
        if let Some(on @ Thing::Configurations(_)) = self.receiver()
            && !["configurations", "project", "rootProject"].contains(&part.name)
            && self.value_of(part.name).is_none()
        {
            return self.step(Some(on), part.name, part.args, part.closure);
        }
        let of_a_project = self.step(None, part.name, part.args, part.closure);
        if !matches!(of_a_project, Thing::Other) {
            return of_a_project;
        }
        match self.value_of(part.name) {
            Some(Some((a, b))) if part.args.is_none() => self.variable(part.name, *a, *b, depth),
            Some(_) => Thing::Unknown,
            None => Thing::Other,
        }
    }

    /// The value of a variable, read where it is assigned.
    fn variable(&self, name: &str, a: usize, b: usize, depth: usize) -> Thing {
        // `val mine by configurations.creating`
        if a.checked_sub(1)
            .and_then(|k| self.tok(k))
            .is_some_and(|t| t.is_id("by"))
        {
            return match self.tok(a) {
                Some(t) if t.is_id("configurations") => {
                    Thing::Configuration(self.place(), Which::One(name.to_string()))
                }
                _ => Thing::Unknown,
            };
        }
        // It is read in the blocks that are around it there, which are around
        // what uses it too, and so once for all.
        if let Some(known) = self.values.borrow().get(name) {
            return known.clone();
        }
        let value = self.read_variable(name, a, b, depth);
        self.values
            .borrow_mut()
            .insert(name.to_string(), value.clone());
        value
    }

    fn read_variable(&self, name: &str, a: usize, b: usize, depth: usize) -> Thing {
        // In the blocks that are around it there, which are around what reads
        // it too.
        let around = (self.blocks().iter())
            .take_while(|o| o.open < a && self.close(o.open).is_none_or(|end| end >= b))
            .count();
        let before = self.within.replace(Some(around));
        let value = self.read(a, b, depth + 1);
        self.within.set(before);
        if self.longer.contains(name) {
            return match value {
                Thing::Configuration(p, _) => Thing::Configuration(p, Which::Some),
                Thing::Project(_) => Thing::Project(Place::any()),
                _ => Thing::Unknown,
            };
        }
        match value {
            Thing::Other => Thing::Unknown,
            thing => thing,
        }
    }

    /// `on.name(args) { closure }`; without `on` what the project has.
    fn step(
        &self,
        on: Option<&Thing>,
        name: &str,
        args: Option<(usize, usize)>,
        closure: Option<(usize, usize)>,
    ) -> Thing {
        let getter = args.filter(|(a, b)| a == b).and_then(|_| property_of(name));
        let name = getter.as_deref().unwrap_or(name);
        let args = args.filter(|_| getter.is_none());
        let own;
        let on = match on {
            Some(on) => on,
            None => {
                if !OF_A_PROJECT.contains(&name) {
                    return Thing::Other;
                }
                own = Thing::Project(self.place());
                &own
            }
        };
        let text = || {
            let (a, b) = args?;
            let one = self.tok(a).filter(|_| b == a + 1)?;
            plain(one)
        };
        match on {
            Thing::Project(place) => match name {
                "project" if args.is_none() => on.clone(),
                "project" | "findProject" => match text() {
                    // A path that does not start at the root counts from the
                    // project it is asked of.
                    Some(path) if path.starts_with(':') || is_own(place) => Thing::Project(Place {
                        spread: Some(Spread::of(Over::Only(vec![path]))),
                        buildscript: false,
                    }),
                    _ => Thing::Project(Place::any()),
                },
                "rootProject" => Thing::Project(Place {
                    spread: Some(Spread::root()),
                    buildscript: false,
                }),
                "buildscript" => Thing::Project(Place {
                    buildscript: true,
                    ..place.clone()
                }),
                "allprojects" => below(place, Over::All),
                "subprojects" => below(place, Over::Subprojects),
                "childProjects" => partly(below(place, Over::Subprojects)),
                "configurations" => Thing::Configurations(place.clone()),
                "dependencies" => Thing::Dependencies(place.clone()),
                "gradle" => Thing::Build,
                "plugins" | "pluginManager" => on.clone(),
                name if FILTERS.contains(&name) => {
                    let pred = closure
                        .or(args)
                        .map_or(Pred::Unknown, |(a, b)| self.predicate(a, b));
                    let mut place = place.clone();
                    match &mut place.spread {
                        Some(spread) => spread.only.push(pred),
                        None => place.spread = Some(Spread::any()),
                    }
                    Thing::Project(place)
                }
                name if SAME.contains(&name) || EACH.contains(&name) => on.clone(),
                // One of several projects.
                "first" | "last" | "find" | "getAt" | "minus" | "plus" | "filterNot"
                | "sortedBy" => partly(on.clone()),
                "parent" | "evaluationDependsOn" => Thing::Project(Place::any()),
                _ if is_own(place) || !is_several(place) => Thing::Other,
                _ => Thing::Unknown,
            },
            Thing::Build => match name {
                "allprojects" | "subprojects" => Thing::Project(Place {
                    spread: Some(Spread {
                        of_root: true,
                        ..Spread::of(if name == "allprojects" {
                            Over::All
                        } else {
                            Over::Subprojects
                        })
                    }),
                    buildscript: false,
                }),
                "rootProject" => Thing::Project(Place {
                    spread: Some(Spread::root()),
                    buildscript: false,
                }),
                "gradle" | "lifecycle" => Thing::Build,
                _ => Thing::Unknown,
            },
            Thing::Configurations(place) => {
                let one = |name: Option<String>| {
                    Thing::Configuration(place.clone(), name.map_or(Which::Some, Which::One))
                };
                match name {
                    "resolutionStrategy" => Thing::Strategy(place.clone(), Which::Some),
                    name if BY_NAME.contains(&name) => {
                        match args.map(|(a, b)| self.read(a, b, 1)) {
                            Some(Thing::Texts(names)) if names.len() <= MAX_NAMES => {
                                Thing::Configuration(place.clone(), Which::Each(names))
                            }
                            _ => one(text()),
                        }
                    }
                    "all" | "configureEach" if closure.is_some() => {
                        Thing::Configuration(place.clone(), Which::All)
                    }
                    name if SAME.contains(&name) => on.clone(),
                    name if is_of_the_container(name) || name.contains('$') => one(None),
                    name if args.is_none() => one(Some(name.to_string())),
                    _ => one(None),
                }
            }
            Thing::Configuration(place, which) => match name {
                "resolutionStrategy" => Thing::Strategy(place.clone(), which.clone()),
                name if SAME.contains(&name) || EACH.contains(&name) => on.clone(),
                name if is_of_the_container(name) => {
                    Thing::Configuration(place.clone(), Which::Some)
                }
                _ => Thing::Other,
            },
            Thing::Strategy(..) => on.clone(),
            Thing::Texts(_) if SAME.contains(&name) || EACH.contains(&name) => on.clone(),
            Thing::Texts(_) => Thing::Other,
            Thing::Dependencies(place) if name == "constraints" => {
                Thing::Constraints(place.clone())
            }
            Thing::Dependencies(_) | Thing::Constraints(_) => Thing::Other,
            Thing::Unknown | Thing::Other => match name {
                "configurations" => Thing::Configurations(Place::any()),
                "resolutionStrategy" => Thing::Strategy(Place::any(), Which::Some),
                "rootProject" => Thing::Project(Place {
                    spread: Some(Spread::root()),
                    buildscript: false,
                }),
                "allprojects" | "subprojects" => Thing::Project(Place::any()),
                "dependencies" if matches!(on, Thing::Unknown) => Thing::Dependencies(Place::any()),
                _ => on.clone(),
            },
        }
    }

    // ------------------------------------------------------------ filters

    /// The condition of `{ it.name != "x" && ... }`, whose body is
    /// `toks[a..b]`.
    fn predicate(&self, a: usize, b: usize) -> Pred {
        let Some(open) = a.checked_sub(1) else {
            return Pred::Unknown;
        };
        let names = self.parameters(open);
        let mut from = a;
        let it = match &names[..] {
            [] => "it",
            [one] => {
                from = (a..b)
                    .find(|k| self.is(*k, '-') && self.is(k + 1, '>'))
                    .map_or(b, |k| k + 2);
                one
            }
            _ => return Pred::Unknown,
        };
        let body = self.toks.get(from..b).unwrap_or_default();
        if body.is_empty() || body.len() > MAX_CHAIN {
            return Pred::Unknown;
        }
        condition(body, it, 0)
    }
}

/// Where the `dependencies` blocks open that are for other projects than that
/// of the script: `subprojects.each { p -> p.dependencies {`.
pub(crate) fn of_others(toks: &[Tok], m: &[usize], kotlin: bool) -> HashSet<usize> {
    let mut reader = Reader::new(toks, m, kotlin);
    let mut brackets: Vec<usize> = Vec::new();
    let mut out = HashSet::new();
    for (i, t) in toks.iter().enumerate() {
        if ['(', '[', '{'].iter().any(|c| t.is_p(*c)) {
            if t.is_p('{') {
                let around = brackets.last().copied();
                reader.enter(i, around.filter(|b| !reader.is(*b, '{')));
                let of = i.checked_sub(1).and_then(|k| toks.get(k));
                let others = reader.dependencies().spread.is_some();
                if others && of.is_some_and(|t| t.is_id("dependencies")) {
                    out.insert(i);
                }
            }
            brackets.push(i);
        } else if [')', ']', '}'].iter().any(|c| t.is_p(*c))
            && m.get(i).is_some_and(|o| *o != NO_MATCH)
        {
            brackets.pop();
            if t.is_p('}') {
                reader.open.pop();
            }
        }
    }
    out
}

fn is_own(place: &Place) -> bool {
    place.spread.is_none()
}

fn is_several(place: &Place) -> bool {
    let of = place.spread.as_ref().map(|s| &s.over);
    !matches!(of, Some(Over::Only(paths)) if paths.len() == 1)
}

/// The project a statement is for that is called on `thing`.
fn place_of(thing: &Thing) -> Option<Place> {
    match thing {
        Thing::Project(p) | Thing::Dependencies(p) | Thing::Constraints(p) => Some(p.clone()),
        Thing::Unknown => Some(Place::any()),
        _ => None,
    }
}

/// `subprojects` and `allprojects` of a project.
fn below(place: &Place, over: Over) -> Thing {
    let spread = match &place.spread {
        None => Spread::of(over),
        Some(s) if s.is_root() => Spread {
            of_root: true,
            ..Spread::of(over)
        },
        _ => Spread::any(),
    };
    Thing::Project(Place {
        spread: Some(spread),
        buildscript: false,
    })
}

/// Some of what `thing` is, and which is not known.
fn partly(thing: Thing) -> Thing {
    match thing {
        Thing::Project(Place {
            spread: Some(mut spread),
            buildscript,
        }) => {
            spread.partly = true;
            Thing::Project(Place {
                spread: Some(spread),
                buildscript,
            })
        }
        Thing::Configurations(p) | Thing::Configuration(p, _) => {
            Thing::Configuration(p, Which::Some)
        }
        Thing::Other => Thing::Other,
        _ => Thing::Unknown,
    }
}

/// The parts of `toks` between the operator `op op` outside of brackets.
fn split_twice(toks: &[Tok], op: char) -> Vec<&[Tok]> {
    let (mut out, mut from, mut depth) = (Vec::new(), 0, 0usize);
    for (k, t) in toks.iter().enumerate() {
        if ['(', '[', '{'].iter().any(|c| t.is_p(*c)) {
            depth += 1;
        } else if [')', ']', '}'].iter().any(|c| t.is_p(*c)) {
            depth = depth.saturating_sub(1);
        } else if depth == 0
            && k >= from
            && t.is_p(op)
            && toks.get(k + 1).is_some_and(|n| n.is_p(op))
        {
            out.push(toks.get(from..k).unwrap_or_default());
            from = k + 2;
        }
    }
    out.push(toks.get(from..).unwrap_or_default());
    out
}

/// Whether the brackets of `toks` start and end it: `(a && b)`.
fn is_group(toks: &[Tok]) -> bool {
    let mut depth = 0usize;
    for (k, t) in toks.iter().enumerate() {
        if t.is_p('(') {
            depth += 1;
        } else if t.is_p(')') {
            depth = depth.saturating_sub(1);
        }
        if depth == 0 {
            return k > 0 && k + 1 == toks.len();
        }
    }
    false
}

fn condition(toks: &[Tok], it: &str, depth: usize) -> Pred {
    if depth > MAX_DEPTH || toks.is_empty() {
        return Pred::Unknown;
    }
    // `return it.name != "x"`
    if let [first, rest @ ..] = toks
        && first.is_id("return")
    {
        return condition(rest, it, depth + 1);
    }
    let one_of = split_twice(toks, '|');
    if one_of.len() > 1 {
        let all = one_of.iter().map(|t| condition(t, it, depth + 1));
        return Pred::One(all.collect());
    }
    let all_of = split_twice(toks, '&');
    if all_of.len() > 1 {
        let all = all_of.iter().map(|t| condition(t, it, depth + 1));
        return Pred::All(all.collect());
    }
    let inner = |toks: &[Tok]| -> Option<Vec<Tok>> {
        is_group(toks).then(|| toks.get(1..toks.len() - 1).unwrap_or_default().to_vec())
    };
    if let Some(inner) = inner(toks) {
        return condition(&inner, it, depth + 1);
    }
    let not = |p: Pred| match p {
        Pred::Unknown => Pred::Unknown,
        p => Pred::Not(Box::new(p)),
    };
    // `!x.contains(it.name)`, `!(...)`: all that follows is one term.
    if let [bang, rest @ ..] = toks
        && bang.is_p('!')
        && (is_group(rest) || !rest.iter().any(|t| t.is_p('=') || t.is_id("in")))
    {
        return not(condition(rest, it, depth + 1));
    }
    let read = |t: &[Tok]| -> Option<bool> {
        // Whether it is the path; else it is the name.
        match t {
            [a, d, n] if a.is_id(it) && d.is_p('.') && n.is_id("name") => Some(false),
            [a, d, n] if a.is_id(it) && d.is_p('.') && n.is_id("path") => Some(true),
            _ => None,
        }
    };
    let text = |t: &Tok| match t.kind {
        Kind::Str => plain(t).map(Text::Is),
        Kind::Ident => Some(Text::Of(t.text.clone())),
        _ => None,
    };
    let list = |t: &[Tok]| -> Option<Result<Vec<Text>, String>> {
        let inner = match t {
            [one] if one.kind == Kind::Ident => return Some(Err(one.text.clone())),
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
        let of = split_commas(inner).into_iter().map(|e| match &e[..] {
            [one] => text(one),
            _ => None,
        });
        of.collect::<Option<Vec<Text>>>().map(Ok)
    };
    let within = |path: bool, of: Result<Vec<Text>, String>| match (path, of) {
        (false, of) => Pred::NameIn(of),
        (true, Ok(of)) => Pred::PathIn(of),
        (true, Err(_)) => Pred::Unknown,
    };
    match toks {
        // `it.name == "x"`, `it.name != "x"`
        [a, b, c, eq, last, v] if last.is_p('=') => {
            let Some(path) = read(&[a.clone(), b.clone(), c.clone()]) else {
                return Pred::Unknown;
            };
            let Some(v) = text(v) else {
                return Pred::Unknown;
            };
            let one = if path { Pred::Path(v) } else { Pred::Name(v) };
            match () {
                () if eq.is_p('=') => one,
                () if eq.is_p('!') => not(one),
                () => Pred::Unknown,
            }
        }
        // `it.name in s`, `it.name !in s`
        [a, b, c, rest @ ..] if rest.iter().take(2).any(|t| t.is_id("in")) => {
            let (negated, of) = match rest {
                [bang, kw, of @ ..] if bang.is_p('!') && kw.is_id("in") => (true, of),
                [_, of @ ..] => (false, of),
                [] => return Pred::Unknown,
            };
            match (read(&[a.clone(), b.clone(), c.clone()]), list(of)) {
                (Some(path), Some(of)) if negated => not(within(path, of)),
                (Some(path), Some(of)) => within(path, of),
                _ => Pred::Unknown,
            }
        }
        // `s.contains(it.name)`
        [of @ .., d, call, open, a, b, c, close]
            if d.is_p('.') && call.is_id("contains") && open.is_p('(') && close.is_p(')') =>
        {
            match (read(&[a.clone(), b.clone(), c.clone()]), list(of)) {
                (Some(path), Some(of)) => within(path, of),
                _ => Pred::Unknown,
            }
        }
        // `it.name.startsWith("x")`
        [a, b, c, d, call, open, v, close] if d.is_p('.') && open.is_p('(') && close.is_p(')') => {
            match (read(&[a.clone(), b.clone(), c.clone()]), plain(v)) {
                (Some(false), Some(v)) if call.is_id("startsWith") => Pred::NameStarts(v),
                (Some(false), Some(v)) if call.is_id("endsWith") => Pred::NameEnds(v),
                (Some(false), Some(v)) if call.is_id("equals") => Pred::Name(Text::Is(v)),
                (Some(true), Some(v)) if call.is_id("equals") => Pred::Path(Text::Is(v)),
                _ => Pred::Unknown,
            }
        }
        _ => Pred::Unknown,
    }
}
