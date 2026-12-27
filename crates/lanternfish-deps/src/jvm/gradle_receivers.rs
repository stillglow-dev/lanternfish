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
//! That is the only default. The project of the script itself is meant where
//! no block is around a name that could give it another meaning, and what each
//! block gives is said in [`Reader::given`] alone.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::gradle::{Kind, NO_MATCH, Tok, lex, logical_end, split_commas, stmt_start};
use super::gradle_forms::runs_once;
use super::gradle_guards::{Branches, Guard, Mark};
use super::gradle_scripts::{before_types, chain_start, is_kept};

/// Which projects of the build a statement is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Spread {
    pub over: Over,
    /// The projects, by their paths, that `allprojects` and `subprojects` are
    /// counted from: `project(":x").subprojects`. Empty: that of the script.
    pub from: Vec<String>,
    /// Counted from the root project, whichever script it is in.
    pub of_root: bool,
    /// What each of them has to meet.
    pub only: Vec<Rc<Pred>>,
    /// It may leave out others too.
    pub partly: bool,
    /// It may be for the project of the script instead.
    pub or_own: bool,
    /// The closure or the loop that is run for each of them, by where its block
    /// opens. What decides in it which of them come to a statement is looked
    /// for by this, whatever name the project has there.
    pub turn: Option<usize>,
    /// The loop over texts that the paths are made of, and the text of each.
    pub by: Option<(usize, Vec<String>)>,
    /// They are counted from the element of another loop.
    pub after: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Over {
    /// `allprojects`: the declaring project itself too.
    All,
    Subprojects,
    /// `childProjects`: those right below it.
    Children,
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
            from: Vec::new(),
            of_root: false,
            only: Vec::new(),
            partly: false,
            or_own: false,
            turn: None,
            by: None,
            after: false,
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
    NameHas(String),
    Not(Rc<Pred>),
    All(Rc<Vec<Pred>>),
    One(Vec<Pred>),
    /// It is looked first if a project is there: `if (findProject(":x"))`.
    IfThere,
    /// Which texts of a loop meet it, and of which that is not known. It is
    /// asked of no project.
    Among {
        yes: Vec<String>,
        open: Vec<String>,
        /// Something else is asked for too.
        asks: bool,
    },
    /// There is one of these projects.
    Any(Rc<Spread>),
    /// It has a plugin, an extension or a configuration of this name once its
    /// own script is read. That it has none is never known.
    Has(What, String),
    /// More than is read.
    Unknown,
}

impl Pred {
    /// Whether [`Pred::IfThere`] is one of what has to hold.
    pub(super) fn looks_first(&self) -> bool {
        match self {
            Pred::IfThere => true,
            Pred::All(all) => all.iter().any(Pred::looks_first),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum What {
    Plugin,
    Extension,
    Configuration,
}

/// A text, or the constant that has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Text {
    Is(String),
    Of(String),
}

/// Where a statement counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Place {
    /// `None`: the project of the script itself.
    pub spread: Option<Spread>,
    /// For the classpath of the build script.
    pub buildscript: bool,
}

impl Place {
    /// The project of the script itself. It has to be shown: where that is not
    /// known, it is [`Place::any`].
    pub(super) fn own() -> Place {
        Place {
            spread: None,
            buildscript: false,
        }
    }

    pub(super) fn any() -> Place {
        Place::of(Spread::any())
    }

    fn of(spread: Spread) -> Place {
        Place {
            spread: Some(spread),
            buildscript: false,
        }
    }

    /// The paths of the projects, where they are named and no more is said.
    fn paths(&self) -> Option<(&[String], bool)> {
        match self.spread.as_ref()? {
            Spread {
                over: Over::Only(paths),
                only,
                partly: false,
                or_own: false,
                of_root,
                by: None,
                ..
            } if only.is_empty() && !self.buildscript => Some((paths, *of_root)),
            _ => None,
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
    /// Those that are made after the rule, and none of the Java plugins.
    Later,
    /// Some that are not known.
    Some,
}

/// What a name or a chain stands for.
#[derive(Debug, Clone, Default)]
pub(super) enum Thing {
    /// One project, or each of several.
    Project(Place),
    /// `childProjects` of a project, which are those by their names.
    Children(Place),
    /// One of them with its name.
    Entry(Place),
    /// `plugins` and `pluginManager` of a project.
    Plugins(Place),
    /// `gradle`
    Build,
    /// `configurations`
    Configurations(Place),
    Configuration(Place, Which),
    Strategy(Place, Which),
    /// `dependencies`
    Dependencies(Place),
    Constraints(Place),
    /// Each of these texts, as in `["a", "b"].each { configurations[it] }`, and
    /// the loop that goes over them where it is one at a time.
    Texts(Vec<String>, Option<usize>),
    /// A configuration of its own, that no classpath has a part in.
    Apart,
    /// Something that is known to have no meaning for versions: a task, a
    /// source set, the settings of a plugin.
    Other,
    /// All else: what a closure or a function gets from a caller that is not
    /// known, what no script names, and what is not read.
    #[default]
    Unknown,
}

/// What names without a receiver are read from in a block.
#[derive(Debug, Clone)]
pub(super) enum Names {
    /// What they are around the block.
    Around,
    /// This, and for what it does not have, what is around.
    Of(Thing),
}

/// What a block hands its closure.
#[derive(Debug, Clone)]
struct Given {
    names: Names,
    /// What `it` or the first parameter is. `None`: it has none, and `it` is
    /// that of the block around.
    it: Option<Thing>,
    /// It surely runs, once for each of what it is run on.
    once: bool,
}

/// More than is read.
impl Default for Given {
    fn default() -> Given {
        Given {
            names: Names::Of(Thing::Unknown),
            it: Some(Thing::Unknown),
            once: false,
        }
    }
}

impl Given {
    /// It runs where `once` says so, and else may not.
    fn runs(self, once: bool) -> Given {
        Given { once, ..self }
    }
}

/// What a block means for what is in it.
#[derive(Debug, Clone)]
pub(super) struct Meaning {
    /// Where the block opens.
    pub open: usize,
    /// The name of what it is called on: `all` of `configurations.all {`.
    pub name: String,
    pub names: Names,
    /// What `it` is, where the closure has no parameters.
    pub it: Option<Thing>,
    /// The parameters of the closure or the function.
    pub named: Vec<(String, Thing)>,
    /// A closure or a function, and no block of a statement.
    pub closure: bool,
    /// The body of a function, or a closure that is only kept.
    pub function: bool,
    /// The body of a class.
    class: bool,
    /// It surely runs, once for each of what it is run on.
    pub once: bool,
    /// It is the closure of a rule, which is read as a whole, or in one.
    pub rule: bool,
    /// It is run for each of some projects or texts, and [`Spread::turn`] is
    /// where it opens.
    pub turn: bool,
    /// What it is run on has no name of its own, as a plugin.
    pub nameless: bool,
    /// What decides if it is run, where that is a condition.
    pub guard: Option<Guard>,
    /// What holds in it from one token to another.
    pub marks: Vec<Mark>,
    /// The name of the project that it is called on, where that is one:
    /// `p.dependencies {`.
    pub on: Option<String>,
}

/// Closures of rules.
const RULES: &[&str] = &[
    "eachDependency",
    "dependencySubstitution",
    "componentSelection",
    "capabilitiesResolution",
    "withCapability",
];

impl Meaning {
    /// A block of something that is not known, and may not be run.
    fn unread(at: usize) -> Meaning {
        Meaning {
            open: at,
            name: String::new(),
            names: Names::Of(Thing::Unknown),
            it: Some(Thing::Unknown),
            named: Vec::new(),
            closure: true,
            function: false,
            class: false,
            once: false,
            rule: false,
            turn: false,
            nameless: false,
            guard: None,
            marks: Vec::new(),
            on: None,
        }
    }

    fn receiver(&self) -> Option<&Thing> {
        match &self.names {
            Names::Around => None,
            Names::Of(thing) => Some(thing),
        }
    }
}

/// Most blocks in one another whose meaning is read.
const MAX_OPEN: usize = 256;

/// Longest chain that is read, in tokens, and how deep one goes into another.
const MAX_CHAIN: usize = 256;
const MAX_DEPTH: usize = 6;

/// Most projects that one block is kept for by their paths.
const MAX_PATHS: usize = 256;

/// Most configurations that one rule is kept for by their names.
const MAX_NAMES: usize = 8;

/// Calls that give back what they are called on, or all of it in a list.
const SAME: &[&str] = &[
    "apply",
    "also",
    "tap",
    "get",
    "toList",
    "toSet",
    "asList",
    "asSequence",
    "stream",
    "sort",
    "sorted",
    "sortedBy",
    "values",
    "iterator",
    "requireNotNull",
    "orEmpty",
];

/// Calls that hand a closure what they are called on, whose names count in it.
const DELEGATES: &[&str] = &["with", "tap", "identity", "run", "apply"];

/// Those that hand it over as `it` alone.
const HANDS: &[&str] = &["also", "let", "takeIf", "takeUnless"];

/// Those that end before the last element.
const ENDS: &[&str] = &[
    "any",
    "every",
    "none",
    "all",
    "find",
    "first",
    "firstOrNull",
    "last",
    "takeWhile",
];

/// Blocks whose receiver has no name, so that `name` is that of the project.
const NAMELESS: &[&str] = &[
    "ext",
    "java",
    "publishing",
    "repositories",
    "sourceSets",
    "tasks",
];

/// Calls of a list or a map that hand a closure each element as `it` alone.
pub(super) const EACH: &[&str] = &[
    "each",
    "forEach",
    "onEach",
    "eachWithIndex",
    "forEachIndexed",
    "every",
    "any",
    "none",
    "find",
    "first",
    "firstOrNull",
    "last",
    "single",
    "count",
    "collect",
    "collectMany",
    "collectEntries",
    "map",
    "mapNotNull",
    "flatMap",
    "filterNot",
    "sort",
    "sortBy",
    "sortedBy",
    "associate",
    "associateBy",
    "associateWith",
    "groupBy",
    "partition",
];

/// Calls of a container of Gradle's that reach every element there is or will
/// be, and whose closure is run on it.
const EACH_EVER: &[&str] = &["all", "configureEach", "withType"];

/// That of one that reaches only what comes later.
const EACH_LATER: &str = "whenObjectAdded";

/// Calls that leave some elements out by a closure.
pub(super) const FILTERS: &[&str] = &["filter", "findAll", "matching", "grep"];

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
    "beforeLocking",
    "whenObjectRemoved",
    "addRule",
    "sortedWith",
    "toSorted",
    "reversed",
];

/// Whether `name` in `configurations` is a call or the like, and names no
/// configuration.
pub(super) fn is_of_the_container(name: &str) -> bool {
    let of_the_container = [SAME, DELEGATES, HANDS, EACH, EACH_EVER, FILTERS, BY_NAME];
    of_the_container.iter().any(|names| names.contains(&name))
        || OF_THE_CONTAINER.contains(&name)
        || name == EACH_LATER
        || name.ends_with("Evaluate")
}

/// Blocks of the build itself, which run before or after its projects.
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

/// Names of a project, of Gradle and of its common plugins that stand for
/// something without a meaning for versions. What is in their blocks is said
/// around them.
const NO_MEANING: &[&str] = &[
    // Of a project and of the build.
    "tasks",
    "task",
    "taskGraph",
    "startParameter",
    "sourceSets",
    "ext",
    "extra",
    "extensions",
    "convention",
    "logger",
    "logging",
    "file",
    "files",
    "fileTree",
    "zipTree",
    "tarTree",
    "layout",
    "providers",
    "objects",
    "repositories",
    "components",
    "modules",
    "artifacts",
    "artifactTypes",
    "attributesSchema",
    "normalization",
    "dependencyLocking",
    "defaultTasks",
    "version",
    "group",
    "name",
    "path",
    "description",
    "status",
    "projectDir",
    "rootDir",
    "buildDir",
    "copy",
    "copySpec",
    "sync",
    "delete",
    "exec",
    "javaexec",
    "ant",
    "uri",
    "publishing",
    "publications",
    "signing",
    "java",
    "javaPlatform",
    "javaToolchains",
    "toolchain",
    "kotlin",
    "groovy",
    "scala",
    "android",
    "androidComponents",
    "application",
    "base",
    "reporting",
    "testing",
    "idea",
    "eclipse",
    "checkstyle",
    "pmd",
    "codenarc",
    "jacoco",
    "gradlePlugin",
    "pluginBundle",
    "pluginManagement",
    "dependencyResolutionManagement",
    "dependencyManagement",
    "buildCache",
    "spotless",
    "detekt",
    "ktlint",
    "shadowJar",
    "bintray",
    "nexusPublishing",
    "mavenPublishing",
    "license",
    "node",
    "jmh",
    "protobuf",
    "osgi",
    "dokka",
    "jib",
    "docker",
    "ksp",
    "kapt",
    "compose",
    "minecraft",
    "loom",
    "micronaut",
    "sonar",
    "sonarqube",
    "rat",
    "spotbugs",
    "modernizer",
    "versionCatalogs",
    "develocity",
    "gradleEnterprise",
    "buildScan",
    "cyclonedxBom",
    // Tasks that a plugin makes.
    "jar",
    "test",
    "check",
    "build",
    "clean",
    "assemble",
    "classes",
    "javadoc",
    "compileJava",
    "compileTestJava",
    "compileKotlin",
    "compileTestKotlin",
    "compileGroovy",
    "compileScala",
    "processResources",
    "wrapper",
    "bootJar",
    "bootRun",
    "uploadArchives",
    "distributions",
    "doFirst",
    "doLast",
    // Of a configuration and of a dependency.
    "incoming",
    "outgoing",
    "attributes",
    "exclude",
    "extendsFrom",
    "hierarchy",
    "allDependencies",
    "withDependencies",
    "defaultDependencies",
    "transitive",
    "details",
    "allVariants",
    "withVariant",
    "variant",
    "withCapabilities",
];

/// Calls whose closure is run as it stands, with the names around it.
const AS_IT_STANDS: &[&str] = &[
    "lazy",
    "provider",
    "repeat",
    "runCatching",
    "println",
    "print",
];

/// Statements with a block that is no closure: `it` stays what it is.
const NO_CLOSURE: &[&str] = &[
    "if",
    "else",
    "for",
    "while",
    "do",
    "when",
    "switch",
    "try",
    "catch",
    "finally",
    "synchronized",
];

/// Core plugins that make the configurations of a Java project.
const OF_JAVA: &[&str] = &[
    "java",
    "java-library",
    "application",
    "war",
    "groovy",
    "scala",
    "java-gradle-plugin",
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
    pub toks: &'t [Tok],
    pub m: &'t [usize],
    pub kotlin: bool,
    /// The same of `ext.x = ...` and of what is set in `ext { ... }`.
    extra: HashMap<&'t str, Option<(usize, usize)>>,
    /// Variables with one value: where that starts, and where it ends.
    named: HashMap<&'t str, Option<(usize, usize)>>,
    /// Where the script first declares each, with any value or none, by the
    /// block that it is in: `def x`.
    declared: HashMap<&'t str, HashMap<Option<usize>, usize>>,
    /// Those that something is added to.
    longer: HashSet<&'t str>,
    /// The functions of the script, and the closures that are kept in it.
    pub kept: HashSet<&'t str>,
    /// Functions that it imports. What they do is not known.
    brought: HashSet<&'t str>,
    /// How often each name of one stands anywhere but in a call of it.
    handed: HashMap<&'t str, usize>,
    /// The first plugin that a block applies which makes the configurations of
    /// a Java project, by where the block opens.
    of_java: HashMap<Option<usize>, usize>,
    /// The bodies of `fun Project.pin() = ...`, and what is `this` in them.
    bodies: Vec<Body>,
    /// The token that is read.
    pub at: Cell<usize>,
    /// The open blocks, outermost first.
    pub open: Vec<Meaning>,
    /// What holds in the script itself from one token to another.
    pub marks: Vec<Mark>,
    /// The conditions of what is to come.
    pub branches: Branches,
    /// How many of them count, while the value of a variable is read.
    within: Cell<Option<usize>>,
    /// Conditions are read too.
    pub(super) decides: bool,
    /// Where more is said than is followed, by the first line.
    pub(super) capped: Cell<Option<u32>>,
    /// Functions and values of the script that are run on a project:
    /// `fun Project.f()`.
    of_projects: HashSet<&'t str>,
    /// What the variables stand for that were read.
    values: RefCell<HashMap<String, Thing>>,
}

/// The body of a function that extends a type and is no block.
struct Body {
    from: usize,
    to: usize,
    this: Thing,
    /// Which one is around it.
    outer: Option<usize>,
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
        let mut extra: HashMap<&str, Option<(usize, usize)>> = HashMap::new();
        let mut declared: HashMap<&str, HashMap<Option<usize>, usize>> = HashMap::new();
        // The open brackets, blocks among them.
        let mut open: Vec<usize> = Vec::new();
        let (kept, handed) = kept(toks, m);
        for (i, t) in toks.iter().enumerate() {
            let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
            let before = i.checked_sub(1).and_then(|k| toks.get(k));
            if t.is_p('{') || t.is_p('(') {
                open.push(i);
            } else if (t.is_p('}') || t.is_p(')')) && m.get(i).is_some_and(|o| *o != NO_MATCH) {
                open.pop();
            }
            if let Some((name, from)) = extra_at(toks, m, i, open.last().copied()) {
                let near = toks.get(..from + MAX_CHAIN + 2).unwrap_or(toks);
                let value = (from, logical_end(near, m, from, false));
                extra
                    .entry(name)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(value));
            }
            if t.kind != Kind::Ident || before.is_some_and(|p| p.is_p('.')) {
                continue;
            }
            // One in brackets is a parameter, which only its function has: no
            // block is open that starts there.
            let block = open.last().copied();
            let mut declare = |name: &'t str| {
                declared.entry(name).or_default().entry(block).or_insert(i);
            };
            const DECLARES: &[&str] = &["val", "var", "def", "final"];
            if DECLARES.contains(&t.text.as_str()) && is(i + 1, '(') {
                // `def (a, b) = ...`
                let end = m.get(i + 1).copied().filter(|c| *c != NO_MATCH);
                let of = toks.get(i + 2..end.unwrap_or(i + 2)).unwrap_or_default();
                let names = of.iter().filter(|t| t.kind == Kind::Ident);
                names.for_each(|t| declare(&t.text));
            } else if let Some(p) = before.filter(|p| p.kind == Kind::Ident && p.line == t.line) {
                let typed = p.text.starts_with(char::is_uppercase)
                    || ["boolean", "int", "long"].contains(&p.text.as_str());
                if DECLARES.contains(&p.text.as_str()) || (!kotlin && typed && !is(i + 1, '-')) {
                    declare(&t.text);
                }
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
        with_others(toks, &named, &mut longer);
        Reader {
            toks,
            m,
            kotlin,
            extra,
            named,
            declared,
            longer,
            kept,
            brought: (0..toks.len()).filter_map(|i| imported(toks, i)).collect(),
            handed,
            of_java: of_java(toks, m),
            bodies: if kotlin { bodies(toks, m) } else { Vec::new() },
            at: Cell::new(0),
            open: Vec::new(),
            marks: Vec::new(),
            branches: Branches::default(),
            within: Cell::new(None),
            decides: false,
            capped: Cell::new(None),
            of_projects: if kotlin {
                of_projects(toks)
            } else {
                HashSet::new()
            },
            values: RefCell::default(),
        }
    }

    /// Where the value of a variable is, and `Some(None)` where it has several.
    /// In the value of another one it is not looked up.
    fn value_of(&self, name: &str) -> Option<&Option<(usize, usize)>> {
        self.named.get(name).filter(|_| self.within.get().is_none())
    }

    /// The same of `ext`.
    fn extra_of(&self, name: &str) -> Option<&Option<(usize, usize)>> {
        self.extra.get(name).filter(|_| self.within.get().is_none())
    }

    fn blocks(&self) -> &[Meaning] {
        let all = self.within.get().unwrap_or(self.open.len());
        self.open.get(..all).unwrap_or(&self.open)
    }

    /// All that gives names a meaning at the token that is read, the innermost
    /// first.
    pub(super) fn meanings(&self) -> impl Iterator<Item = &Meaning> {
        self.blocks().iter().rev()
    }

    pub(super) fn tok(&self, k: usize) -> Option<&'t Tok> {
        self.toks.get(k)
    }

    pub(super) fn is(&self, k: usize, c: char) -> bool {
        self.tok(k).is_some_and(|t| t.is_p(c))
    }

    /// The bracket that closes the one that opens at `k`.
    pub(super) fn close(&self, k: usize) -> Option<usize> {
        self.m.get(k).copied().filter(|c| *c != NO_MATCH && *c > k)
    }

    // ------------------------------------------------------------ blocks

    /// Read what the block that opens at `i` means, whose innermost open
    /// bracket before it is at `bracket`.
    pub(super) fn enter(&mut self, i: usize, bracket: Option<usize>) {
        self.at.set(i);
        if self.open.len() >= MAX_OPEN {
            // It is one of something that is not known.
            self.cap(i);
            self.open.push(Meaning::unread(i));
            return;
        }
        let guard = if self.decides { self.guard_at(i) } else { None };
        let mut found = self.meaning(i, bracket);
        found.guard = guard;
        let given = found.it.clone().unwrap_or_default();
        let (mut names, taken_apart) = self.parameters(i);
        if let Some(head) = self.lambda(i) {
            let parts = split_commas(self.toks.get(head..i.saturating_sub(2)).unwrap_or_default());
            let of = |part: &Vec<Tok>| {
                let mut names = part.iter().filter(|t| t.kind == Kind::Ident);
                names.next_back().map(|t| t.text.clone())
            };
            names = parts
                .iter()
                .flat_map(|p| split_commas(unwrapped(p)))
                .filter_map(|p| of(&p))
                .collect();
        }
        if !names.is_empty() {
            found.it = None;
            let things = match given {
                // `{ name, p ->` and `{ (name, p) ->`
                Thing::Entry(place) if names.len() == 2 => {
                    vec![Thing::Other, children(&place)]
                }
                _ if taken_apart || found.name.starts_with("fold") || found.name == "inject" => {
                    Vec::new()
                }
                // The index comes first.
                given if found.name.ends_with("Indexed") => vec![Thing::Other, given],
                // The first is the element, and another its index or the like.
                given => vec![given],
            };
            let things = things.into_iter().chain(std::iter::repeat(Thing::Unknown));
            found.named.extend(names.into_iter().zip(things));
        }
        let things = found.named.iter_mut().map(|(_, thing)| thing);
        let names = match &mut found.names {
            Names::Of(thing) => Some(thing),
            Names::Around => None,
        };
        for thing in things.chain(&mut found.it).chain(names) {
            match thing {
                Thing::Texts(_, turn @ None) => (*turn, found.turn) = (Some(i), true),
                thing => {
                    let spread = place_in(thing).and_then(|place| place.spread.as_mut());
                    if let Some(spread) = spread.filter(|spread| spread.turn.is_none()) {
                        (spread.turn, found.turn) = (Some(i), true);
                    }
                }
            }
        }
        // These end with the first element that something holds of, and it goes
        // by the order of them which ones it comes to.
        // `all {` of a container of Gradle's is run on each of them.
        let ends = ENDS.contains(&found.name.as_str())
            && (found.name != "all" || matches!(found.names, Names::Around));
        if found.turn && (ends || (found.name == "for" && self.ends_early(i))) {
            found.guard = Some(Guard::open(i, self.by_order(&found)));
        }
        self.open.push(found);
    }

    /// The names of `{ a, b ->`, `{ Configuration c ->`, `{ c: Project ->`, and
    /// whether they are parts of one, as in `{ (a, b) ->`.
    fn parameters(&self, open: usize) -> (Vec<String>, bool) {
        let mut parts: Vec<Vec<&Tok>> = vec![Vec::new()];
        let mut taken_apart = false;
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
                return (parts.iter().filter_map(name).collect(), taken_apart);
            }
            if t.is_p(',') {
                parts.push(Vec::new());
            } else if t.kind == Kind::Ident || [':', '<', '>', '?', '.'].iter().any(|c| t.is_p(*c))
            {
                if let Some(last) = parts.last_mut() {
                    last.push(t);
                }
            } else if self.kotlin && (t.is_p('(') || t.is_p(')')) {
                taken_apart = true;
            } else {
                break;
            }
        }
        (Vec::new(), false)
    }

    /// Where the parameters start of a closure of Java's form, whose block is at
    /// `i`: `(Configuration c) -> {`, `c -> {`.
    fn lambda(&self, i: usize) -> Option<usize> {
        let arrow = i
            .checked_sub(1)
            .filter(|k| !self.kotlin && is_arrow(self.toks, *k))?;
        let last = arrow.checked_sub(2)?;
        if self.is(last, ')') {
            return self.m.get(last).copied().filter(|o| *o < last);
        }
        self.tok(last)
            .filter(|t| t.kind == Kind::Ident)
            .map(|_| last)
    }

    /// The name of what the block at `i` is a closure of, and its arguments.
    fn callee(&self, i: usize, bracket: Option<usize>) -> Option<(usize, Option<(usize, usize)>)> {
        let last = i.checked_sub(1)?;
        // `all((Configuration c) -> { ... })`, and with no brackets around it.
        if let Some(head) = self.lambda(i) {
            let of_a_call = head.checked_sub(1).filter(|k| self.is(*k, '('));
            let name = of_a_call.unwrap_or(head).checked_sub(1)?;
            return self.tok(name).filter(|t| is_word(t)).map(|_| (name, None));
        }
        // `all({ ... })`: a closure among the arguments.
        let inner = bracket.filter(|b| self.is(*b, '(') && (self.is(last, ',') || last == *b));
        let (name, args) = match inner {
            Some(b) => {
                let args = (last > b).then_some((b + 1, last));
                (b.checked_sub(1)?, args)
            }
            None if self.is(last, ')') => {
                let start = self.m.get(last).copied().filter(|o| *o < last)?;
                let name = start.checked_sub(1)?;
                // `(x) {` on a line of its own calls nothing before it.
                let line = |k: usize| self.tok(k).map(|t| t.line);
                if line(start) != line(name) {
                    return None;
                }
                (name, Some((start + 1, last)))
            }
            None => (last, None),
        };
        // `withType<Configuration> {`
        let name = if self.is(name, '>') {
            before_types(self.toks, name)?
        } else {
            name
        };
        self.tok(name).filter(|t| is_word(t))?;
        Some((name, args))
    }

    fn meaning(&self, i: usize, bracket: Option<usize>) -> Meaning {
        let mut out = Meaning {
            open: i,
            name: String::new(),
            names: Names::Of(Thing::Unknown),
            it: None,
            named: Vec::new(),
            closure: true,
            function: false,
            class: self.is_class(i),
            // One alone, as that of a declaration.
            once: i == 0,
            rule: self.blocks().last().is_some_and(|b| b.rule),
            turn: false,
            nameless: false,
            guard: None,
            marks: Vec::new(),
            on: None,
        };
        if out.rule {
            (out.names, out.it) = (Names::Of(Thing::Other), Some(Thing::Other));
            return out;
        }
        let set = |given: Given, out: &mut Meaning| {
            (out.names, out.it) = (given.names, given.it);
            out.once |= given.once && !out.class;
        };
        let last = i.saturating_sub(1);
        if is_arrow(self.toks, last) && self.blocks().last().is_some_and(|b| b.name == "when") {
            (out.names, out.closure) = (Names::Around, false);
            return out;
        }
        // The function that has the block for its body.
        if i > 0 && is_kept(self.toks, self.m, i) {
            self.of_a_function(last, &mut out);
            out.function = true;
            return out;
        }
        let Some((name, args)) = self.callee(i, bracket) else {
            set(Given::default(), &mut out);
            return out;
        };
        let text = self.tok(name).map_or("", |t| t.text.as_str());
        out.name = text.to_string();
        let (start, _) = chain_start(self.toks, self.m, name);
        let of_the_block = |t: &&Tok| t.is_id("project") || t.is_id("this");
        if start < name
            && !(name == start + 2 && self.tok(start).as_ref().is_some_and(of_the_block))
        {
            let one = self.tok(start).filter(|_| name == start + 2);
            out.on = Some(one.map_or_else(String::new, |t| t.text.clone()));
        }
        if NO_CLOSURE.contains(&text) && start == name {
            // `for (p in subprojects) {`
            if let Some((a, b)) = args.filter(|_| text == "for") {
                out.named = self.of_a_loop(a, b);
            }
            (out.names, out.closure) = (Names::Around, false);
            out.once = ["try", "finally", "synchronized"].contains(&text);
            return out;
        }
        set(self.given(start, name, args, i), &mut out);
        if matches!(out.names, Names::Of(Thing::Other)) {
            let on = (start < name).then(|| self.read(start, self.end_of_receiver(name), 0));
            // `withPlugin` hands on a description, which has a name.
            out.nameless = match on {
                // `p.apply {` is for plugins.
                Some(Thing::Project(_)) => text == "apply",
                Some(on) => matches!(on, Thing::Plugins(_)) && text != "withPlugin",
                None => NAMELESS.contains(&text),
            };
        }
        out.rule = RULES.contains(&text);
        out
    }

    /// What a closure is given by the call of the name at `name`, whose chain
    /// starts at `start`, with the arguments `args`. Each block that has a
    /// receiver gets it here, and one that is not known the default.
    fn given(&self, start: usize, name: usize, args: Option<(usize, usize)>, open: usize) -> Given {
        let text = self.tok(name).map_or("", |t| t.text.as_str());
        let kotlin = self.kotlin;
        // Run on it, with its names. In Groovy it is `it` too.
        let on_it = |t: Thing| Given {
            it: (!kotlin).then(|| t.clone()),
            names: Names::Of(t),
            once: true,
        };
        // Called with it alone.
        let with_it = |t: Thing| Given {
            names: Names::Around,
            it: Some(t),
            once: true,
        };
        let within = self.typed_receiver();
        // `subprojects({ ... } as Action<Project>)`
        let after = self.close(open).and_then(|end| self.tok(end + 1));
        if after.is_some_and(|t| t.is_id("as")) {
            return Given::default();
        }
        let bare = start == name;
        let on = if !bare {
            Some(self.read(start, self.end_of_receiver(name), 0))
                .map(|on| self.starred(on, self.end_of_receiver(name)))
        } else if self.kept.contains(text) || self.is_shadowed(text) {
            return Given::default();
        } else {
            let has_calls = |t: &&Thing| {
                let of = matches!(
                    t,
                    Thing::Configurations(_) | Thing::Configuration(..) | Thing::Strategy(..)
                );
                of && !of_the_project(text)
            };
            within.filter(has_calls).cloned()
        };
        // `configurations { java {`: a configuration, or what the project has.
        if bare
            && matches!(on, Some(Thing::Configurations(_)))
            && NO_MEANING.contains(&text)
            && !is_of_the_container(text)
        {
            return Given::default();
        }
        let whose = || match &on {
            None => Some(self.place()),
            Some(on) => place_of(on),
        };
        let of_a_project = matches!(
            on,
            None | Some(Thing::Project(_) | Thing::Build | Thing::Unknown)
        );
        // The call that the closure's one is made on or in.
        let around = if bare {
            self.blocks().last().map_or("", |b| b.name.as_str())
        } else {
            self.name_before(name)
        };
        let known = runs_once(text, around, is_of_the_container);
        // A task can have a `resolutionStrategy` of its own, as that of the
        // plugin which looks for updates.
        let of_a_task = !bare && self.tok(start).is_some_and(|t| t.is_id("tasks"));
        let updates = bare && on.is_none() && text == "dependencyUpdates";
        if (of_a_task && !self.is_declared("tasks")) || updates {
            let names = [EACH, FILTERS, HANDS].iter().any(|all| all.contains(&text));
            let of = Thing::Apart;
            return if names { with_it(of) } else { on_it(of) }.runs(false);
        }
        match text {
            "configure" if args.is_some() && of_a_project => {
                let of = args.map_or(Thing::Unknown, |(a, b)| self.read(a, b, 0));
                let read = !matches!(of, Thing::Unknown);
                on_it(match of {
                    Thing::Configurations(p) => Thing::Configuration(p, Which::Some),
                    t => t,
                })
                .runs(read)
            }
            // `configure<JavaPluginExtension> {`
            "configure" if on.is_none() || self.is(name + 1, '<') => on_it(Thing::Other),
            // `configurations.named("x").configure {`
            "configure" if args.is_none() => on_it(on.unwrap_or_default()),
            // `project(":x", { ... })` too.
            "project" if args.is_some() && of_a_project => {
                let of = on.unwrap_or_else(|| Thing::Project(self.place()));
                on_it(self.step(Some(&of), text, args, None))
            }
            "buildscript" if of_a_project => {
                let of = whose().map(|p| Place {
                    buildscript: true,
                    ..p
                });
                on_it(of.map_or(Thing::Unknown, Thing::Project))
            }
            "dependencies" => match &on {
                Some(Thing::Configuration(..) | Thing::Configurations(_)) => on_it(Thing::Other),
                // Of a source set or the like: of the project around it.
                Some(Thing::Unknown) if self.is_within_other() && self.is_new(start) => {
                    on_it(Thing::Dependencies(self.place()))
                }
                Some(Thing::Other) => on_it(Thing::Dependencies(self.place())),
                _ => on_it(whose().map_or(Thing::Unknown, Thing::Dependencies)),
            },
            "constraints" => match on.as_ref().or(within) {
                Some(Thing::Dependencies(p)) => on_it(Thing::Constraints(p.clone())),
                Some(Thing::Unknown) => Given::default(),
                _ => on_it(Thing::Other),
            },
            "afterEvaluate" | "beforeEvaluate" => {
                let of = on.unwrap_or_else(|| Thing::Project(self.place()));
                if kotlin { on_it(of) } else { with_it(of) }.runs(text == "afterEvaluate")
            }
            // Those of `gradle.lifecycle` are run on it.
            "beforeProject" | "afterProject" => {
                let of = Thing::Project(Place::any());
                let on = kotlin || self.name_before(name) != "gradle";
                if on { on_it(of) } else { with_it(of) }.runs(false)
            }
            hook if OF_THE_BUILD.contains(&hook) => if kotlin {
                on_it(Thing::Build)
            } else {
                with_it(Thing::Build)
            }
            .runs(hook == "projectsEvaluated"),
            // In a declaration, or in the block of something that has no meaning
            // here, whatever is called is of that.
            _ if bare
                && on.is_none()
                && self.is_within_other()
                && !of_the_project(text)
                && !text.starts_with(char::is_uppercase) =>
            {
                on_it(Thing::Other).runs(known)
            }
            rule if RULES.contains(&rule) => on_it(Thing::Other),
            // `with(configurations.a) {`
            "with" if bare && args.is_some() => {
                on_it(args.map_or(Thing::Unknown, |(a, b)| self.read(a, b, 0)))
            }
            // It takes no closure for the project.
            "apply" if matches!(on, None | Some(Thing::Project(_))) => on_it(Thing::Other),
            // The names in it are those of the project or what is around it.
            "run" | "apply" | "with" if on.is_none() => with_it(Thing::Unknown),
            // `find { ... }.with {`: where it finds none, the names in it are
            // those around it.
            call if DELEGATES.contains(&call) && self.may_be_none(start, name) => Given::default(),
            call if DELEGATES.contains(&call) => match on {
                Some(of) => on_it(of),
                None => Given::default(),
            },
            call if HANDS.contains(&call) => {
                with_it(on.unwrap_or_default()).runs(["also", "let"].contains(&call))
            }
            call if AS_IT_STANDS.contains(&call) && on.is_none() => {
                with_it(Thing::Other).runs(false)
            }
            // Of the plugins, the tasks and the like.
            call if matches!(on, Some(Thing::Other))
                && (EACH.contains(&call) || FILTERS.contains(&call)) =>
            {
                with_it(Thing::Other).runs(known)
            }
            _ if matches!(on, Some(Thing::Other)) => on_it(Thing::Other).runs(known),
            _ if matches!(on, Some(Thing::Plugins(_))) => on_it(Thing::Other).runs(false),
            call if EACH.contains(&call) || FILTERS.contains(&call) => {
                with_it(on.map_or(Thing::Unknown, |of| self.element(of, call, args))).runs(false)
            }
            // `all {` of a list asks something of each element.
            "all" if matches!(on, Some(Thing::Project(_) | Thing::Texts(..))) => {
                with_it(on.unwrap_or_default()).runs(false)
            }
            call if EACH_EVER.contains(&call) || call == EACH_LATER => match on {
                Some(of) => {
                    // What is added later may be nothing.
                    let each = matches!(of, Thing::Configurations(_)) && call != EACH_LATER;
                    on_it(self.element(of, call, self.types_or(name, args))).runs(each)
                }
                None => Given::default(),
            },
            // A type: `Action<Project> {`.
            _ if text.starts_with(char::is_uppercase) => Given::default(),
            _ => match self.read(start, open, 0) {
                // `task pin {`, `task pin(type: Copy) {`
                Thing::Unknown if bare && self.is_after(name, "task") => on_it(Thing::Other),
                Thing::Build | Thing::Texts(..) => on_it(Thing::Other).runs(false),
                Thing::Children(_) | Thing::Entry(_) | Thing::Unknown => Given::default(),
                Thing::Other => on_it(Thing::Other).runs(known),
                of => on_it(of),
            },
        }
    }

    /// Whether the chain from `start` to `name` looks for something that may not
    /// be there.
    fn may_be_none(&self, start: usize, name: usize) -> bool {
        let chain = self.toks.get(start..name).unwrap_or_default();
        let finds = |t: &Tok| t.text.starts_with("find") && !t.text.starts_with("findAll");
        !self.kotlin && chain.iter().any(|t| t.kind == Kind::Ident && finds(t))
    }

    /// The name of the call before the one at `name`: `a` of `a.b {` and of
    /// `a(x).b {`.
    fn name_before(&self, name: usize) -> &'t str {
        let mut k = self.end_of_receiver(name).checked_sub(1);
        while let Some(end) = k.filter(|k| self.is(*k, ')') || self.is(*k, '}')) {
            k = (self.m.get(end).copied())
                .filter(|o| *o < end)
                .and_then(|o| o.checked_sub(1));
        }
        k.and_then(|k| self.tok(k)).map_or("", |t| t.text.as_str())
    }

    /// Whether the script gives a name of the project a meaning of its own:
    /// `def rootProject = ...`.
    fn is_shadowed(&self, name: &str) -> bool {
        OF_A_PROJECT.contains(&name) && self.is_variable(name)
    }

    /// Whether a variable of the script is meant by `name` at the token that is
    /// read: one that is declared before it, in a block around it.
    fn is_variable(&self, name: &str) -> bool {
        let Some(all) = self.declared.get(name) else {
            return false;
        };
        let seen = |block| all.get(&block).is_some_and(|at| *at < self.at.get());
        seen(None) || self.open.iter().any(|b| seen(Some(b.open)))
    }

    /// Where a variable of the script is declared, where that is in a block that
    /// opens at `from` or behind it and is around the token that is read.
    pub(super) fn declared_after(&self, name: &str, from: usize) -> Option<usize> {
        let all = self.declared.get(name)?;
        let blocks = self
            .open
            .iter()
            .filter(|b| b.open >= from)
            .map(|b| Some(b.open));
        let script = (from == 0).then_some(None);
        let mut found = blocks.chain(script).filter_map(|block| all.get(&block));
        found.find(|at| **at < self.at.get()).copied()
    }

    /// Where the only value of a variable is.
    pub(super) fn one_value(&self, name: &str) -> Option<(usize, usize)> {
        let value = self.named.get(name).copied().flatten();
        value.filter(|_| !self.longer.contains(name))
    }

    /// Whether the script itself declares `name`, as a variable, a function or
    /// a parameter of a block that is open.
    pub(super) fn is_declared(&self, name: &str) -> bool {
        let parameter = |b: &Meaning| b.named.iter().any(|(n, _)| n == name);
        self.is_variable(name) || self.is_own(name) || self.open.iter().any(parameter)
    }

    /// Whether a function that the script has or imports is called `name`.
    pub(super) fn is_own(&self, name: &str) -> bool {
        self.kept.contains(name) || self.brought.contains(name)
    }

    /// The projects that a condition asks something which can be another thing
    /// for each of them.
    pub(super) fn asks_of(&self, toks: &[Tok], own: Option<&Place>) -> Vec<Place> {
        const ASKS: &[&str] = &[
            "name",
            "path",
            "file",
            "projectDir",
            "buildFile",
            "plugins",
            "pluginManager",
            "parent",
            "childProjects",
            "subprojects",
            "sourceSets",
            "tasks",
            "components",
            "group",
            "depth",
            "description",
            "displayName",
            "layout",
            "buildDir",
            "extensions",
            "configurations",
            "allprojects",
            "getName",
            "getPath",
            "getProjectDir",
            "toString",
        ];
        // What is the same for each project, or as good as that.
        const SHARED: &[&str] = &[
            "hasProperty",
            "findProperty",
            "property",
            "rootProject",
            "rootDir",
            "gradle",
            "logger",
            "providers",
            "version",
        ];
        let mut out: Vec<Place> = Vec::new();
        let all = with_templates(toks, self.kotlin);
        let toks = all.as_deref().unwrap_or(toks);
        for (k, t) in toks.iter().enumerate() {
            let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
            let asks = |k: usize| {
                (toks.get(k)).is_some_and(|t| t.kind == Kind::Ident && ASKS.contains(&&*t.text))
            };
            if t.kind != Kind::Ident || (k > 0 && is(k - 1, '.')) {
                continue;
            }
            let shared = |k: usize| {
                (toks.get(k)).is_some_and(|t| t.kind == Kind::Ident && SHARED.contains(&&*t.text))
            };
            // `it.x`, and `it?.x`.
            let next = k + 1 + usize::from(is(k + 1, '?'));
            let named = || match ["project", "this"].contains(&t.text.as_str()) {
                true => own.cloned(),
                false => self.project_named(&t.text),
            };
            let one = if is(next, '.') && !shared(next + 1) && self.is_one(&t.text, own) {
                named()
            } else if (asks(k) && !self.is_declared(&t.text))
                || self.of_projects.contains(t.text.as_str())
            {
                own.cloned()
            } else if !is(k + 1, '.')
                && !is(k + 1, '(')
                && !is_if_there(toks, k)
                && self.is_one(&t.text, own)
            {
                // It is compared, or handed on.
                named()
            } else {
                None
            };
            out.extend(one.filter(|place| !place.spread.as_ref().is_some_and(Spread::is_root)));
        }
        out
    }

    /// The project that a name of the script stands for.
    pub(super) fn project_named(&self, name: &str) -> Option<Place> {
        let part = Part {
            name,
            args: None,
            closure: None,
        };
        match self.base(&part, 0) {
            Thing::Project(place) => Some(place),
            _ => None,
        }
    }

    /// What a name stands for at the token that is read, whatever it is.
    pub(super) fn thing_named(&self, name: &str) -> Option<Thing> {
        let known = |b: &Meaning| {
            b.named.iter().any(|(n, _)| n == name) || (name == "it" && b.it.is_some())
        };
        if !self.meanings().any(known) && !self.is_variable(name) {
            return None;
        }
        let part = Part {
            name,
            args: None,
            closure: None,
        };
        Some(self.base(&part, 1))
    }

    /// Whether a closure or a function around has a parameter of this name.
    pub(super) fn is_a_parameter(&self, name: &str) -> bool {
        let named = |b: &Meaning| b.named.iter().any(|(n, _)| n == name);
        name == "it" || self.meanings().any(named)
    }

    /// Where the only value of `ext.name` is.
    pub(super) fn one_extra(&self, name: &str) -> Option<(usize, usize)> {
        let value = self.extra.get(name).copied().flatten();
        value.filter(|_| !self.longer.contains(name) && !self.named.contains_key(name))
    }

    /// The project that a condition asks for its name or path, and what it has
    /// to meet. `None`: that is not read.
    pub(super) fn asked(&self, toks: &[Tok], own: Option<&Place>) -> Option<(Place, Pred)> {
        if toks.len() > MAX_CHAIN || self.has_own_calls(toks) {
            return None;
        }
        let by_path = self.by_paths(toks, own);
        let toks = by_path.as_deref().unwrap_or(toks);
        let mut whose: Option<Place> = None;
        let mut plain: Vec<Tok> = Vec::new();
        // What it is asked to have, which stands for a name of its own.
        let mut all: Vec<Pred> = Vec::new();
        let mut k = 0;
        while let Some(t) = toks.get(k) {
            let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
            let member = |k: usize| {
                toks.get(k)
                    .is_some_and(|t| t.is_id("name") || t.is_id("path"))
            };
            let first = t.kind == Kind::Ident && !(k > 0 && is(k - 1, '.'));
            if let Some((end, place, has)) = Some(k)
                .filter(|_| first)
                .and_then(|k| self.asked_to_have(toks, k, own))
            {
                match &whose {
                    Some(known) if *known != place => return None,
                    _ => whose = Some(place),
                }
                let sign = |c: &str| Tok {
                    kind: Kind::Punct,
                    text: c.to_string(),
                    ..t.clone()
                };
                let one = Tok {
                    kind: Kind::Ident,
                    text: format!("{HAS}{}", all.len()),
                    ..t.clone()
                };
                all.push(has);
                plain.extend([sign("("), one, sign(")")]);
                k = end;
                continue;
            }
            // `this@subprojects.name`
            const OF_ONE: &[&str] = &["subprojects", "allprojects", "afterEvaluate", "project"];
            let labelled = first
                && t.is_id("this")
                && is(k + 1, '@')
                && (toks.get(k + 2)).is_some_and(|t| OF_ONE.contains(&t.text.as_str()))
                && is(k + 3, '.')
                && member(k + 4);
            let (place, at) = if first && member(k) && !self.is_declared(&t.text) {
                (own.cloned(), k)
            } else if labelled {
                (own.cloned(), k + 4)
            } else if first && t.is_id("parent") {
                // Which one that is goes by the project.
                return None;
            } else if first && is(k + 1, '.') && member(k + 2) {
                (self.project_named(&t.text), k + 2)
            } else {
                plain.push(t.clone());
                k += 1;
                continue;
            };
            let place = place?;
            match &whose {
                Some(known) if *known != place => return None,
                _ => whose = Some(place),
            }
            // As `it.name`.
            let like = |kind: Kind, text: &str| Tok {
                kind,
                text: text.to_string(),
                ..t.clone()
            };
            plain.extend([like(Kind::Ident, "it"), like(Kind::Punct, ".")]);
            plain.extend(toks.get(at).cloned());
            k = at + 1;
        }
        let place = whose?;
        let plain = self.with_lists(plain);
        let pred = filled_in(condition(&plain, "it", 0), &all);
        let pred = self.known_texts(pred);
        (pred != Pred::Unknown).then_some((place, pred))
    }

    /// The question at `k` if a project has something, where that ends, and
    /// whose: `p.plugins.hasPlugin("x")`, `extensions.findByName("x") != null`.
    /// It is only read where the script of the project is behind it.
    fn asked_to_have(
        &self,
        toks: &[Tok],
        k: usize,
        own: Option<&Place>,
    ) -> Option<(usize, Place, Pred)> {
        const LATE: &[&str] = &["afterEvaluate", "projectsEvaluated"];
        if !self.open.iter().any(|b| LATE.contains(&b.name.as_str())) {
            return None;
        }
        let word = |k: usize| toks.get(k).filter(|t| t.kind == Kind::Ident);
        let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
        const HOLDERS: &[(&str, &str, What)] = &[
            ("plugins", "hasPlugin", What::Plugin),
            ("pluginManager", "hasPlugin", What::Plugin),
            ("extensions", "findByName", What::Extension),
            ("configurations", "findByName", What::Configuration),
        ];
        let of = |k: usize| {
            let (holder, call) = (word(k)?, word(k + 2).filter(|_| is(k + 1, '.'))?);
            let mut all = HOLDERS.iter();
            all.find(|(a, b, _)| holder.is_id(a) && call.is_id(b))
        };
        let (at, place) = match of(k) {
            Some(_) if !self.is_declared(&word(k)?.text) => (k, own?.clone()),
            _ if is(k + 1, '.') => (k + 2, self.project_named(&word(k)?.text)?),
            _ => return None,
        };
        let (_, _, what) = of(at)?;
        let name = plain(toks.get(at + 4)?).filter(|_| is(at + 3, '(') && is(at + 5, ')'))?;
        let has = Pred::Has(*what, name);
        let end = at + 6;
        let null = toks.get(end + 2).is_some_and(|t| t.is_id("null")) && is(end + 1, '=');
        match () {
            () if null && is(end, '!') => Some((end + 3, place, has)),
            () if null && is(end, '=') => Some((end + 3, place, Pred::Not(Rc::new(has)))),
            // Only Groovy asks if something is there by itself.
            () if *what == What::Plugin || !self.kotlin => Some((end, place, has)),
            () => None,
        }
    }

    /// `toks` with the lists of texts that variables are written out:
    /// `path in skipped`.
    fn with_lists(&self, toks: Vec<Tok>) -> Vec<Tok> {
        let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
        let list = |k: usize, t: &Tok| {
            let after = k > 0 && toks[k - 1].is_id("in");
            let asked = is(k + 1, '.') && toks.get(k + 2).is_some_and(|t| t.is_id("contains"));
            let first = k == 0 || !is(k - 1, '.');
            (t.kind == Kind::Ident && first && (after || asked))
                .then(|| self.texts_of(&t.text))
                .flatten()
        };
        let mut out = Vec::with_capacity(toks.len());
        for (k, t) in toks.iter().enumerate() {
            let Some(all) = list(k, t) else {
                out.push(t.clone());
                continue;
            };
            let like = |kind: Kind, text: &str| Tok {
                kind,
                text: text.to_string(),
                line: t.line,
                interp: false,
            };
            out.push(like(Kind::Punct, "["));
            for (k, text) in all.iter().enumerate() {
                out.extend((k > 0).then(|| like(Kind::Punct, ",")));
                out.push(like(Kind::Str, text));
            }
            out.push(like(Kind::Punct, "]"));
        }
        out
    }

    /// `toks` with `it == project(":x")` as `it.path == ":x"`. `None`: there is
    /// none, or it is not read.
    fn by_paths(&self, toks: &[Tok], own: Option<&Place>) -> Option<Vec<Tok>> {
        let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
        let mut out: Vec<Tok> = Vec::new();
        let mut found = false;
        let mut k = 0;
        while let Some(t) = toks.get(k) {
            let compares = (is(k + 1, '=') || is(k + 1, '!')) && is(k + 2, '=');
            let within = toks.get(k + 1).is_some_and(|t| t.is_id("in"));
            let first = k.checked_sub(1).is_none_or(|k| !is(k, '.'));
            if !(first && t.kind == Kind::Ident && (compares || within))
                || !self.is_one(&t.text, own)
            {
                out.push(t.clone());
                k += 1;
                continue;
            }
            // Up to the next operator.
            let from = k + 1 + if within { 1 } else { 2 };
            let mut end = from;
            let mut depth = 0usize;
            while let Some(t) = toks.get(end) {
                if ['(', '[', '{'].iter().any(|c| t.is_p(*c)) {
                    depth += 1;
                } else if [')', ']', '}'].iter().any(|c| t.is_p(*c)) {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                } else if depth == 0 && (t.is_p('&') || t.is_p('|')) {
                    break;
                }
                end += 1;
            }
            let paths = self.paths_said(toks.get(from..end)?)?;
            let like = |kind: Kind, text: &str| Tok {
                kind,
                text: text.to_string(),
                line: t.line,
                interp: false,
            };
            out.push(t.clone());
            out.extend([like(Kind::Punct, "."), like(Kind::Ident, "path")]);
            out.extend_from_slice(toks.get(k + 1..from)?);
            match &paths[..] {
                [one] if !within => out.push(like(Kind::Str, one)),
                all if within => {
                    out.push(like(Kind::Punct, "["));
                    for path in all {
                        out.extend([like(Kind::Str, path), like(Kind::Punct, ",")]);
                    }
                    out.pop();
                    out.push(like(Kind::Punct, "]"));
                }
                _ => return None,
            }
            found = true;
            k = end;
        }
        found.then_some(out)
    }

    /// Whether `name` is one project of those that a block is run for.
    fn is_one(&self, name: &str, own: Option<&Place>) -> bool {
        if ["project", "this"].contains(&name) {
            return own.is_some();
        }
        let parameter = |b: &Meaning| {
            b.named.iter().any(|(n, _)| n == name) || (name == "it" && b.it.is_some())
        };
        if self.meanings().any(parameter) {
            return self.project_named(name).is_some();
        }
        // `def p = project(":$n")`
        let of = (self.is_variable(name)).then(|| self.project_named(name));
        let spread = of.flatten().and_then(|place| place.spread);
        spread.is_some_and(|spread| spread.turn.is_some() || spread.by.is_some())
    }

    /// The paths of the projects that `toks` names, which are tokens of the
    /// script: `project(":x")`, `rootProject`, `[project(":x")]`, a variable.
    fn paths_said(&self, toks: &[Tok]) -> Option<Vec<String>> {
        let of_name = |name: &Tok| {
            let part = Part {
                name: &name.text,
                args: None,
                closure: None,
            };
            paths_of(&self.base(&part, 1)).filter(|_| !self.longer.contains(&*name.text))
        };
        let one = |toks: &[Tok]| match toks {
            [name] if name.is_id("rootProject") && !self.is_shadowed("rootProject") => {
                Some(":".to_string())
            }
            [name] if name.kind == Kind::Ident => match &of_name(name)?[..] {
                [path] => Some(path.clone()),
                _ => None,
            },
            [call, open, path, close]
                if call.is_id("project") && open.is_p('(') && close.is_p(')') =>
            {
                plain(path).filter(|path| path.starts_with(':'))
            }
            _ => None,
        };
        match toks {
            [open, inner @ .., close] if open.is_p('[') && close.is_p(']') => {
                split_commas(inner).iter().map(|e| one(e)).collect()
            }
            [make, open, inner @ .., close]
                if (make.is_id("listOf") || make.is_id("setOf"))
                    && open.is_p('(')
                    && close.is_p(')') =>
            {
                split_commas(inner).iter().map(|e| one(e)).collect()
            }
            // A list of them.
            [name] if name.kind == Kind::Ident && !name.is_id("rootProject") => of_name(name),
            toks => Some(vec![one(toks)?]),
        }
    }

    /// `pred` with the texts of the script's own variables. A name that the
    /// script gives a value that is not read says nothing.
    fn known_texts(&self, pred: Pred) -> Pred {
        let text = |t: Text| match t {
            Text::Of(name) if self.is_declared(&name) || self.named.contains_key(&name[..]) => {
                match self.named.get(name.as_str()) {
                    Some(Some((a, b))) if *b == a + 1 => {
                        let one = self.tok(*a).and_then(plain);
                        one.filter(|_| !self.longer.contains(name.as_str()))
                            .map(Text::Is)
                    }
                    _ => None,
                }
            }
            t => Some(t),
        };
        let all = |of: Vec<Text>| of.into_iter().map(text).collect::<Option<Vec<Text>>>();
        let each = |of: Vec<Pred>| of.into_iter().map(|p| self.known_texts(p)).collect();
        match pred {
            Pred::Name(t) => text(t).map_or(Pred::Unknown, Pred::Name),
            Pred::Path(t) => text(t).map_or(Pred::Unknown, Pred::Path),
            Pred::NameIn(Ok(of)) => all(of).map_or(Pred::Unknown, |of| Pred::NameIn(Ok(of))),
            Pred::NameIn(Err(set)) if self.texts_of(&set).is_some() => {
                let all = self.texts_of(&set).unwrap_or_default();
                Pred::NameIn(Ok(all.into_iter().map(Text::Is).collect()))
            }
            Pred::NameIn(Err(set))
                if self.is_declared(&set) || self.named.contains_key(&set[..]) =>
            {
                Pred::Unknown
            }
            Pred::PathIn(of) => all(of).map_or(Pred::Unknown, Pred::PathIn),
            Pred::Not(one) => match self.known_texts((*one).clone()) {
                Pred::Unknown => Pred::Unknown,
                one => Pred::Not(Rc::new(one)),
            },
            Pred::All(of) => Pred::All(Rc::new(each((*of).clone()))),
            Pred::One(of) => Pred::One(each(of)),
            other => other,
        }
    }

    /// The texts of the list that a variable of the script is.
    fn texts_of(&self, name: &str) -> Option<Vec<String>> {
        let part = Part {
            name,
            args: None,
            closure: None,
        };
        match self.base(&part, 1) {
            Thing::Texts(all, None) if !self.longer.contains(name) => Some(all),
            _ => None,
        }
    }

    /// Whether the script says nothing of the name at `k`.
    fn is_new(&self, k: usize) -> bool {
        self.tok(k).is_some_and(|t| {
            let named = |b: &Meaning| b.named.iter().any(|(name, _)| *name == t.text);
            t.kind == Kind::Ident
                && t.text != "it"
                && self.value_of(&t.text).is_none()
                && !self.kept.contains(t.text.as_str())
                && !self.blocks().iter().any(named)
        })
    }

    /// Whether the word before `k` on its line is `word`.
    fn is_after(&self, k: usize, word: &str) -> bool {
        let line = self.tok(k).map(|t| t.line);
        let before = k.checked_sub(1).and_then(|k| self.tok(k));
        before.is_some_and(|t| t.is_id(word) && Some(t.line) == line)
    }

    /// Whether the block that opens at `open` is the body of a class.
    fn is_class(&self, open: usize) -> bool {
        const CLASSES: &[&str] = &["class", "interface", "object", "enum", "trait", "new"];
        let mut k = open;
        for _ in 0..64 {
            let Some(before) = k.checked_sub(1) else {
                return false;
            };
            // A word on the next line starts something new.
            let next = self.tok(k).filter(|t| is_word(t)).map(|t| t.line);
            k = before;
            if next.is_some_and(|line| self.tok(k).is_some_and(|t| t.line < line)) {
                return false;
            }
            match self.tok(k) {
                Some(t) if t.is_p(')') || t.is_p(']') => {
                    let Some(start) = self.m.get(k).copied().filter(|o| *o < k) else {
                        return false;
                    };
                    k = start;
                }
                Some(t) if t.kind == Kind::Ident => {
                    let of = k
                        .checked_sub(1)
                        .is_some_and(|k| self.is(k, '.') || self.is(k, ':'));
                    if CLASSES.contains(&t.text.as_str()) && !of {
                        return true;
                    }
                }
                Some(t) if ['.', ',', ':', '<', '>', '?'].iter().any(|c| t.is_p(*c)) => {}
                _ => return false,
            }
        }
        false
    }

    /// Whether the innermost closure is one of something without a meaning
    /// for versions, or of dependencies: what is called in it is no project.
    fn is_within_other(&self) -> bool {
        let of = self.blocks().iter().rev().find(|b| b.closure);
        of.is_some_and(|b| {
            matches!(
                b.names,
                Names::Of(
                    Thing::Other | Thing::Apart | Thing::Dependencies(_) | Thing::Constraints(_)
                )
            )
        })
    }

    /// A function, or a closure that is only kept, whose head ends at `last`.
    fn of_a_function(&self, last: usize, out: &mut Meaning) {
        out.it = Some(Thing::Unknown);
        // `ext.pin = { ... }`: any project may run it.
        if self.is(last, '=') {
            // One that the script only calls itself has the names around it.
            let name = last.checked_sub(1).and_then(|k| self.tok(k));
            let declared = last.checked_sub(2).and_then(|k| self.tok(k));
            let own = declared.is_some_and(|t| t.is_id("def"))
                && name.is_some_and(|t| !self.handed.contains_key(t.text.as_str()));
            if own {
                out.names = Names::Around;
            }
            return;
        }
        // `def pin(Configuration c) {`, `fun Project.pin(c: Configuration) {`.
        let end = (0..12)
            .filter_map(|back| last.checked_sub(back))
            .find(|k| self.is(*k, ')'));
        let start = end.and_then(|end| self.m.get(end).copied().filter(|o| *o < end));
        let (Some(start), Some(end)) = (start, end) else {
            return;
        };
        let name = start.saturating_sub(1);
        if self.is_after(name, "task") {
            (out.names, out.it) = (Names::Of(Thing::Other), Some(Thing::Other));
            return;
        }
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
        // In a function of the script itself the names are those around it.
        out.names = match self.extends(name) {
            Some(of) => Names::Of(of),
            None => Names::Around,
        };
    }

    /// What `this` is in the function whose name is at `name`:
    /// `fun Project.pin()`.
    fn extends(&self, name: usize) -> Option<Thing> {
        let dot = name
            .checked_sub(1)
            .filter(|k| self.is(*k, '.') && self.kotlin)?;
        Some(extended(dot.checked_sub(1).and_then(|k| self.tok(k))))
    }

    /// The variables of `for (p in subprojects)`, `for (Project p : list)` and
    /// `for ((name, p) in childProjects)`.
    fn of_a_loop(&self, a: usize, b: usize) -> Vec<(String, Thing)> {
        let at = (a..b).find(|k| self.is(*k, ':') || self.tok(*k).is_some_and(|t| t.is_id("in")));
        let Some(at) = at else {
            return Vec::new();
        };
        let of = self.element(self.read(at + 1, b, 0), "each", None);
        if self.is(at.saturating_sub(1), ')') {
            let names = (a..at).filter_map(|k| self.tok(k).filter(|t| t.kind == Kind::Ident));
            let names = names.map(|t| t.text.clone());
            let of = match of {
                Thing::Entry(p) => vec![Thing::Other, children(&p)],
                _ => Vec::new(),
            };
            return names
                .zip(of.into_iter().chain(std::iter::repeat(Thing::Unknown)))
                .collect();
        }
        let name = at.checked_sub(1).and_then(|k| self.tok(k));
        let name = name.filter(|t| t.kind == Kind::Ident);
        name.map(|t| (t.text.clone(), of)).into_iter().collect()
    }

    /// The arguments of a call, or the types it is given: those of
    /// `withType<Configuration>`, whose name is at `name`.
    fn types_or(&self, name: usize, args: Option<(usize, usize)>) -> Option<(usize, usize)> {
        if args.is_some() || !self.is(name + 1, '<') {
            return args;
        }
        let end = (name + 2..name + 32).find(|k| self.is(*k, '>'))?;
        Some((name + 2, end))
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

    /// What gives names their meaning at the token that is read, the innermost
    /// first. After the last one it is the project of the script itself.
    fn scopes(&self) -> impl Iterator<Item = &Thing> {
        let at = self.at.get();
        // The body of a function that is no block.
        let mut last = (self.bodies.partition_point(|b| b.from <= at)).checked_sub(1);
        let body = loop {
            match last.and_then(|k| self.bodies.get(k)) {
                Some(body) if at >= body.to => last = body.outer,
                body => break body,
            }
        };
        // Those that are in the body come before it.
        let from = body.map_or(0, |body| body.from);
        let within = move |of: &&Meaning| of.open >= from;
        let inner = self.meanings().take_while(within);
        let outer = self.meanings().skip_while(within);
        inner
            .filter_map(Meaning::receiver)
            .chain(body.map(|body| &body.this))
            .chain(outer.filter_map(Meaning::receiver))
    }

    /// What names without a receiver are read from first, where it is one that
    /// has a meaning for versions.
    fn typed_receiver(&self) -> Option<&Thing> {
        self.scopes()
            .find(|t| !matches!(t, Thing::Other | Thing::Apart | Thing::Build))
    }

    /// The project that is meant at the token `i` where none is named.
    pub(super) fn place_at(&self, i: usize) -> Place {
        self.at.set(i);
        self.held(self.place())
    }

    /// The project that is meant where none is named.
    fn place(&self) -> Place {
        for thing in self.scopes() {
            match thing {
                Thing::Project(place) => return place.clone(),
                Thing::Unknown => return Place::any(),
                _ => {}
            }
        }
        Place::own()
    }

    /// The configurations that a rule is for where none is named, and their
    /// project.
    /// `None`: it is that of a task. `rule`: it is asked for a rule, which the
    /// strategy has, and not for the strategy, which the configuration has.
    fn strategy(&self, rule: bool) -> Option<(Place, Which)> {
        let mut apart = false;
        // What has it not, and is passed for what is around it.
        let mut other = None;
        let mut project = None;
        for thing in self.scopes() {
            match thing {
                Thing::Strategy(p, w) if rule => return Some((p.clone(), w.clone())),
                Thing::Configuration(p, w) if !rule => return Some((p.clone(), w.clone())),
                Thing::Strategy(p, w) | Thing::Configuration(p, w) => {
                    other.get_or_insert_with(|| (p.clone(), w.clone()));
                }
                Thing::Unknown => return Some((Place::any(), Which::Some)),
                // In a task it is its own, or that of what is around it.
                Thing::Apart => apart |= project.is_none() && other.is_none(),
                Thing::Project(p) | Thing::Configurations(p) => {
                    project.get_or_insert_with(|| p.clone());
                }
                _ => {}
            }
        }
        let own = || (project.unwrap_or_else(Place::own), Which::Some);
        other.or_else(|| (!apart).then(own))
    }

    /// The configurations that the rule named at `i` is for, as the `force` of
    /// `configurations.a.resolutionStrategy.force(...)`. Where it is said of
    /// something else as far as that is read, it may be for any. `None`: it
    /// is one of a task, or of a configuration that nothing else has.
    pub(super) fn rule(&self, i: usize) -> Option<(Place, Which)> {
        self.at.set(i);
        let (start, _) = chain_start(self.toks, self.m, i);
        let held = |(place, which)| (self.held(place), which);
        if start == i {
            return self.strategy(true).map(held);
        }
        if self.tok(start).is_some_and(|t| t.is_id("tasks")) && !self.is_declared("tasks") {
            return None;
        }
        Some(match self.on(start, i) {
            Thing::Strategy(p, w) | Thing::Configuration(p, w) => (p, w),
            Thing::Configurations(p) | Thing::Project(p) => (p, Which::Some),
            Thing::Apart => return None,
            _ => (Place::any(), Which::Some),
        })
    }

    /// The configurations that the innermost closure is run on or called with,
    /// their project, whether it is their strategy, and the names that they
    /// have in it.
    pub(super) fn configured(&self) -> Option<(Place, Which, bool, Vec<&str>)> {
        let block = self.open.iter().rev().find(|b| b.closure)?;
        let of = |thing: &Thing| match thing {
            Thing::Configuration(p, w) => Some((p.clone(), w.clone(), false)),
            Thing::Strategy(p, w) => Some((p.clone(), w.clone(), true)),
            _ => None,
        };
        let named = block.named.iter().find(|(_, thing)| of(thing).is_some());
        let mut names: Vec<&str> = named.iter().map(|(name, _)| name.as_str()).collect();
        if block.it.as_ref().and_then(of).is_some() {
            names.push("it");
        }
        names.extend(if self.kotlin { ["this"] } else { ["delegate"] });
        let (place, which, strategy) = (block.receiver().and_then(of))
            .or_else(|| named.and_then(|(_, thing)| of(thing)))
            .or_else(|| block.it.as_ref().and_then(of))?;
        Some((self.held(place), which, strategy, names))
    }

    /// The projects that the innermost block is run for, where a statement in
    /// it is for `place` instead: `subprojects { rootProject.x }` counts only
    /// where there are any.
    pub(super) fn run_for(&self, place: &Place) -> Option<Spread> {
        let around = self.scopes().find_map(|t| match t {
            Thing::Project(p) => Some(p),
            _ => None,
        })?;
        let around = self.held(around.clone());
        around.spread.clone().filter(|_| around != *place)
    }

    /// The configurations that the call named at `i` is made on, and their
    /// project: `configurations.api.withDependencies {`. `None`: on none.
    pub(super) fn of_configurations(&self, i: usize) -> Option<(Place, Which)> {
        self.at.set(i);
        let (start, _) = chain_start(self.toks, self.m, i);
        let on = if start == i {
            // In what is not known it is that of a configuration too.
            self.held_thing(self.scopes().next().cloned()?)
        } else {
            self.on(start, i)
        };
        match on {
            Thing::Configurations(p) => Some((p, Which::Some)),
            Thing::Configuration(p, which) => Some((p, which)),
            Thing::Unknown => Some((Place::any(), Which::Some)),
            _ => None,
        }
    }

    /// The projects that the statement named at `i` is for, as the `apply` of
    /// `p.apply(plugin = "x")`. `None`: it is said of something else.
    pub(super) fn statement(&self, i: usize) -> Option<Place> {
        self.at.set(i);
        let (start, _) = chain_start(self.toks, self.m, i);
        if start == i {
            let mut place = self.place();
            // In a closure inside of that of `subprojects {` the method is
            // that of the script to Groovy 3, and of the subproject to
            // Groovy 4: the project goes by the version of Gradle.
            let direct = [
                "allprojects",
                "subprojects",
                "configure",
                "project",
                "rootProject",
            ];
            let nested = (self.blocks().iter().rev().find(|b| b.closure))
                .is_some_and(|b| !direct.contains(&b.name.as_str()));
            if let Some(spread) = place.spread.as_mut().filter(|_| nested && !self.kotlin) {
                (spread.partly, spread.or_own) = (true, true);
            }
            return Some(self.held(place));
        }
        place_of(&self.on(start, i))
    }

    /// What the name at `i` is called on, whose chain starts at `start`.
    pub(super) fn on(&self, start: usize, i: usize) -> Thing {
        self.at.set(i);
        let end = self.end_of_receiver(i);
        self.held_thing(self.starred(self.read(start, end, 0), end))
    }

    /// The projects whose plugins the `apply` at `i` is called on:
    /// `plugins.apply("x")`.
    pub(super) fn of_plugins(&self, i: usize) -> Option<Place> {
        let (start, _) = chain_start(self.toks, self.m, i);
        match self.on(start, i) {
            Thing::Plugins(place) => Some(place),
            _ => None,
        }
    }

    /// The projects that `toks[a..b]` names, as in `to: project(":x")`.
    pub(super) fn projects(&self, a: usize, b: usize) -> Place {
        self.at.set(a);
        self.held(place_of(&self.read(a, b, 0)).unwrap_or_else(Place::any))
    }

    /// The projects of the `dependencies` that hold the innermost block, and
    /// whether that is known of it.
    pub(super) fn dependencies(&self) -> Place {
        for thing in self.scopes() {
            match thing {
                Thing::Dependencies(p) | Thing::Constraints(p) => return self.held(p.clone()),
                Thing::Unknown => return Place::any(),
                _ => {}
            }
        }
        self.held(self.place())
    }

    /// Each element of `thing` where `*.` stands at `k`.
    fn starred(&self, thing: Thing, k: usize) -> Thing {
        if self.is(k, '*') {
            self.element(thing, "each", None)
        } else {
            thing
        }
    }

    /// What the call `name` hands its closure of the elements of a container.
    fn element(&self, of: Thing, name: &str, args: Option<(usize, usize)>) -> Thing {
        match of {
            Thing::Configurations(p) if name == EACH_LATER => {
                let later = self.is_after_java(&p);
                Thing::Configuration(p, if later { Which::Later } else { Which::Some })
            }
            Thing::Configurations(p) if EACH_EVER.contains(&name) => {
                let whole = name != "withType" || self.is_any_configuration(args);
                Thing::Configuration(p, if whole { Which::All } else { Which::Some })
            }
            // The elements of one are its files.
            Thing::Configuration(_, Which::One(_)) => Thing::Other,
            // `each` misses those that are made later.
            Thing::Configurations(p) => Thing::Configuration(p, Which::Some),
            Thing::Children(p) => Thing::Entry(p),
            of => of,
        }
    }

    /// Whether the arguments of `withType` leave out no configuration.
    fn is_any_configuration(&self, args: Option<(usize, usize)>) -> bool {
        let of = args
            .and_then(|(a, b)| self.toks.get(a..b))
            .unwrap_or_default();
        let mut names = of.iter().filter(|t| t.kind == Kind::Ident);
        names.next().is_some_and(|t| t.is_id("Configuration"))
            && names.all(|t| t.is_id("class") || t.is_id("java"))
    }

    /// Whether the project `place` has its Java configurations before the
    /// token that is read: the same block or script applies a plugin first.
    fn is_after_java(&self, place: &Place) -> bool {
        let of = (self.blocks().iter().rev())
            .find(|b| matches!(b.receiver(), Some(Thing::Project(p)) if p == place))
            .map(|b| b.open);
        if of.is_none() && place.spread.is_some() {
            return false;
        }
        self.of_java.get(&of).is_some_and(|k| *k < self.at.get())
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
                of.and_then(Meaning::receiver).cloned().unwrap_or_default()
            }
            Some(t) if t.is_id("ext") || t.is_id("extra") => {
                match self.after_ext(a, b).filter(|_| !self.is_declared(&t.text)) {
                    Some((name, end)) => {
                        k = end;
                        self.extra_value(name, depth)
                    }
                    None => {
                        let part = self.part(&mut k);
                        self.base(&part, depth)
                    }
                }
            }
            Some(t)
                if t.kind == Kind::Ident
                    || (depth == 0
                        && matches!(self.typed_receiver(), Some(Thing::Configurations(_)))) =>
            {
                let part = self.part(&mut k);
                self.base(&part, depth)
            }
            _ => return Thing::Other,
        };
        while k < b {
            // `subprojects - project(":x")`
            if self.is(k, '-') {
                let less = paths_of(&self.read(k + 1, b, depth + 1));
                return match (thing, less) {
                    (Thing::Project(mut place), Some(paths)) if place.spread.is_some() => {
                        if let Some(spread) = &mut place.spread {
                            let paths = paths.into_iter().map(Text::Is).collect();
                            spread
                                .only
                                .push(Rc::new(Pred::Not(Rc::new(Pred::PathIn(paths)))));
                        }
                        Thing::Project(place)
                    }
                    (thing, _) => partly(thing),
                };
            }
            if self.is(k, '+') {
                let more = paths_of(&self.read(k + 1, b, depth + 1));
                if let Some((mut paths, more)) = paths_of(&thing).zip(more) {
                    paths.extend(more);
                    return Thing::Project(Place::of(Spread::of(Over::Only(paths))));
                }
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
            thing = self.starred(thing, dot - 1);
            // `ext.x`, `project.x`, `rootProject.ext.x`, `extra["x"]`
            let of_project = matches!(thing, Thing::Project(_));
            let after = self.after_ext(k, b).filter(|_| of_project);
            if let Some((name, end)) = after {
                thing = self.extra_value(name, depth);
                k = end;
                continue;
            }
            let part = self.part(&mut k);
            thing = self.step(Some(&thing), part.name, part.args, part.closure);
        }
        thing
    }

    /// The property of `ext` that is named at `k`, with or without `ext`, and
    /// where that ends.
    fn after_ext(&self, k: usize, b: usize) -> Option<(&'t str, usize)> {
        let word = |k: usize| self.tok(k).filter(|t| is_word(t) && k < b);
        let is_ext = word(k).is_some_and(|t| t.is_id("ext") || t.is_id("extra"));
        let (name, end) = match () {
            () if is_ext && self.is(k + 1, '.') => (k + 2, k + 3),
            () if is_ext && self.is(k + 1, '[') && self.is(k + 3, ']') => (k + 2, k + 4),
            () => (k, k + 1),
        };
        let name = word(name)?.text.as_str();
        let is_call = self.is(end, '(') && end < b;
        (!is_call && self.extra_of(name).is_some()).then_some((name, end))
    }

    /// The part of a chain whose name is at `k`, which moves on behind it.
    fn part(&self, k: &mut usize) -> Part<'t> {
        let name = self.tok(*k).map_or("", |t| t.text.as_str());
        *k += 1;
        // `withType<Configuration>()`
        let types = self.types_or(*k - 1, None);
        if let Some((_, end)) =
            types.filter(|(_, end)| self.is(end + 1, '(') || self.is(end + 1, '{'))
        {
            *k = end + 1;
        }
        let mut within = |open: char| {
            let end = self.close(*k).filter(|_| self.is(*k, open))?;
            let inner = (*k + 1, end);
            *k = end + 1;
            Some(inner)
        };
        let args = within('(')
            .filter(|(a, b)| a < b || types.is_none())
            .or(types);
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
        // `[*names, "x"]` has those of the other list.
        let spread = |e: &[Tok]| match e {
            [star, name] if star.is_p('*') && name.kind == Kind::Ident => self.texts_of(&name.text),
            _ => None,
        };
        let texts = elements.iter().map(|e| match &e[..] {
            [one] => plain(one).map(|text| vec![text]),
            e => spread(e),
        });
        if let Some(texts) = texts
            .collect::<Option<Vec<Vec<String>>>>()
            .map(|all| all.concat())
            .filter(|t| !t.is_empty())
        {
            return Thing::Texts(texts, None);
        }
        let mut from = a;
        let mut k = a;
        while k <= b {
            if k < b && !self.is(k, ',') {
                k = self.close(k).unwrap_or(k) + 1;
                continue;
            }
            from += usize::from(self.is(from, '*'));
            let one = (from < k).then(|| self.read(from, k, depth + 1));
            from = k + 1;
            k += 1;
            match one {
                None => {}
                Some(Thing::Project(Place {
                    spread:
                        Some(Spread {
                            from: _,
                            over: Over::Only(more),
                            only,
                            partly: false,
                            of_root: root,
                            or_own: false,
                            by: None,
                            after: false,
                            turn: _,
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
                Some(Thing::Other | Thing::Texts(..)) => return Thing::Other,
                Some(_) => return Thing::Unknown,
            }
        }
        match configurations {
            Some((p, which)) => match &which[..] {
                // It is a list too, and no configuration itself.
                [Which::One(name)] => Thing::Configuration(p, Which::Each(vec![name.clone()])),
                [one] => Thing::Configuration(p, one.clone()),
                _ => Thing::Configuration(p, Which::Some),
            },
            None if paths.is_empty() => Thing::Other,
            None => Thing::Project(Place::of(Spread {
                of_root,
                ..Spread::of(Over::Only(paths))
            })),
        }
    }

    /// What a name stands for where nothing is before it.
    fn base(&self, part: &Part<'_>, depth: usize) -> Thing {
        if part.args.is_none() {
            // The parameters of the blocks around it.
            for b in self.meanings() {
                if let Some((_, thing)) = b.named.iter().find(|(n, _)| n == part.name) {
                    return thing.clone();
                }
                if part.name == "it"
                    && let Some(it) = b.it.as_ref()
                {
                    return it.clone();
                }
            }
        }
        match (part.name, part.args) {
            ("this", _) if self.kotlin => {
                let of = self.scopes().next().cloned();
                return of.unwrap_or_else(|| Thing::Project(Place::own()));
            }
            // That of the script, or of the class around it.
            ("this", _) if self.blocks().iter().any(|b| b.class) => return Thing::Unknown,
            ("this", _) => return Thing::Project(Place::own()),
            ("delegate", _) => return self.delegate(),
            ("listOf" | "setOf" | "listOfNotNull", Some((a, b))) if !self.is_own(part.name) => {
                return self.list(a, b, depth);
            }
            ("gradle", None) if !self.is_shadowed("gradle") => return Thing::Build,
            ("resolutionStrategy", _) => {
                return match self.strategy(false) {
                    Some((p, w)) => Thing::Strategy(p, w),
                    None => Thing::Apart,
                };
            }
            _ => {}
        }
        if self.kept.contains(part.name) {
            return Thing::Unknown;
        }
        // Inside of `configurations {`.
        if let Some(on @ Thing::Configurations(_)) = self.typed_receiver()
            && !of_the_project(part.name)
            && self.value_of(part.name).is_none()
        {
            return self.step(Some(on), part.name, part.args, part.closure);
        }
        if self.is_shadowed(part.name) {
            return Thing::Unknown;
        }
        if OF_A_PROJECT.contains(&part.name)
            || property_of(part.name).is_some_and(|p| OF_A_PROJECT.contains(&p.as_str()))
        {
            let own = Thing::Project(self.place());
            return self.step(Some(&own), part.name, part.args, part.closure);
        }
        match self.value_of(part.name) {
            Some(Some((a, b))) if part.args.is_none() => self.variable(part.name, *a, *b, depth),
            Some(_) => Thing::Unknown,
            None if part.args.is_none() && self.extra_of(part.name).is_some() => {
                self.extra_value(part.name, depth)
            }
            None if NO_MEANING.contains(&part.name) => Thing::Other,
            // Of a class like `Pins.of(it)` it is not known what it does.
            None => Thing::Unknown,
        }
    }

    /// The value of `ext.name`.
    fn extra_value(&self, name: &str, depth: usize) -> Thing {
        match self.extra_of(name) {
            Some(Some((a, b))) => self.variable(name, *a, *b, depth),
            _ => Thing::Unknown,
        }
    }

    /// What the innermost closure is run on.
    fn delegate(&self) -> Thing {
        let own = self.blocks().iter().rev().find(|b| b.closure);
        match own.map(|b| &b.names) {
            Some(Names::Of(thing)) => thing.clone(),
            // That is the one around it.
            Some(Names::Around) if self.scopes().next().is_none() => Thing::Project(Place::own()),
            _ => Thing::Unknown,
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
                Some(t) if t.is_id("extra") && self.is(a + 1, '(') => {
                    let end = self.close(a + 1).filter(|end| *end <= b);
                    end.map_or(Thing::Unknown, |end| self.read(a + 2, end, depth + 1))
                }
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
        // What goes by the text of a loop is read anew: which ones there are
        // left goes by where it is used.
        let of = self.toks.get(a..b).unwrap_or_default();
        let of_a_loop = |b: &Meaning| {
            let texts = |thing: &Thing| matches!(thing, Thing::Texts(_, Some(_)));
            b.it.as_ref().is_some_and(texts) || b.named.iter().any(|(_, thing)| texts(thing))
        };
        if of.len() < 2 || !self.blocks().iter().any(of_a_loop) {
            self.values
                .borrow_mut()
                .insert(name.to_string(), value.clone());
        }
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
        value
    }

    /// The texts of an argument, or each one that it can be:
    /// `[":a", ":b"].each { project(it) }`. With them the loop that they go by,
    /// and what the text of each is there.
    fn texts(&self, args: Option<(usize, usize)>) -> Option<(Vec<String>, By)> {
        let (a, b) = args?;
        // `path: ":x"`, `path = ":x"`
        let named = self.tok(a).is_some_and(|t| t.is_id("path"))
            && (self.is(a + 1, ':') || self.is(a + 1, '='));
        let a = if named { a + 2 } else { a };
        if let Some(one) = self.tok(a).filter(|_| b == a + 1).and_then(plain) {
            return Some((vec![one], None));
        }
        let all = match self.read(a, b, 1) {
            Thing::Texts(all, turn) => Some((all.clone(), turn.map(|turn| (turn, all)))),
            _ => self.filled(a, b),
        };
        all.filter(|(all, _)| all.len() <= MAX_PATHS)
    }

    /// The texts that `":$it"` and `":" + it` are, where `it` is one of some.
    fn filled(&self, a: usize, b: usize) -> Option<(Vec<String>, By)> {
        let mut of: Option<(String, Vec<String>, Option<usize>)> = None;
        let mut parts: Vec<Option<String>> = Vec::new();
        let mut add = |name: &str| -> Option<()> {
            if let Some((known, _, _)) = &of {
                return (known == name).then_some(());
            }
            let part = Part {
                name,
                args: None,
                closure: None,
            };
            let Thing::Texts(all, turn) = self.base(&part, 1) else {
                return None;
            };
            of = Some((name.to_string(), all, turn));
            Some(())
        };
        for (k, t) in self.toks.get(a..b)?.iter().enumerate() {
            if k % 2 == 1 {
                if !t.is_p('+') {
                    return None;
                }
                continue;
            }
            if t.kind == Kind::Ident {
                add(&t.text)?;
                parts.push(None);
                continue;
            }
            if t.kind != Kind::Str {
                return None;
            }
            let mut rest = t.text.as_str();
            while let Some((before, after)) = rest.split_once('$').filter(|_| t.interp) {
                parts.push(Some(before.to_string()));
                let inner = after.strip_prefix('{').and_then(|t| t.split_once('}'));
                let word = |c: char| c.is_alphanumeric() || c == '_';
                let end = after.find(|c| !word(c)).unwrap_or(after.len());
                let (name, more) = inner.unwrap_or_else(|| after.split_at(end));
                // `$it.x` is another value.
                let whole = !name.is_empty() && name.chars().all(word) && !more.starts_with('.');
                add(whole.then_some(name)?)?;
                parts.push(None);
                rest = more;
            }
            parts.push(Some(rest.to_string()));
        }
        let (_, all, turn) = of?;
        let one = |value: &String| -> String {
            let parts = parts.iter().map(|part| part.as_ref().unwrap_or(value));
            parts.map(String::as_str).collect()
        };
        let texts = all.iter().map(one).collect();
        Some((texts, turn.map(|turn| (turn, all))))
    }

    /// `on.name(args) { closure }`.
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
        let Some(on) = on else {
            return Thing::Unknown;
        };
        let text = || {
            let (a, b) = args?;
            let one = self.tok(a).filter(|_| b == a + 1)?;
            plain(one)
        };
        match on {
            Thing::Project(place) => match name {
                "project" if args.is_none() => on.clone(),
                "project" | "findProject" => match self.texts(args) {
                    Some((paths, by)) => at_paths(place, &paths, by),
                    None => Thing::Project(Place::any()),
                },
                "rootProject" => Thing::Project(Place::of(Spread::root())),
                "buildscript" => Thing::Project(Place {
                    buildscript: true,
                    ..place.clone()
                }),
                "allprojects" => below(place, Over::All),
                "subprojects" => below(place, Over::Subprojects),
                "childProjects" => Thing::Children(place.clone()),
                "parent" => parent(place),
                "configurations" => Thing::Configurations(place.clone()),
                "dependencies" => Thing::Dependencies(place.clone()),
                "gradle" => Thing::Build,
                "plugins" | "pluginManager" => Thing::Plugins(place.clone()),
                name if FILTERS.contains(&name) => {
                    let pred = closure
                        .or(args)
                        .map_or(Pred::Unknown, |(a, b)| self.predicate(a, b));
                    let mut place = place.clone();
                    match &mut place.spread {
                        Some(spread) => spread.only.push(Rc::new(pred)),
                        None => place = Place::any(),
                    }
                    Thing::Project(place)
                }
                "filterNot" if closure.is_some() => {
                    let pred = closure.map_or(Pred::Unknown, |(a, b)| self.predicate(a, b));
                    let mut place = place.clone();
                    match &mut place.spread {
                        Some(spread) if pred == Pred::Unknown => spread.only.push(Rc::new(pred)),
                        Some(spread) => spread.only.push(Rc::new(Pred::Not(Rc::new(pred)))),
                        None => place = Place::any(),
                    }
                    Thing::Project(place)
                }
                name if SAME.contains(&name)
                    || [
                        "each",
                        "forEach",
                        "onEach",
                        "eachWithIndex",
                        "forEachIndexed",
                    ]
                    .contains(&name) =>
                {
                    on.clone()
                }
                // One of several projects.
                "first" | "last" | "find" | "single" | "firstOrNull" | "getAt" | "minus"
                | "filterNot" => partly(on.clone()),
                "evaluationDependsOn" => match self.texts(args) {
                    Some((paths, by)) => at_paths(place, &paths, by),
                    None => Thing::Project(Place::any()),
                },
                name if NO_MEANING.contains(&name) => Thing::Other,
                _ => Thing::Unknown,
            },
            // `childProjects.values()`, `childProjects.x`, `childProjects["x"]`
            Thing::Children(place) => {
                let one = |name: String| match place.paths() {
                    _ if place.spread.is_none() => at_paths(place, &[name], None),
                    Some(([_], _)) => at_paths(place, &[name], None),
                    _ => Thing::Project(Place::any()),
                };
                match name {
                    "values" => children(place),
                    "each" | "forEach" => on.clone(),
                    "getAt" | "get" | "getValue" => {
                        text().map_or(Thing::Project(Place::any()), one)
                    }
                    name if args.is_some() || is_of_the_container(name) => Thing::Unknown,
                    name => one(name.to_string()),
                }
            }
            Thing::Entry(place) => match name {
                "value" => children(place),
                "key" => Thing::Other,
                _ => Thing::Unknown,
            },
            // `plugins.withType(X).configureEach {`
            Thing::Plugins(_) if name == "withType" && closure.is_none() => on.clone(),
            Thing::Plugins(_) => Thing::Other,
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
                name if NO_MEANING.contains(&name) => Thing::Other,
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
                            Some(Thing::Texts(names, turn)) if names.len() <= MAX_NAMES => {
                                match turn.map_or(Some(names.clone()), |t| self.left(t, &names)) {
                                    Some(names) => {
                                        Thing::Configuration(place.clone(), Which::Each(names))
                                    }
                                    None => one(None),
                                }
                            }
                            _ => one(text()),
                        }
                    }
                    "detachedConfiguration" => Thing::Apart,
                    // Those of a type: all, where it is that of each of them.
                    "withType" if self.is_any_configuration(args) => on.clone(),
                    name if EACH_EVER.contains(&name) && closure.is_some() => {
                        self.element(on.clone(), name, args)
                    }
                    name if ["with", "run", "let"].contains(&name) => Thing::Unknown,
                    name if SAME.contains(&name) => on.clone(),
                    name if is_of_the_container(name) || name.contains('$') => one(None),
                    name if args.is_none() => one(Some(name.to_string())),
                    _ => one(None),
                }
            }
            Thing::Configuration(place, which) => match name {
                "resolutionStrategy" => Thing::Strategy(place.clone(), which.clone()),
                "with" | "run" | "let" => Thing::Unknown,
                // It has rules of its own, and nothing else has them.
                "copy" | "copyRecursive" => Thing::Apart,
                // Its elements are files.
                name if matches!(which, Which::One(_))
                    && (EACH.contains(&name) || FILTERS.contains(&name)) =>
                {
                    Thing::Other
                }
                name if SAME.contains(&name) => on.clone(),
                name if is_of_the_container(name) => {
                    Thing::Configuration(place.clone(), Which::Some)
                }
                name if NO_MEANING.contains(&name) || name == "dependencies" => Thing::Other,
                _ => Thing::Unknown,
            },
            Thing::Strategy(..) | Thing::Apart => on.clone(),
            Thing::Texts(_, None) if SAME.contains(&name) || name == "each" => on.clone(),
            Thing::Texts(all, None) => {
                let of = closure.and_then(|(a, b)| self.texts_by(all, name, a, b));
                of.map_or(Thing::Unknown, |all| Thing::Texts(all, None))
            }
            Thing::Texts(..) => Thing::Unknown,
            Thing::Dependencies(place) if name == "constraints" => {
                Thing::Constraints(place.clone())
            }
            Thing::Dependencies(_) | Thing::Constraints(_) => Thing::Other,
            Thing::Other => match name {
                "project" if args.is_none() => Thing::Project(self.place()),
                _ => Thing::Other,
            },
            Thing::Unknown => match name {
                "configurations" => Thing::Configurations(Place::any()),
                "resolutionStrategy" => Thing::Strategy(Place::any(), Which::Some),
                "rootProject" => Thing::Project(Place::of(Spread::root())),
                "allprojects" | "subprojects" => Thing::Project(Place::any()),
                "childProjects" => Thing::Children(Place::any()),
                "plugins" | "pluginManager" => Thing::Plugins(Place::any()),
                "dependencies" => Thing::Dependencies(Place::any()),
                "gradle" => Thing::Build,
                name if NO_MEANING.contains(&name) => Thing::Other,
                _ => Thing::Unknown,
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
        let (names, _) = self.parameters(open);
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
        if self.has_own_calls(body) {
            return Pred::Unknown;
        }
        self.known_texts(condition(body, it, 0))
    }

    /// What a call with a closure makes of a list of texts. `None`: that is not
    /// read.
    fn texts_by(&self, all: &[String], name: &str, a: usize, b: usize) -> Option<Vec<String>> {
        let filters = FILTERS.contains(&name) || name == "filterNot";
        if !filters && !["collect", "map"].contains(&name) {
            return None;
        }
        let (names, _) = self.parameters(a.checked_sub(1)?);
        let (it, from) = match &names[..] {
            [] => ("it", a),
            [one] => {
                let arrow = (a..b).find(|k| self.is(*k, '-') && self.is(k + 1, '>'))?;
                (one.as_str(), arrow + 2)
            }
            _ => return None,
        };
        let body = self
            .toks
            .get(from..b)
            .filter(|body| body.len() <= MAX_CHAIN)?;
        if self.has_own_calls(body) || all.len() > MAX_PATHS {
            return None;
        }
        self.each_text(all, it, body, filters, name == "filterNot")
    }

    /// Whether something is called in `toks` that the script itself declares.
    pub(super) fn has_own_calls(&self, toks: &[Tok]) -> bool {
        toks.windows(2).any(|w| {
            matches!(w, [name, open] if open.is_p('(')
                && name.kind == Kind::Ident
                && self.is_own(name.text.as_str()))
        })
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

/// Whether a name means the same in `configurations {` as around it.
fn of_the_project(name: &str) -> bool {
    const NAMES: &[&str] = &["tasks", "sourceSets", "logger", "ext", "configure"];
    OF_A_PROJECT.contains(&name) || NAMES.contains(&name)
}

/// The functions of a script and the closures that are kept in it, and how
/// often each of their names stands where it is not called and not declared.
fn kept<'t>(toks: &'t [Tok], m: &[usize]) -> (HashSet<&'t str>, HashMap<&'t str, usize>) {
    let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    let mut kept: HashSet<&str> = HashSet::new();
    for (i, t) in toks.iter().enumerate() {
        let before = i.checked_sub(1).and_then(|k| toks.get(k));
        if t.is_id("fun") {
            // `fun Project.pin(`, `fun <T> pin(`
            let open = (i + 1..i + 24).find(|k| is(*k, '('));
            let name = open.and_then(|k| toks.get(k.checked_sub(1)?));
            kept.extend(name.map(|t| t.text.as_str()));
        } else if t.is_p('{') && is_kept(toks, m, i) {
            let end = if is(i - 1, '=') {
                i.checked_sub(2)
            } else {
                let close = (1..12)
                    .filter_map(|b| i.checked_sub(b))
                    .find(|k| is(*k, ')'));
                close.and_then(|k| m.get(k)?.checked_sub(1))
            };
            let name = end.and_then(|k| toks.get(k));
            kept.extend(
                name.filter(|t| t.kind == Kind::Ident)
                    .map(|t| t.text.as_str()),
            );
        } else if before.is_some_and(|p| p.is_id("Closure") || p.is_id("Action")) {
            kept.insert(&t.text);
        }
    }
    let mut handed: HashMap<&str, usize> = HashMap::new();
    for (i, t) in toks.iter().enumerate() {
        let named = t.kind == Kind::Ident && kept.contains(t.text.as_str());
        if named && !is(i + 1, '=') && !is(i + 1, '(') {
            *handed.entry(&t.text).or_default() += 1;
        }
    }
    (kept, handed)
}

/// The function that the `import` at `i` brings in, unless it is one of
/// Kotlin, Java or Gradle.
fn imported(toks: &[Tok], i: usize) -> Option<&str> {
    let line = toks.get(i).filter(|t| t.is_id("import"))?.line;
    let rest = toks.get(i + 1..)?;
    let of = rest.iter().take_while(|t| t.line == line && !t.is_p(';'));
    if of.clone().any(|t| t.is_p('*')) {
        return None;
    }
    let mut names = of.filter(|t| t.kind == Kind::Ident && !t.is_id("static"));
    let first = names.next()?;
    let known = ["kotlin", "java", "javax", "groovy"].contains(&first.text.as_str())
        || rest.get(2).is_some_and(|t| t.is_id("gradle"));
    let last = names.last().filter(|_| !known)?;
    (last.text.starts_with(char::is_lowercase)).then_some(last.text.as_str())
}

/// `toks` without the brackets around all of them.
fn unwrapped(toks: &[Tok]) -> &[Tok] {
    match toks {
        [open, inner @ .., close] if open.is_p('(') && close.is_p(')') => inner,
        _ => toks,
    }
}

/// Whether the `->` of a closure ends at `k`.
fn is_arrow(toks: &[Tok], k: usize) -> bool {
    let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    is(k, '>') && k.checked_sub(1).is_some_and(|k| is(k, '-'))
}

/// Where each block, and the script itself, first applies a plugin that makes
/// the configurations of a Java project, in any case.
fn of_java(toks: &[Tok], m: &[usize]) -> HashMap<Option<usize>, usize> {
    let mut out: HashMap<Option<usize>, usize> = HashMap::new();
    let mut open: Vec<usize> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if t.is_p('{') {
            open.push(i);
        } else if t.is_p('}') && m.get(i).is_some_and(|o| *o != NO_MATCH) {
            open.pop();
        }
        if !matches!(t.kind, Kind::Str | Kind::Ident) || !OF_JAVA.contains(&t.text.as_str()) {
            continue;
        }
        let line = |k: usize| toks.get(k).filter(|o| o.line == t.line);
        let first = (0..8)
            .map_while(|back| i.checked_sub(back).filter(|k| line(*k).is_some()))
            .find(|k| stmt_start(toks, *k) || (*k > 0 && is_arrow(toks, k - 1)));
        let Some(first) = first else {
            continue;
        };
        let start = toks.get(first..i).unwrap_or_default();
        let within = open.last().copied();
        let of_the_block = |name: &str| {
            let name_of = |o: usize| toks.get(o.checked_sub(1)?);
            within.and_then(name_of).is_some_and(|t| t.is_id(name))
        };
        let later = (i..i + 8).any(|k| line(k).is_some_and(|t| t.is_id("false")));
        if of_the_block("plugins") && open.len() == 1 && !later {
            // `java`, `id "java"`
            if start.is_empty() || start.first().is_some_and(|t| t.is_id("id")) {
                out.entry(None).or_insert(i);
            }
        } else if let [apply, rest @ ..] = start
            && apply.is_id("apply")
            && rest.iter().any(|t| t.is_id("plugin"))
        {
            out.entry(within).or_insert(i);
        }
    }
    out
}

/// What is `this` in a function that extends the type `of`.
fn extended(of: Option<&Tok>) -> Thing {
    match of.map(|t| t.text.as_str()) {
        Some("Project") => Thing::Project(Place::any()),
        Some("DependencyHandler" | "DependencyHandlerScope") => Thing::Dependencies(Place::any()),
        _ => Thing::Unknown,
    }
}

/// Where the body of the function starts whose `fun` is at `i`, if it is no
/// block, and where the brackets of its parameters open:
/// `fun Project.pin() = configurations.all { ... }`.
fn body_at(toks: &[Tok], m: &[usize], i: usize) -> Option<(usize, usize)> {
    let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    toks.get(i).filter(|t| t.is_id("fun"))?;
    let open = (i + 1..i + 24).find(|k| is(*k, '('))?;
    let close = m
        .get(open)
        .copied()
        .filter(|c| *c != NO_MATCH && *c > open)?;
    let head = (close + 1..close + 16).find(|k| is(*k, '=') || is(*k, '{'));
    let eq = head.filter(|k| is(*k, '='))?;
    Some((open, eq + 1))
}

/// Where the body of the function ends whose `fun` is at `i`, if it is no
/// block.
pub(super) fn body_end(toks: &[Tok], m: &[usize], i: usize) -> Option<usize> {
    let (_, from) = body_at(toks, m, i)?;
    Some(logical_end(toks, m, from, false))
}

/// The bodies of functions that extend a type and are no block.
fn bodies(toks: &[Tok], m: &[usize]) -> Vec<Body> {
    let mut out: Vec<Body> = Vec::new();
    // Those that are around the token.
    let mut around: Vec<usize> = Vec::new();
    let mut line_end = 0;
    for i in 0..toks.len() {
        let Some((open, from)) = body_at(toks, m, i) else {
            continue;
        };
        let of = |back: usize| open.checked_sub(back).and_then(|k| toks.get(k));
        if !of(2).is_some_and(|t| t.is_p('.')) {
            continue;
        }
        // Those on one line end together at the latest.
        let to = if from < line_end {
            line_end
        } else {
            logical_end(toks, m, from, false)
        };
        line_end = to;
        while around
            .last()
            .is_some_and(|k| out.get(*k).is_none_or(|b| b.to <= i))
        {
            around.pop();
        }
        around.push(out.len());
        let outer = around
            .len()
            .checked_sub(2)
            .and_then(|k| around.get(k))
            .copied();
        out.push(Body {
            from,
            to,
            this: extended(of(3)),
            outer,
        });
    }
    out
}

/// The paths of projects, where each of them is known whichever script it is
/// said in.
fn paths_of(thing: &Thing) -> Option<Vec<String>> {
    let Thing::Project(place) = thing else {
        return None;
    };
    let (paths, _) = place.paths()?;
    let known = paths.iter().all(|path| path.starts_with(':'));
    known.then(|| paths.to_vec())
}

/// `toks`, and behind them those that their texts have the values of:
/// `"$name-x"`, `"${it.path}"`. `None`: there are none.
pub(super) fn with_templates(toks: &[Tok], kotlin: bool) -> Option<Vec<Tok>> {
    let is_one = |t: &&Tok| t.kind == Kind::Str && t.interp && t.text.contains('$');
    toks.iter().find(is_one)?;
    let mut out = toks.to_vec();
    for t in toks.iter().filter(is_one) {
        let mut rest = t.text.as_str();
        while let Some(at) = rest.find('$') {
            rest = rest.get(at + 1..).unwrap_or_default();
            let (from, end) = match rest.strip_prefix('{') {
                Some(_) => (1, rest.find('}')),
                None => {
                    let of_name =
                        |c: char| c.is_alphanumeric() || c == '_' || (c == '.' && !kotlin);
                    (0, rest.find(|c| !of_name(c)))
                }
            };
            out.extend(lex(";", kotlin, 1));
            let of = rest.get(from..end.unwrap_or(rest.len()));
            out.extend(lex(of.unwrap_or_default(), kotlin, MAX_CHAIN));
        }
    }
    Some(out)
}

/// The property of `ext` that is given a value at `i`, and where that starts:
/// `ext.x = y`, `ext { x = y }`, `extra["x"] = y`, `val x by extra(y)`.
/// `around`: the innermost open bracket.
fn extra_at<'t>(
    toks: &'t [Tok],
    m: &[usize],
    i: usize,
    around: Option<usize>,
) -> Option<(&'t str, usize)> {
    let tok = |k: usize| toks.get(k);
    let is = |k: usize, c: char| tok(k).is_some_and(|t| t.is_p(c));
    let ext = |k: usize| tok(k).is_some_and(|t| t.is_id("ext") || t.is_id("extra"));
    let sets = |k: usize| is(k, '=') && !is(k + 1, '=') && !is(k + 1, '~');
    let name = |k: usize| tok(k).filter(|t| is_word(t)).map(|t| t.text.as_str());
    if ext(i) && is(i + 1, '.') && sets(i + 3) {
        return Some((name(i + 2)?, i + 4));
    }
    if ext(i) && is(i + 1, '[') && is(i + 3, ']') && sets(i + 4) {
        return Some((name(i + 2)?, i + 5));
    }
    // `ext.set("x", y)`
    let by_set = is(i + 1, '.') && tok(i + 2).is_some_and(|t| t.is_id("set")) && is(i + 3, '(');
    if ext(i) && by_set && is(i + 5, ',') {
        return Some((name(i + 4)?, i + 6));
    }
    if ext(i) && i >= 2 && tok(i - 1).is_some_and(|t| t.is_id("by")) && is(i + 1, '(') {
        let close = m.get(i + 1).copied().filter(|c| *c != NO_MATCH)?;
        // It ends with the bracket.
        return (close > i + 2)
            .then_some(())
            .and(Some((name(i - 2)?, i + 2)));
    }
    let in_ext = around.filter(|open| is(*open, '{'))?.checked_sub(1)?;
    let starts = stmt_start(toks, i) && tok(i)?.kind == Kind::Ident;
    (ext(in_ext) && starts && sets(i + 1)).then_some((name(i)?, i + 2))
}

/// The place that a thing of a project has.
fn place_in(thing: &mut Thing) -> Option<&mut Place> {
    match thing {
        Thing::Project(p)
        | Thing::Plugins(p)
        | Thing::Dependencies(p)
        | Thing::Constraints(p)
        | Thing::Configurations(p)
        | Thing::Configuration(p, _)
        | Thing::Strategy(p, _)
        | Thing::Children(p)
        | Thing::Entry(p) => Some(p),
        _ => None,
    }
}

/// Add to `longer` those that are the same list as one of it: `def b = a`.
fn with_others<'t>(
    toks: &'t [Tok],
    named: &HashMap<&'t str, Option<(usize, usize)>>,
    longer: &mut HashSet<&'t str>,
) {
    if longer.is_empty() {
        return;
    }
    let mut same: HashMap<&str, Vec<&str>> = HashMap::new();
    for (name, value) in named {
        let of = value.filter(|(a, b)| *b == a + 1);
        let of = of.and_then(|(a, _)| toks.get(a));
        if let Some(of) = of.filter(|t| t.kind == Kind::Ident) {
            same.entry(name).or_default().push(&of.text);
            same.entry(&of.text).or_default().push(name);
        }
    }
    let mut next: Vec<&str> = longer.iter().copied().collect();
    while let Some(name) = next.pop() {
        for other in same.remove(name).into_iter().flatten() {
            if longer.insert(other) {
                next.push(other);
            }
        }
    }
}

/// The functions and the values of a script in Kotlin that are run on a
/// project: `fun Project.f()`, `val Project.x get()`.
fn of_projects(toks: &[Tok]) -> HashSet<&str> {
    let word = |k: usize, all: &[&str]| toks.get(k).is_some_and(|t| all.contains(&&*t.text));
    let of = (0..toks.len()).filter(|k| word(*k, &["fun", "val", "var"]));
    let named = of.filter(|k| word(k + 1, &["Project"]) && word(k + 2, &["."]));
    named
        .filter_map(|k| toks.get(k + 3).map(|t| t.text.as_str()))
        .collect()
}

/// The project a statement is for that is called on `thing`.
pub(super) fn place_of(thing: &Thing) -> Option<Place> {
    match thing {
        Thing::Project(p) | Thing::Plugins(p) | Thing::Dependencies(p) | Thing::Constraints(p) => {
            Some(p.clone())
        }
        Thing::Unknown => Some(Place::any()),
        _ => None,
    }
}

/// The loop that some texts go by, and what the text of each is there.
type By = Option<(usize, Vec<String>)>;

/// The projects at `paths`, asked of the project `place`. A path that does not
/// start at the root counts from there.
fn at_paths(place: &Place, paths: &[String], by: By) -> Thing {
    let only = |paths: Vec<String>, of_root: bool| {
        Thing::Project(Place::of(Spread {
            of_root,
            by: by.clone(),
            ..Spread::of(Over::Only(paths))
        }))
    };
    if paths.iter().all(|p| p.starts_with(':')) || place.spread.is_none() {
        return only(paths.to_vec(), false);
    }
    match place.paths() {
        Some(([from], of_root)) => {
            let path = |p: &String| match p {
                p if p.starts_with(':') => p.clone(),
                p if from == ":" => format!(":{p}"),
                p => format!("{from}:{p}"),
            };
            only(paths.iter().map(path).collect(), of_root)
        }
        _ => Thing::Project(Place::any()),
    }
}

/// Whether the name at `k` is only asked if it is anything: `p`, `!p` and
/// `p != null`.
fn is_if_there(toks: &[Tok], k: usize) -> bool {
    let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    let ends = |k: usize| k >= toks.len() || ['&', '|', ')'].iter().any(|c| is(k, *c));
    let mut from = k;
    while from > 0 && is(from - 1, '!') {
        from -= 1;
    }
    let starts = from == 0 || ['&', '|', '('].iter().any(|c| is(from - 1, *c));
    let compares = (is(k + 1, '=') || is(k + 1, '!')) && is(k + 2, '=');
    let null = compares && toks.get(k + 3).is_some_and(|t| t.is_id("null"));
    // `f(p)` is asked for something else.
    let handed = from > 1 && is(from - 1, '(') && toks[from - 2].kind == Kind::Ident;
    !toks[k].is_id("parent") && starts && !handed && ends(if null { k + 4 } else { k + 1 })
}

/// Those right below it.
fn children(place: &Place) -> Thing {
    below(place, Over::Children)
}

/// The project around `place`.
fn parent(place: &Place) -> Thing {
    let Some(([path], false)) = place.paths() else {
        return Thing::Project(Place::any());
    };
    match path.rsplit_once(':') {
        // `:a` is right below the root project.
        Some(("", name)) if !name.is_empty() => Thing::Project(Place::of(Spread::root())),
        Some((above, name)) if !name.is_empty() => {
            at_paths(&Place::own(), &[above.to_string()], None)
        }
        // A name alone is one right below the project of the script.
        None if !path.is_empty() => Thing::Project(Place::own()),
        _ => Thing::Project(Place::any()),
    }
}

/// `subprojects` and `allprojects` of a project, or of each of several.
fn below(place: &Place, over: Over) -> Thing {
    let spread = match &place.spread {
        None => Spread::of(over),
        Some(s) if s.is_root() => Spread {
            of_root: true,
            ..Spread::of(over)
        },
        Some(s) if s.or_own || !s.only.is_empty() => Spread::any(),
        Some(s) => match (&s.over, over) {
            (Over::Only(paths), over) => Spread {
                from: paths.clone(),
                of_root: s.of_root,
                partly: s.partly,
                by: s.by.clone(),
                ..Spread::of(over)
            },
            // Each but the root project is right below one of them.
            (Over::All, Over::Children) => Spread {
                over: Over::Subprojects,
                ..s.clone()
            },
            (Over::All, over) => Spread { over, ..s.clone() },
            (Over::Subprojects, Over::All) => s.clone(),
            // Those that are right below the first are not among them.
            (Over::Subprojects, _) => Spread {
                partly: true,
                ..s.clone()
            },
            // Somewhere below.
            (Over::Children, _) => Spread {
                over: Over::Subprojects,
                partly: true,
                ..s.clone()
            },
            (Over::Any, _) => Spread::any(),
        },
    };
    // It is of those that something is counted from which loop they are of.
    let after = place.spread.as_ref();
    let fixed = matches!(place.paths(), Some(([_], _)));
    let after = after.is_some_and(|s| (s.turn.is_some() && !fixed) || s.after);
    Thing::Project(Place::of(Spread {
        turn: None,
        after,
        ..spread
    }))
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
        Thing::Project(place) => Thing::Project(place),
        Thing::Configurations(p) | Thing::Configuration(p, _) => {
            Thing::Configuration(p, Which::Some)
        }
        Thing::Other => Thing::Other,
        _ => Thing::Unknown,
    }
}

/// The parts of `toks` between the operator `op op` outside of brackets.
pub(super) fn split_twice(toks: &[Tok], op: char) -> Vec<&[Tok]> {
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

/// How the names start that stand for what a project is asked to have.
const HAS: &str = "\u{2}";

/// `pred` with what those names stand for.
fn filled_in(pred: Pred, all: &[Pred]) -> Pred {
    let each = |of: &[Pred]| {
        of.iter()
            .map(|p| filled_in(p.clone(), all))
            .collect::<Vec<_>>()
    };
    match pred {
        Pred::Name(Text::Of(name)) if name.starts_with(HAS) => {
            let k = name.trim_start_matches(HAS).parse::<usize>().ok();
            k.and_then(|k| all.get(k)).cloned().unwrap_or(Pred::Unknown)
        }
        Pred::Not(one) => match filled_in((*one).clone(), all) {
            Pred::Unknown => Pred::Unknown,
            one => Pred::Not(Rc::new(one)),
        },
        Pred::All(of) => Pred::All(Rc::new(each(&of))),
        Pred::One(of) => Pred::One(each(&of)),
        pred => pred,
    }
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
        return Pred::All(Rc::new(all.collect()));
    }
    let inner = |toks: &[Tok]| -> Option<Vec<Tok>> {
        is_group(toks).then(|| toks.get(1..toks.len() - 1).unwrap_or_default().to_vec())
    };
    if let Some(inner) = inner(toks) {
        return condition(&inner, it, depth + 1);
    }
    let not = |p: Pred| match p {
        Pred::Unknown => Pred::Unknown,
        p => Pred::Not(Rc::new(p)),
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
        [one] if one.kind == Kind::Ident && one.text.starts_with(HAS) => {
            Pred::Name(Text::Of(one.text.clone()))
        }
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
                (Some(false), Some(v)) if call.is_id("contains") => Pred::NameHas(v),
                (Some(false), Some(v)) if call.is_id("equals") => Pred::Name(Text::Is(v)),
                (Some(true), Some(v)) if call.is_id("equals") => Pred::Path(Text::Is(v)),
                _ => Pred::Unknown,
            }
        }
        _ => Pred::Unknown,
    }
}
