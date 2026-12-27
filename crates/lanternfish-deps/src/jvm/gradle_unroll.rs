//! What a settings script does, statement by statement.
//!
//! The script is run on [`World`], which has the projects as they are at each
//! point, and on values as far as they are known. Nothing of Gradle or of the
//! system is asked for anything: what only a build can say is not known.
//!
//! The forms that are read are a closed list. Each other one makes what it can
//! change unknown, and not only itself:
//!
//! - Statements ([`super::gradle_tree::Stmt`]): expressions, variables, `=` and
//!   `+=` and `-=`, `if`, `for`, `return`, `break`, `continue`, `throw`,
//!   functions. Of `while`, `do`, `when`, `switch` and `try` each part may be
//!   run, any number of times. In a statement with anything else in it each
//!   word counts: a variable that it names has no known value any more, a
//!   function that it names may be called, and a word that leads to projects
//!   ([`LEADS`]) leaves open what every project is.
//! - Operators: `==`, `!=`, `in`, `!in`, `!`, `&&`, `||`, `?:`, `?.`, `*.`,
//!   `x ? a : b`, `+` and `-` of texts and lists, `+` of numbers, `<<` on a
//!   list, `..` between numbers, `to`, `[ ]`, `as`, and in Kotlin `if` as a
//!   value. A number is a whole one in plain digits.
//! - Values: texts, numbers, `true` and `false`, lists, maps, closures, files,
//!   projects, and the settings. What is done with them is in one function for
//!   each kind:
//!   - [`Run::of_text`]: upper and lower case, `trim`, `capitalize`, what it
//!     starts and ends with, has in it or is equal to, its length, `replace`
//!     of a text, `indexOf`, `substring`, `split`, `tokenize`, `minus`, and in
//!     Kotlin `removePrefix`, `removeSuffix`, `removeSurrounding` of one text
//!     and `substringAfter`, `substringBefore` and the like of one.
//!   - [`Run::of_list`]: copies, `sort` and `unique` without a closure, the
//!     other way round, size, first, last and by its place, `contains`,
//!     `add`, `addAll`, `plus`, `minus`, `join` by one text.
//!   - [`Run::of_map`]: by its key, `put`, `containsKey`, size, and its keys,
//!     values and entries.
//!   - [`Run::with_each`], on lists, maps, files and children: `each`,
//!     `forEach`, `onEach`, with an index too, `collect`, `map`, `findAll`,
//!     `filter`, `filterNot`, `find`, `first`, `single`, `any`, `none`,
//!     `every`, `all`. The last ones end with the element that decides.
//!   - [`Run::of_folder`]: its name, path and parent, `resolve`, whether it is
//!     there where the snapshot has it, and the folders in it, of which there
//!     can be others ([`Run::of_some`]).
//!   - [`Run::of_project`]: `name`, `path`, `projectDir`, `parent`,
//!     `children`, and the name, the folder and the script that it is given.
//!   - [`Run::of_any`]: `with`, `apply`, `also`, `let`, `run`, `tap` and the
//!     like.
//!   - [`Run::of_settings`] and [`Run::of_build`]: `include`, `includeFlat`,
//!     `project`, `findProject`, `file`, `ext`, `settingsEvaluated`.
//!
//!   A call that is not in it has a value that is not known, and changes what
//!   it is called on and what it is given ([`Run::hand_over`]): a list has no
//!   known elements any more, and neither has one that shares them, a closure
//!   is run any number of times, and with a project or the settings in its
//!   hands it can change every project.
//! - Names: a variable where it is in scope, then what the closures around it
//!   are run on, then `ext`. In Kotlin the variables of the script itself come
//!   last. A function in Groovy does not see those.
//! - Calls without a receiver: the functions of the script, those of settings,
//!   and the ones in [`HARMLESS`] and [`OF_OTHERS`], which have nothing to do
//!   with projects. Any other can change every project.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use super::gradle_layout::{ALL, Dir, Given, Layout, Piece, Text, Value as Gives, Which, World};
use super::gradle_tree::{
    Arg, Block, Dot, Expr, Function, Leave, Op, Param, Parts, Piece as Part, Stmt, TYPE, Words,
};

/// Most statements that are run for one build.
pub(super) const MAX_STEPS: usize = 100_000;

/// How deep calls and blocks stand in one another, and scripts that apply one
/// another.
const MAX_DEPTH: usize = 100;
pub(super) const MAX_APPLIED: usize = 8;

/// How often a function is followed that calls itself with something else each
/// time that is not known.
const MAX_WITHIN: usize = 8;

/// Most scripts that are applied.
pub(super) const MAX_READ: usize = 256;

/// How often what may be run any number of times is looked at before nothing
/// is known.
const MAX_PASSES: usize = 6;

/// Most of these for one build, but for the first ones.
const MAX_AGAIN: usize = 2_000;

/// Longest list and longest text.
const MAX_LIST: usize = 20_000;
const MAX_TEXT: usize = 1024;

/// The number of what can be another value each time that it is looked at.
const ANY: u32 = u32::MAX;

/// Words that lead to projects or to the settings.
const LEADS: &[&str] = &[
    "include",
    "includeFlat",
    "rootProject",
    "getRootProject",
    "project",
    "findProject",
    "getProject",
    "children",
    "getChildren",
    "settings",
    "getSettings",
    "this",
    "delegate",
    "owner",
    "projectDir",
    "setProjectDir",
    "buildFileName",
    "setBuildFileName",
    "setName",
    "setProperty",
    "invokeMethod",
    "metaClass",
    "apply",
    "evaluate",
    "Eval",
    "settingsEvaluated",
    "extensions",
];

/// Calls that have nothing to do with projects.
const HARMLESS: &[&str] = &[
    "println",
    "print",
    "printf",
    "enableFeaturePreview",
    "uri",
    "files",
    "hasProperty",
    "check",
    "error",
    "sleep",
    "require",
    "toString",
    "assert",
    "exitProcess",
    "gradlePluginPortal",
    "mavenCentral",
    "mavenLocal",
    "google",
    "Regex",
    "Properties",
    "URI",
    "URL",
    "lazy",
    "emptyList",
    "emptyMap",
    "emptySet",
];

/// Blocks that are run on something else than projects.
const OF_OTHERS: &[&str] = &[
    "pluginManagement",
    "dependencyResolutionManagement",
    "toolchainManagement",
    "buildCache",
    "gradleEnterprise",
    "develocity",
    "micronautBuild",
    "android",
    "kover",
    "reckon",
    "refreshVersions",
    "dependencyAnalysis",
    "gitHooks",
    "nmcpSettings",
    "buildScan",
    "includeBuild",
    "plugins",
    "sourceControl",
    "buildscript",
    "repositories",
    "dependencies",
    "versionCatalogs",
    "catalogs",
];

/// Types of extensions that have nothing to do with projects.
const OF_PLUGINS: &[&str] = &[
    "DevelocityConfiguration",
    "GradleEnterpriseExtension",
    "BuildScanExtension",
    "BuildParametersExtension",
    "KoverSettingsExtension",
    "SettingsExtension",
    "ReckonExtension",
    "MicronautBuildSettingsExtension",
];

/// Collections of files, whose `include` is one of their own.
const OF_FILES: &[&str] = &["fileTree", "copySpec", "zipTree", "tarTree"];

/// The scripts of the snapshot that settings can apply.
pub(super) struct Scripts<'s> {
    /// What the one with this path is.
    pub get: &'s dyn Fn(&str) -> Option<Rc<Layout>>,
    /// Whether there is one with this path.
    pub has: &'s dyn Fn(&str) -> bool,
    /// The path of the one that is a plugin for settings with this name;
    /// `Some(None)`: there are several.
    pub plugin: &'s dyn Fn(&str) -> Option<Option<String>>,
    /// The paths of all of them.
    pub all: &'s BTreeSet<String>,
}

/// That of no snapshot.
static NO_SCRIPTS: BTreeSet<String> = BTreeSet::new();

impl Scripts<'_> {
    pub(super) fn none() -> Scripts<'static> {
        Scripts {
            get: &|_| None,
            has: &|_| false,
            plugin: &|_| None,
            all: &NO_SCRIPTS,
        }
    }
}

/// A value as far as it is known.
#[derive(Debug, Clone)]
enum Value {
    /// A text, and whether it is one of Groovy's with values in it, which is
    /// equal to no `String` in a list.
    Text(Rc<Text>, bool),
    Number(i64),
    Flag(bool),
    Null,
    /// By its place in [`Run::lists`] or [`Run::maps`].
    List(usize),
    Map(usize),
    Entry(Box<Value>, Box<Value>),
    Folder(Dir),
    /// The files in a folder. `true`: folders alone.
    Files(Dir, bool),
    Project(Which),
    /// `children` of a project.
    Children(Which),
    /// By its place in [`Run::picks`].
    Some(usize),
    Closure(Closure),
    Settings,
    /// `gradle`
    Build,
    /// `ext`, that of `gradle` if so.
    Ext(bool),
    /// Something of the settings that no project can be changed by, as a
    /// repository.
    Other,
    /// Something of a plugin, whose calls can do anything.
    Plugin,
    /// As [`Value::Other`], with an `include`, a `project` and the like of its own: files,
    /// and the projects that are made of what the settings say.
    Apart,
    /// A class by its name.
    Class(String),
    Unread(u32),
}

impl Value {
    /// Tell `out` which one it is, and give back whether it stays the same as
    /// long as it is not another one. `None`: it can be another one each time.
    fn mark(&self, out: &mut impl Hasher) -> Option<bool> {
        std::mem::discriminant(self).hash(out);
        match self {
            Value::Text(text, soft) => {
                (text, soft).hash(out);
                (!text.contains(&Piece::Unread(ANY))).then_some(true)
            }
            Value::Number(n) => {
                n.hash(out);
                Some(true)
            }
            Value::Flag(flag) => {
                flag.hash(out);
                Some(true)
            }
            Value::Null
            | Value::Settings
            | Value::Build
            | Value::Other
            | Value::Plugin
            | Value::Apart => Some(true),
            Value::List(at) | Value::Map(at) | Value::Some(at) => {
                at.hash(out);
                Some(false)
            }
            Value::Entry(k, v) => {
                let of = [k.mark(out)?, v.mark(out)?];
                Some(of[0] && of[1])
            }
            Value::Folder(dir) => {
                dir.hash(out);
                Some(true)
            }
            Value::Files(dir, folders) => {
                (dir, folders).hash(out);
                Some(true)
            }
            Value::Project(which) | Value::Children(which) => {
                which.hash(out);
                Some(true)
            }
            Value::Closure(of) => {
                (Rc::as_ptr(&of.of), of.scope).hash(out);
                Some(false)
            }
            Value::Ext(gradle) => {
                gradle.hash(out);
                Some(false)
            }
            Value::Class(name) => {
                name.hash(out);
                Some(true)
            }
            Value::Unread(ANY) => None,
            Value::Unread(one) => {
                one.hash(out);
                Some(true)
            }
        }
    }
}

/// The elements of a list or a map, and where each text is among them once one
/// is asked for.
#[derive(Debug, Clone)]
struct Row<T> {
    all: Vec<T>,
    places: std::cell::OnceCell<Places>,
}

#[derive(Debug, Clone, Default)]
struct Places {
    /// The first place of each text.
    of: HashMap<String, usize>,
    /// Something in it is no plain text.
    others: bool,
}

impl Places {
    fn add(&mut self, text: Option<&str>, at: usize) {
        match text {
            Some(text) => {
                self.of.entry(text.to_string()).or_insert(at);
            }
            None => self.others = true,
        }
    }
}

/// What can be looked for by a text.
trait Keyed {
    /// `None`: it is not known, or is equal to no other text.
    fn key(&self) -> Option<&str>;
}

impl Keyed for Value {
    fn key(&self) -> Option<&str> {
        literal(self).filter(|_| !is_soft(self))
    }
}

impl Keyed for (Value, Value) {
    fn key(&self) -> Option<&str> {
        self.0.key()
    }
}

impl<T: Keyed> Row<T> {
    fn new(all: Vec<T>) -> Row<T> {
        Row {
            all,
            places: std::cell::OnceCell::new(),
        }
    }

    fn places(&self) -> &Places {
        self.places.get_or_init(|| {
            let mut out = Places::default();
            for (at, one) in self.all.iter().enumerate() {
                out.add(one.key(), at);
            }
            out
        })
    }

    /// The first one with this text.
    fn place(&self, text: &str) -> Option<usize> {
        self.places().of.get(text).copied()
    }

    fn push(&mut self, one: T) {
        if let Some(places) = self.places.get_mut() {
            places.add(one.key(), self.all.len());
        }
        self.all.push(one);
    }
}

impl<T> std::ops::Deref for Row<T> {
    type Target = Vec<T>;

    fn deref(&self) -> &Vec<T> {
        &self.all
    }
}

/// A closure or a function, and where it stands.
#[derive(Debug, Clone)]
struct Closure {
    of: Rc<Function>,
    scope: usize,
    at: Rc<Place>,
}

/// The script that a statement stands in.
#[derive(Debug)]
struct Place {
    kotlin: bool,
    /// Its folder.
    folder: String,
}

#[derive(Debug, Clone)]
struct Var {
    value: Value,
    /// Where it is declared.
    born: usize,
}

#[derive(Debug, Default)]
struct Scope {
    around: Option<usize>,
    vars: HashMap<String, Var>,
    functions: Rc<HashMap<String, Vec<Closure>>>,
    /// What the closure is run on.
    on: Option<Value>,
    /// That of a script itself.
    top: bool,
}

/// How statements end.
#[derive(Debug, Default)]
struct Flow {
    /// They are left for certain.
    done: Option<Leave>,
    /// They may be.
    maybe: Vec<Leave>,
    /// The value of the last one.
    value: Option<Value>,
}

/// A list or a map by its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Tied {
    List(usize),
    Map(usize),
}

/// What a loop goes over.
#[derive(Debug, Clone, Default)]
struct Items {
    known: Vec<(Value, Needs)>,
    /// Others that there may be.
    more: Option<Value>,
}

/// What an element needs to be there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Needs {
    Nothing,
    /// This project.
    One(usize),
    /// It is not known.
    Something,
}

impl Items {
    /// Whether it has these elements and no others.
    fn is_known(&self) -> bool {
        self.more.is_none() && self.known.iter().all(|(_, n)| *n == Needs::Nothing)
    }
}

/// Places in [`Run::scopes`], [`Run::lists`] and [`Run::maps`]: how many there
/// are at some time, or the oldest ones that something is done to.
#[derive(Debug, Clone, Copy)]
struct Old {
    scopes: usize,
    lists: usize,
    maps: usize,
}

impl Old {
    const NONE: Old = Old {
        scopes: usize::MAX,
        lists: usize::MAX,
        maps: usize::MAX,
    };
}

/// A step that is not followed any more, as there are too many.
struct Stop;

type Done<T> = Result<T, Stop>;

pub(super) struct Run<'r, 'w> {
    world: &'r mut World<'w>,
    scripts: &'r Scripts<'r>,
    at: Rc<Place>,
    scopes: Vec<Scope>,
    scope: usize,
    lists: Vec<Option<Row<Value>>>,
    maps: Vec<Option<Row<(Value, Value)>>>,
    /// Where each of them is made.
    lists_born: Vec<usize>,
    maps_born: Vec<usize>,
    /// Lists whose elements are not known, and can be projects.
    holds: HashSet<usize>,
    /// Lists that are sets.
    sets: HashSet<usize>,
    /// Lists and maps that have the elements of one another: `map.keySet()`.
    ties: HashMap<Tied, Vec<Tied>>,
    picks: Vec<Items>,
    classes: HashMap<String, Words>,
    /// `ext` of the settings and of `gradle`.
    ext: [HashMap<String, Var>; 2],
    /// What is run when the settings are read.
    late: Vec<(Closure, usize)>,
    /// Functions that are run now with what is not known.
    called: Vec<(*const Function, u64)>,
    /// What functions give back that are being run.
    given: Vec<Vec<Value>>,
    passes: usize,
    /// How many elements were compared one by one since the last step.
    compared: std::cell::Cell<usize>,
    /// How many closures are made that can hold a scope.
    kept: usize,
    steps: usize,
    depth: usize,
    applied: usize,
    within: usize,
    /// How many `try` are around.
    tries: usize,
    /// Numbers of values that are not known, by what they are.
    unread: HashMap<u64, u32>,
    next: u32,
    /// What is done now counts only for a project that is not known, and for
    /// what is made since.
    quiet: Option<Old>,
    /// The oldest ones that are changed in what may be run several times.
    changed: Old,
    /// The plugins that the `plugins` block of the settings has.
    plugins: Option<Vec<String>>,
    /// How a closure leaves what is around the statement that is read.
    left: Flow,
}

/// Run `script` on `world`.
pub(super) fn run(script: &Layout, world: &mut World<'_>, scripts: &Scripts<'_>) {
    let at = Rc::new(Place {
        kotlin: script.kotlin,
        folder: world.root.to_string(),
    });
    let top = Scope {
        on: Some(Value::Settings),
        top: true,
        ..Scope::default()
    };
    let mut run = Run {
        world,
        scripts,
        at,
        scopes: vec![top],
        scope: 0,
        lists: Vec::new(),
        maps: Vec::new(),
        lists_born: Vec::new(),
        maps_born: Vec::new(),
        holds: HashSet::new(),
        sets: HashSet::new(),
        ties: HashMap::new(),
        picks: Vec::new(),
        classes: HashMap::new(),
        ext: Default::default(),
        late: Vec::new(),
        called: Vec::new(),
        given: Vec::new(),
        compared: std::cell::Cell::new(0),
        kept: 0,
        steps: MAX_STEPS,
        passes: MAX_AGAIN,
        depth: 0,
        applied: MAX_READ,
        within: 0,
        tries: 0,
        unread: HashMap::new(),
        next: 0,
        quiet: None,
        changed: Old::NONE,
        plugins: None,
        left: Flow::default(),
    };
    let done = run.script(&script.script).and_then(|()| run.at_the_end());
    if done.is_err() {
        run.world.open_all();
        run.world.lose();
    }
}

impl Run<'_, '_> {
    /// Run the statements of a script.
    fn script(&mut self, block: &Block) -> Done<()> {
        self.functions(block);
        self.block(block).map(|_| ())
    }

    /// What `gradle.settingsEvaluated { ... }` is given.
    fn at_the_end(&mut self) -> Done<()> {
        let mut k = 0;
        while let Some((closure, region)) = self.late.get(k).cloned() {
            k += 1;
            let sure = region == self.world.region;
            if !sure {
                self.world.enter(None);
            }
            let settings = vec![Value::Settings];
            self.call(&closure, settings, Some(Value::Settings), "")?;
            self.world.region = 0;
        }
        Ok(())
    }

    fn step(&mut self) -> Done<()> {
        // Some are as good as a step.
        let more = self.compared.take() / 64;
        self.steps = self.steps.checked_sub(1 + more).ok_or(Stop)?;
        if self.world.is_lost() {
            return Err(Stop);
        }
        Ok(())
    }

    // -------------------------------------------------------- not known

    /// A value that is not known, the same each time that `of` is the same.
    fn unread(&mut self, of: impl Hash) -> Value {
        let mut hasher = std::hash::DefaultHasher::new();
        of.hash(&mut hasher);
        let next = self.next;
        let one = *self.unread.entry(hasher.finish()).or_insert(next);
        self.next += u32::from(one == next);
        Value::Unread(one)
    }

    fn new_unread(&mut self) -> Value {
        self.next += 1;
        Value::Unread(self.next - 1)
    }

    /// What `name` of `on` with `args` is, which only reads: the same for the
    /// same ones.
    fn read_of(&mut self, on: &Value, name: &str, args: &[Value]) -> Value {
        let mut hasher = std::hash::DefaultHasher::new();
        name.hash(&mut hasher);
        // What goes by something that changes does too.
        for value in args.iter().chain([on]) {
            match value.mark(&mut hasher) {
                Some(true) => {}
                Some(false) if name == "each" || name == "part" => {}
                Some(false) => return self.new_unread(),
                None => return Value::Unread(ANY),
            }
        }
        if let Value::Project(_) | Value::Children(_) = on {
            self.world.given.hash(&mut hasher);
        }
        self.unread(hasher.finish())
    }

    /// Something is done with `value` that is not read.
    fn hand_over(&mut self, value: &Value) -> Done<()> {
        match value {
            Value::Text(..)
            | Value::Number(_)
            | Value::Flag(_)
            | Value::Null
            | Value::Folder(_)
            | Value::Files(..)
            | Value::Other
            | Value::Apart
            | Value::Plugin
            | Value::Class(_)
            | Value::Unread(_) => Ok(()),
            Value::Some(_) => {
                let of = self.items(value).unwrap_or_default();
                let of = of.known.into_iter().map(|(v, _)| v).chain(of.more);
                of.collect::<Vec<_>>()
                    .iter()
                    .try_for_each(|v| self.hand_over(v))
            }
            Value::List(list) if self.is_old(value) => {
                let _ = list;
                Ok(())
            }
            Value::Map(_) if self.is_old(value) => Ok(()),
            Value::List(list) => {
                if self.holds.contains(list) {
                    self.open();
                }
                self.untie(value);
                let of = self.lists.get_mut(*list).and_then(Option::take);
                if of.is_some() {
                    self.changed.lists = self.changed.lists.min(*list);
                }
                of.into_iter()
                    .flat_map(|of| of.all)
                    .try_for_each(|v| self.hand_over(&v))
            }
            Value::Map(map) => {
                self.untie(value);
                let of = self.maps.get_mut(*map).and_then(Option::take);
                if of.is_some() {
                    self.changed.maps = self.changed.maps.min(*map);
                }
                let of = of.into_iter().flat_map(|of| of.all);
                of.flat_map(|(k, v)| [k, v])
                    .try_for_each(|v| self.hand_over(&v))
            }
            Value::Entry(k, v) => {
                self.lose_maps()?;
                self.hand_over(k)?;
                self.hand_over(v)
            }
            Value::Closure(closure) => {
                let closure = closure.clone();
                self.sometimes(|run| run.call_with_any(&closure))
            }
            Value::Project(_)
            | Value::Children(_)
            | Value::Settings
            | Value::Build
            | Value::Ext(_) => {
                self.open();
                Ok(())
            }
        }
    }

    /// Two lists or maps have the same elements from now on.
    fn tie(&mut self, a: &Value, b: &Value) {
        if let (Some(a), Some(b)) = (tied(a), tied(b)) {
            self.ties.entry(a).or_default().push(b);
            self.ties.entry(b).or_default().push(a);
        }
    }

    /// `value` changes: what has the same elements has none that are known.
    fn untie(&mut self, value: &Value) {
        let mut next: Vec<Tied> = tied(value).into_iter().collect();
        while let Some(all) = next.pop().and_then(|of| self.ties.remove(&of)) {
            for of in all {
                match of {
                    Tied::List(at) if !self.is_old(&Value::List(at)) => {
                        if let Some(of) = self.lists.get_mut(at) {
                            *of = None;
                        }
                        self.changed.lists = self.changed.lists.min(at);
                    }
                    Tied::Map(at) if !self.is_old(&Value::Map(at)) => {
                        if let Some(of) = self.maps.get_mut(at) {
                            *of = None;
                        }
                        self.changed.maps = self.changed.maps.min(at);
                    }
                    Tied::List(_) | Tied::Map(_) => {}
                }
                next.push(of);
            }
        }
    }

    /// An entry changes, which can be one of any map.
    fn lose_maps(&mut self) -> Done<()> {
        for at in 0..self.maps.len() {
            self.step()?;
            let map = Value::Map(at);
            if !self.is_old(&map) && self.maps.get(at).is_some_and(Option::is_some) {
                self.untie(&map);
                self.maps[at] = None;
                self.changed.maps = self.changed.maps.min(at);
            }
        }
        Ok(())
    }

    /// Any project can be changed, and more can be included.
    fn open(&mut self) {
        if self.quiet.is_some() {
            // The one that is not known.
            let any = Which::Below(":".to_string());
            self.world.give(&any, Given::Name, None);
            self.world.give(&any, Given::Dir, None);
            return;
        }
        self.world.open_all();
        for ext in &mut self.ext {
            ext.clear();
        }
    }

    /// What there is now.
    fn old(&self) -> Old {
        Old {
            scopes: self.scopes.len(),
            lists: self.lists.len(),
            maps: self.maps.len(),
        }
    }

    /// Whether something is of others than the project that counts now.
    fn is_old(&self, value: &Value) -> bool {
        self.quiet.is_some_and(|old| match value {
            Value::List(at) => *at < old.lists,
            Value::Map(at) => *at < old.maps,
            _ => false,
        })
    }

    /// Call `closure` with what is not known.
    fn call_with_any(&mut self, closure: &Closure) -> Done<()> {
        let params = closure.of.params.as_ref().map_or(1, Vec::len);
        let args: Vec<Value> = (0..params.max(1)).map(|_| self.new_any(closure)).collect();
        let on = closure.of.closure.then(|| self.new_any(closure));
        let on = on.filter(|_| !closure.at.kotlin || closure.of.params.is_none());
        self.call(closure, args, on, "")?;
        Ok(())
    }

    /// The same each time that it is called.
    fn new_any(&mut self, closure: &Closure) -> Value {
        self.unread(Rc::as_ptr(&closure.of))
    }

    /// Do what may be done, any number of times.
    fn sometimes(&mut self, mut what: impl FnMut(&mut Self) -> Done<()>) -> Done<()> {
        let before = self.world.region;
        self.world.enter(None);
        let within = self.world.region;
        let mut same = true;
        for pass in 0.. {
            if pass > 0 {
                self.passes = self.passes.checked_sub(1).ok_or(Stop)?;
            }
            if pass == MAX_PASSES {
                // What each variable and list ends as is not known.
                if !same {
                    return Err(Stop);
                }
                self.open();
                break;
            }
            self.world.region = within;
            self.world.again();
            let changes = self.world.changes;
            // What is made in here is made anew each time.
            let old = self.old();
            let before = std::mem::replace(&mut self.changed, Old::NONE);
            what(self)?;
            let changed = self.changed;
            self.changed = Old {
                scopes: changed.scopes.min(before.scopes),
                lists: changed.lists.min(before.lists),
                maps: changed.maps.min(before.maps),
            };
            same = changed.scopes >= old.scopes
                && changed.lists >= old.lists
                && changed.maps >= old.maps;
            if self.world.changes == changes && same {
                break;
            }
        }
        self.world.region = before;
        Ok(())
    }

    /// Something that is not read has these words.
    fn words(&mut self, words: &Words) -> Done<()> {
        let words: BTreeSet<&String> = words.0.iter().collect();
        for word in words {
            if LEADS.contains(&word.as_str()) {
                self.open();
            }
            self.names_scripts(word);
            // What the closures around it are run on can have it.
            let of_a_project = ["name", "children"].contains(&word.as_str());
            if of_a_project && !self.is_with_others() {
                self.open();
            }
            if let Some((scope, _)) = self.variable(word) {
                let value = self.var(scope, word).map(|v| v.value.clone());
                let new = self.new_unread();
                if let Some(value) = value {
                    self.hand_over(&value)?;
                    self.set_var(scope, word, new, false);
                }
            }
            for ext in 0..2 {
                if let Some(var) = self.ext[ext].remove(word).filter(|_| self.quiet.is_none()) {
                    self.hand_over(&var.value)?;
                }
            }
            for f in self.functions_of(word) {
                self.sometimes(|run| run.call_with_any(&f))?;
            }
        }
        Ok(())
    }

    /// `name` is used in a way that is not read.
    fn names_scripts(&mut self, name: &str) {
        if given(name) == Some(Given::Script) {
            self.world.name_scripts();
        }
    }

    /// Whether the innermost closure is run on something else than projects.
    fn is_with_others(&self) -> bool {
        matches!(
            self.receivers().next(),
            Some(Value::Other | Value::Apart | Value::Settings)
        )
    }

    // ------------------------------------------------------------- names

    fn kotlin(&self) -> bool {
        self.at.kotlin
    }

    /// The scopes around, the innermost first.
    fn around(&self) -> impl Iterator<Item = (usize, &Scope)> {
        let mut at = Some(self.scope);
        std::iter::from_fn(move || {
            let k = at?;
            let scope = self.scopes.get(k)?;
            at = scope.around;
            Some((k, scope))
        })
    }

    /// What the closures around are run on, the innermost first.
    fn receivers(&self) -> impl Iterator<Item = &Value> {
        self.around().filter_map(|(_, scope)| scope.on.as_ref())
    }

    /// The scope of the variable that `name` means before all else, and whether
    /// what the closures around are run on comes before it.
    fn variable(&self, name: &str) -> Option<(usize, bool)> {
        let of = |(_, scope): &(usize, &Scope)| scope.vars.contains_key(name);
        let (at, scope) = self.around().find(of)?;
        Some((at, scope.top && self.kotlin()))
    }

    fn var(&self, scope: usize, name: &str) -> Option<&Var> {
        self.scopes.get(scope)?.vars.get(name)
    }

    fn declare(&mut self, name: &str, value: Value) {
        let born = self.world.region;
        if let Some(scope) = self.scopes.get_mut(self.scope) {
            scope.vars.insert(name.to_string(), Var { value, born });
        }
    }

    /// Give a variable another value. `known`: this is the only one that it
    /// has then where it is run for certain.
    fn set_var(&mut self, scope: usize, name: &str, value: Value, known: bool) {
        if self.quiet.is_some_and(|old| scope < old.scopes) {
            return;
        }
        let Some(var) = self.var(scope, name).cloned() else {
            return;
        };
        let sure = known && self.world.covers(var.born);
        let new = if sure {
            value
        } else {
            self.either(&var.value, &value)
        };
        if !self.is_same(&new, &var.value) {
            self.changed.scopes = self.changed.scopes.min(scope);
        }
        if let Some(var) = (self.scopes.get_mut(scope)).and_then(|s| s.vars.get_mut(name)) {
            var.value = new;
        }
    }

    fn set_ext(&mut self, of_gradle: bool, name: &str, value: Value) {
        if self.quiet.is_some() {
            return;
        }
        let k = usize::from(of_gradle);
        let old = self.ext[k].get(name).cloned();
        let region = self.world.region;
        let new = match old {
            Some(old) if !self.world.covers(old.born) => {
                let value = self.either(&old.value, &value);
                self.world.changes += usize::from(!self.is_same(&value, &old.value));
                Var { value, ..old }
            }
            // It can have one from elsewhere.
            None if region != 0 => {
                let value = self.new_unread_of(name);
                Var { value, born: 0 }
            }
            _ => Var {
                value,
                born: region,
            },
        };
        self.ext[k].insert(name.to_string(), new);
    }

    fn new_unread_of(&mut self, name: &str) -> Value {
        self.unread(("name", name))
    }

    /// One of the two.
    fn either(&mut self, a: &Value, b: &Value) -> Value {
        match (a, b) {
            _ if self.is_same(a, b) => a.clone(),
            (Value::Folder(a), Value::Folder(b)) => Value::Folder(a.or(b)),
            _ => Value::Unread(ANY),
        }
    }

    /// Whether they are the same value, and not only equal ones.
    fn is_same(&self, a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Text(a, x), Value::Text(b, y)) => a == b && x == y,
            (Value::Number(a), Value::Number(b)) => a == b,
            (Value::Flag(a), Value::Flag(b)) => a == b,
            (Value::List(a), Value::List(b)) | (Value::Map(a), Value::Map(b)) => a == b,
            (Value::Entry(a, x), Value::Entry(b, y)) => self.is_same(a, b) && self.is_same(x, y),
            (Value::Folder(a), Value::Folder(b)) => a == b,
            (Value::Files(a, x), Value::Files(b, y)) => a == b && x == y,
            (Value::Project(a), Value::Project(b)) | (Value::Children(a), Value::Children(b)) => {
                a == b
            }
            (Value::Closure(a), Value::Closure(b)) => {
                Rc::ptr_eq(&a.of, &b.of) && a.scope == b.scope
            }
            (Value::Ext(a), Value::Ext(b)) => a == b,
            (Value::Some(a), Value::Some(b)) => a == b,
            (Value::Class(a), Value::Class(b)) => a == b,
            (Value::Unread(a), Value::Unread(b)) => a == b,
            (Value::Null, Value::Null)
            | (Value::Settings, Value::Settings)
            | (Value::Build, Value::Build)
            | (Value::Other, Value::Other)
            | (Value::Plugin, Value::Plugin)
            | (Value::Apart, Value::Apart) => true,
            _ => false,
        }
    }

    /// The functions that are called `name` here.
    fn functions_of(&self, name: &str) -> Vec<Closure> {
        let mut around = self.around().map(|(_, scope)| scope);
        let found = around.find_map(|scope| scope.functions.get(name));
        found.cloned().unwrap_or_default()
    }

    /// The functions of a block can be called above of where they stand.
    fn functions(&mut self, block: &Block) {
        for s in block.iter() {
            let Stmt::Function(of) = s else {
                continue;
            };
            let one = Closure {
                of: of.clone(),
                scope: self.scope,
                at: self.at.clone(),
            };
            self.kept += 1;
            if let Some(scope) = self.scopes.get_mut(self.scope) {
                let all = Rc::make_mut(&mut scope.functions);
                let all = all.entry(of.name.clone()).or_default();
                all.push(one);
            }
        }
    }

    // -------------------------------------------------------- statements

    /// Run statements in a scope of their own.
    fn scoped(&mut self, block: &Block, on: Option<Value>) -> Done<Flow> {
        let before = self.scope;
        self.scopes.push(Scope {
            around: Some(before),
            on,
            ..Scope::default()
        });
        self.scope = self.scopes.len() - 1;
        let kept = self.kept;
        self.functions(block);
        let flow = self.block(block);
        self.leave_scope(kept);
        self.scope = before;
        flow
    }

    /// Forget the scope that is left, unless one that is made in it, or a
    /// closure, is still there. `kept`: how many closures there were before.
    fn leave_scope(&mut self, kept: usize) {
        if self.kept == kept && self.scope + 1 == self.scopes.len() {
            self.scopes.pop();
        }
    }

    fn block(&mut self, block: &Block) -> Done<Flow> {
        if self.depth >= MAX_DEPTH {
            self.open();
            return Ok(Flow::default());
        }
        self.depth += 1;
        let region = self.world.region;
        let mut out = Flow::default();
        for s in block.iter() {
            self.step()?;
            let mut one = self.statement(s)?;
            let left = std::mem::take(&mut self.left);
            one.maybe.extend(left.maybe);
            one.done = one.done.or(left.done);
            out.value = one.value;
            if one.done.is_some() {
                out.done = one.done;
                out.maybe.append(&mut one.maybe);
                break;
            }
            if !one.maybe.is_empty() {
                out.maybe.append(&mut one.maybe);
                self.world.enter(None);
            }
        }
        self.world.region = region;
        self.depth -= 1;
        Ok(out)
    }

    fn statement(&mut self, s: &Stmt) -> Done<Flow> {
        let mut out = Flow::default();
        match s {
            Stmt::Nothing | Stmt::Function(_) => {}
            Stmt::Expr(e) => out.value = Some(self.value(e)?),
            Stmt::Let {
                names,
                apart,
                value,
            } => {
                let of = match value {
                    Some(e) => self.value(e)?,
                    None => Value::Null,
                };
                self.name(names, *apart, of);
            }
            Stmt::Set { to, op, value } => {
                let mut new = self.value(value)?;
                if let Some(op) = op {
                    let old = self.value(to)?;
                    new = match op {
                        '+' => self.plus(&old, &new)?,
                        '-' => self.minus(&old, &new),
                        // `*=`, `/=` and `%=`: of numbers.
                        '*' | '/' | '%' => self.new_unread(),
                        _ => return Err(Stop),
                    };
                }
                self.assign(to, new.clone())?;
                out.value = Some(new);
            }
            Stmt::If(cond, then, other) => {
                let empty = Block::default();
                let other = other.as_ref().unwrap_or(&empty);
                return match self.truth_of(cond)? {
                    Some(true) => self.scoped(then, None),
                    Some(false) => self.scoped(other, None),
                    None => self.one_of(then, other),
                };
            }
            Stmt::For {
                names,
                apart,
                of,
                body,
            } => {
                let of = self.value(of)?;
                return self.for_loop(names, *apart, &of, body);
            }
            Stmt::Leave(how, value) => {
                let value = match value {
                    Some(e) => self.value(e)?,
                    None => Value::Null,
                };
                if matches!(how, Leave::Return(_)) {
                    if let Some(given) = self.given.last_mut() {
                        given.push(value);
                    }
                }
                out.done = Some(how.clone());
            }
            Stmt::Sometimes(what, parts) => {
                let throws = usize::from(*what == Parts::Try);
                self.tries += throws;
                let mut left: Vec<Leave> = Vec::new();
                // Which of them are run after which is not known.
                self.sometimes(|run| {
                    for part in parts {
                        let region = run.world.region;
                        run.world.enter(None);
                        let flow = run.scoped(part, None)?;
                        run.world.region = region;
                        left.extend(flow.done);
                        left.extend(flow.maybe);
                    }
                    Ok(())
                })?;
                self.tries -= throws;
                left.retain(|how| match how {
                    Leave::Throw => self.tries > 0,
                    Leave::Break => matches!(what, Parts::When | Parts::Try),
                    Leave::Continue => *what != Parts::Loop,
                    Leave::Return(_) => true,
                });
                left.sort_by_key(|how| format!("{how:?}"));
                left.dedup();
                out.maybe = left;
                out.value = Some(self.new_unread());
            }
            Stmt::Class(name, words) => {
                self.classes.insert(name.clone(), words.clone());
            }
            Stmt::Unread(words) => {
                self.words(words)?;
                out.value = Some(self.new_unread());
            }
        }
        Ok(out)
    }

    /// One of two blocks is run, and which one is not known.
    fn one_of(&mut self, then: &Block, other: &Block) -> Done<Flow> {
        let region = self.world.region;
        let mut flows = Vec::new();
        for block in [then, other] {
            self.world.enter(None);
            flows.push(self.scoped(block, None)?);
            self.world.region = region;
        }
        let mut out = Flow::default();
        let left = flows.iter().filter(|f| f.done.is_some()).count();
        for flow in flows {
            // Where an exception is thrown there is no build at all.
            let done = flow
                .done
                .filter(|how| self.tries > 0 || *how != Leave::Throw);
            out.maybe.extend(flow.maybe);
            if left == 2 && out.done.is_none() {
                out.done = done;
            } else {
                out.maybe.extend(done);
            }
            out.value = match (out.value, flow.value) {
                (None, value) => value,
                (Some(a), b) => Some(self.either(&a, &b.unwrap_or(Value::Null))),
            };
        }
        if left == 2 && out.done.is_none() {
            out.done = Some(Leave::Throw);
        }
        Ok(out)
    }

    /// Give names to a value, or to the parts of it.
    fn name(&mut self, names: &[String], apart: bool, of: Value) {
        if !apart {
            if let [name] = names {
                self.declare(name, of);
            }
            return;
        }
        let parts = self.parts(&of, names.len());
        for (name, part) in names.iter().zip(parts) {
            self.declare(name, part);
        }
    }

    /// The first `n` parts of a value.
    fn parts(&mut self, of: &Value, n: usize) -> Vec<Value> {
        let known: Vec<Value> = match of {
            Value::Entry(k, v) => vec![(**k).clone(), (**v).clone()],
            Value::List(list) => match self.lists.get(*list) {
                Some(Some(all)) => all.iter().take(n).cloned().collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        let mut out: Vec<Value> = known.into_iter().take(n).collect();
        for k in out.len()..n {
            out.push(self.read_of(of, "part", &[Value::Number(k as i64)]));
        }
        out
    }

    fn for_loop(&mut self, names: &[String], apart: bool, of: &Value, body: &Block) -> Done<Flow> {
        self.each(of, &mut |run, value| {
            let before = run.scope;
            run.scopes.push(Scope {
                around: Some(before),
                ..Scope::default()
            });
            run.scope = run.scopes.len() - 1;
            run.name(names, apart, value);
            let flow = run.scoped(body, None);
            run.scope = before;
            let mut flow = flow?;
            flow.maybe.retain(|how| *how != Leave::Continue);
            flow.done = flow.done.filter(|how| *how != Leave::Continue);
            Ok(flow)
        })
    }

    /// Do `what` for each element of `of`. A `break` ends it.
    fn each(
        &mut self,
        of: &Value,
        what: &mut dyn FnMut(&mut Self, Value) -> Done<Flow>,
    ) -> Done<Flow> {
        let mut out = Flow::default();
        let region = self.world.region;
        let items = match self.items(of) {
            Some(items) => items,
            None => {
                let any = match of {
                    // It is not the root project.
                    Value::Children(which) => Value::Project(match which {
                        // Those of one that nothing that is read includes are
                        // not included by it either.
                        Which::Below(_) | Which::Another(_) => which.clone(),
                        Which::Starts(path) => Which::Starts(path.clone()),
                        _ => Which::Starts(ALL.to_string()),
                    }),
                    Value::List(at) if self.holds.contains(at) => {
                        Value::Project(Which::Starts(ALL.to_string()))
                    }
                    of => self.read_of(of, "each", &[]),
                };
                Items {
                    known: Vec::new(),
                    more: Some(any),
                }
            }
        };
        for (value, needs) in items.known {
            self.step()?;
            let around = self.world.region;
            match needs {
                Needs::Nothing => {}
                Needs::One(one) => self.world.enter(Some(one)),
                Needs::Something => self.world.enter(None),
            }
            let flow = what(self, value)?;
            self.world.region = around;
            let left = flow.maybe.iter().any(|how| *how != Leave::Continue);
            out.maybe.extend(flow.maybe);
            match flow.done {
                Some(done) if needs == Needs::Nothing => {
                    out.done = Some(done);
                    break;
                }
                Some(done) => {
                    out.maybe.push(done);
                    self.world.enter(None);
                }
                None if left => self.world.enter(None),
                None => {}
            }
        }
        // `break` ends the loop alone.
        let ended = out.done.is_some();
        out.done = out.done.filter(|how| *how != Leave::Break);
        // Those that are not known come in between.
        if let Some(value) = items.more.filter(|_| !ended) {
            let quiet = self.quiet;
            // Where all that is included is read there is no such project, but
            // for one that a plugin may include.
            let is_none = matches!(value, Value::Project(Which::Below(_))) && !self.world.open;
            if is_none && quiet.is_none() {
                self.quiet = Some(self.old());
            }
            let mut left = Vec::new();
            self.sometimes(|run| {
                let flow = what(run, value.clone())?;
                left.extend(flow.done);
                left.extend(flow.maybe);
                Ok(())
            })?;
            if self.quiet.is_none() {
                out.maybe.extend(left);
            }
            self.quiet = quiet;
        }
        self.world.region = region;
        out.maybe
            .retain(|how| *how != Leave::Break && *how != Leave::Continue);
        out.maybe.sort_by_key(|how| format!("{how:?}"));
        out.maybe.dedup();
        Ok(out)
    }

    /// The elements of a value. `None`: they are not known.
    fn items(&mut self, of: &Value) -> Option<Items> {
        let sure = |value| (value, Needs::Nothing);
        let mut out = Items::default();
        match of {
            Value::List(list) => {
                let all = self.lists.get(*list)?.as_ref()?.all.clone();
                out.known = all.into_iter().map(sure).collect();
            }
            Value::Map(map) => {
                let all = self.maps.get(*map)?.as_ref()?.all.clone();
                let entry = |(k, v)| Value::Entry(Box::new(k), Box::new(v));
                out.known = all.into_iter().map(entry).map(sure).collect();
            }
            Value::Children(which) => {
                let path = match which {
                    Which::Root => ":".to_string(),
                    which => self.world.one(which)?.at.clone()?,
                };
                let all = self.world.below(which).into_iter();
                out.known = all
                    .map(|(one, sure)| {
                        let needs = if sure {
                            Needs::Nothing
                        } else {
                            Needs::One(one)
                        };
                        (Value::Project(Which::One(one)), needs)
                    })
                    .collect();
                out.more = Some(Value::Project(Which::Below(path)));
            }
            Value::Files(dir, _) => {
                let root = dir.whole()?;
                // Those that have a script of a project in them.
                let mut names: BTreeSet<String> = BTreeSet::new();
                let below = if root.is_empty() {
                    String::new()
                } else {
                    format!("{root}/")
                };
                let folders = self.world.folders;
                let all = folders.range(below.clone()..);
                for dir in all.map_while(|dir| dir.strip_prefix(&below)) {
                    let name = dir.split('/').next().unwrap_or_default();
                    if !name.is_empty() {
                        names.insert(name.to_string());
                    }
                }
                // And those with a script of another name.
                let all = self.scripts.all.range(below.clone()..);
                for path in all.map_while(|path| path.strip_prefix(&below)) {
                    if let Some((name, _)) = path.split_once('/') {
                        names.insert(name.to_string());
                    }
                }
                let folder = |name: &String| Value::Folder(Dir::Is(format!("{below}{name}")));
                out.known = names.iter().map(folder).map(sure).collect();
                out.more = Some(Value::Folder(Dir::Starts(below)));
            }
            Value::Some(at) => return self.picks.get(*at).cloned(),
            Value::Null => {}
            Value::Text(..)
            | Value::Number(_)
            | Value::Flag(_)
            | Value::Entry(..)
            | Value::Folder(_)
            | Value::Project(_)
            | Value::Closure(_)
            | Value::Settings
            | Value::Build
            | Value::Ext(_)
            | Value::Other
            | Value::Apart
            | Value::Plugin
            | Value::Class(_)
            | Value::Unread(_) => return None,
        }
        Some(out)
    }

    // ------------------------------------------------------- assignments

    fn assign(&mut self, to: &Expr, value: Value) -> Done<()> {
        match to {
            Expr::Name(name) => self.assign_name(name, value),
            Expr::Member(of, _, name) => {
                let on = self.value(of)?;
                self.assign_member(&on, name, value)
            }
            Expr::Index(of, at) => {
                let on = self.value(of)?;
                let [at] = &at[..] else {
                    return self.hand_over(&on);
                };
                let at = self.value(at)?;
                match (&on, literal(&at)) {
                    (Value::Map(_), _) => self.put(&on, at, value),
                    (Value::Ext(gradle), Some(name)) => {
                        let name = name.to_string();
                        self.set_ext(*gradle, &name, value);
                        Ok(())
                    }
                    (Value::Project(_) | Value::Settings | Value::Unread(_), Some(name)) => {
                        let name = name.to_string();
                        self.assign_member(&on, &name, value)
                    }
                    (Value::Other | Value::Apart, _) => Ok(()),
                    _ => {
                        self.hand_over(&on)?;
                        self.hand_over(&value)
                    }
                }
            }
            _ => Err(Stop),
        }
    }

    fn assign_name(&mut self, name: &str, value: Value) -> Done<()> {
        let var = self.variable(name);
        if let Some((scope, false)) = var {
            self.set_var(scope, name, value, true);
            return Ok(());
        }
        let on: Vec<Value> = self.receivers().cloned().collect();
        // Whether none of them can have a property of this name.
        let mut sure = true;
        for on in on {
            match &on {
                Value::Project(_) if given(name).is_some() => {
                    return self.assign_member(&on, name, value);
                }
                // It can have such a property or not.
                Value::Unread(_) if given(name).is_some() && var.is_none() => {
                    return self.assign_member(&on, name, value);
                }
                Value::Apart => return Ok(()),
                // One of its own, unless `ext` has it.
                Value::Other if given(name) == Some(Given::Name) => return Ok(()),
                Value::Other if var.is_none() && !self.ext[0].contains_key(name) => return Ok(()),
                Value::Ext(gradle) => {
                    self.set_ext(*gradle, name, value);
                    return Ok(());
                }
                Value::Project(_) | Value::Settings | Value::Text(..) | Value::Folder(_) => {}
                _ => sure = false,
            }
        }
        if let Some((scope, _)) = var {
            self.set_var(scope, name, value, sure);
            return Ok(());
        }
        // Of something else around it, or one of the settings.
        self.set_ext(false, name, value);
        Ok(())
    }

    fn assign_member(&mut self, on: &Value, name: &str, value: Value) -> Done<()> {
        match on {
            Value::Project(which) => match given(name) {
                Some(what) => {
                    let which = which.clone();
                    self.give(&which, what, &value);
                    Ok(())
                }
                None => {
                    self.hand_over(on)?;
                    self.hand_over(&value)
                }
            },
            // One of them can be a project.
            Value::Unread(_) => {
                if let Some(what) = given(name) {
                    self.give(&Which::Any, what, &value);
                }
                self.hand_over(&value)
            }
            Value::Map(_) => self.put(on, text(name), value),
            Value::Ext(gradle) => {
                self.set_ext(*gradle, name, value);
                Ok(())
            }
            Value::Other | Value::Apart | Value::Class(_) => self.hand_over(&value),
            _ => {
                self.names_scripts(name);
                self.hand_over(on)?;
                self.hand_over(&value)
            }
        }
    }

    fn give(&mut self, which: &Which, what: Given, value: &Value) {
        let below;
        let which = match which {
            Which::Root | Which::One(_) | Which::Path(_) if self.quiet.is_some() => return,
            // Of the one that is not known.
            // There is none, so there is no script of it.
            _ if self.quiet.is_some() && what == Given::Script => return,
            Which::Starts(path) if self.quiet.is_some() => {
                below = Which::Below(path.clone());
                &below
            }
            Which::Any if self.quiet.is_some() => {
                below = Which::Below(":".to_string());
                &below
            }
            which => which,
        };
        match (what, value) {
            (Given::Dir, Value::Folder(dir)) => self.world.give(which, what, Some(Gives::Dir(dir))),
            (Given::Name | Given::Script, value) => {
                let name = literal(value).map(str::to_string);
                let name = name.as_deref().filter(|n| !n.is_empty());
                self.world.give(which, what, name.map(Gives::Name));
            }
            (Given::Dir, _) => self.world.give(which, what, None),
        }
    }

    /// Put a value in a map.
    fn put(&mut self, map: &Value, key: Value, value: Value) -> Done<()> {
        let Value::Map(at) = map else {
            return self.hand_over(map);
        };
        if self.is_old(map) {
            return Ok(());
        }
        self.untie(map);
        let sure = self.is_sure(map) && literal(&key).is_some() && !is_soft(&key);
        let Some(Some(of)) = self.maps.get_mut(*at).filter(|_| sure) else {
            self.hand_over(map)?;
            return self.hand_over(&value);
        };
        let place = literal(&key).and_then(|key| of.place(key));
        match place.and_then(|at| of.all.get_mut(at)) {
            Some((_, old)) => *old = value,
            None => of.push((key, value)),
        }
        Ok(())
    }

    // ------------------------------------------------------- expressions

    /// Whether a condition holds. `None`: that is not known.
    fn truth_of(&mut self, e: &Expr) -> Done<Option<bool>> {
        let value = self.value(e)?;
        Ok(self.truth(&value))
    }

    fn truth(&self, value: &Value) -> Option<bool> {
        match value {
            Value::Flag(flag) => Some(*flag),
            // Only Groovy asks that of anything else.
            _ if self.kotlin() => None,
            Value::Null => Some(false),
            Value::Number(n) => Some(*n != 0),
            Value::Text(text, _) => match &text[..] {
                [] => Some(false),
                all => {
                    let some = |p: &Piece| matches!(p, Piece::Text(t) if !t.is_empty());
                    all.iter().any(some).then_some(true)
                }
            },
            Value::List(list) => Some(!self.lists.get(*list)?.as_ref()?.is_empty()),
            Value::Map(map) => Some(!self.maps.get(*map)?.as_ref()?.is_empty()),
            Value::Project(Which::Root | Which::One(_) | Which::Below(_)) => Some(true),
            Value::Closure(_) | Value::Settings | Value::Build | Value::Folder(_) => Some(true),
            Value::Entry(..)
            | Value::Files(..)
            | Value::Project(_)
            | Value::Children(_)
            | Value::Some(_)
            | Value::Ext(_)
            | Value::Other
            | Value::Apart
            | Value::Plugin
            | Value::Class(_)
            | Value::Unread(_) => None,
        }
    }

    fn value(&mut self, e: &Expr) -> Done<Value> {
        if self.depth >= MAX_DEPTH {
            self.open();
            return Ok(Value::Unread(ANY));
        }
        self.depth += 1;
        let value = self.value_of(e);
        self.depth -= 1;
        value
    }

    fn value_of(&mut self, e: &Expr) -> Done<Value> {
        Ok(match e {
            Expr::Text(parts, filled) => self.filled(parts, *filled)?,
            Expr::Number(n) => Value::Number(*n),
            Expr::Flag(flag) => Value::Flag(*flag),
            Expr::Null => Value::Null,
            Expr::Name(name) => self.name_of(name)?,
            Expr::List(all) => {
                let all = self.arguments(all)?;
                match all {
                    Some(all) => self.list(all),
                    None => self.new_unread(),
                }
            }
            Expr::Map(all) => {
                let mut out: Vec<(Value, Value)> = Vec::new();
                for (k, v) in all {
                    let k = self.value(k)?;
                    out.push((k, self.value(v)?));
                }
                self.map(out)
            }
            Expr::Closure(of) => {
                self.kept += 1;
                Value::Closure(Closure {
                    of: of.clone(),
                    scope: self.scope,
                    at: self.at.clone(),
                })
            }
            Expr::Member(of, dot, name) => {
                let on = self.value(of)?;
                self.member(&on, *dot, name)?
            }
            Expr::Call(None, name, args) => self.bare_call(name, args)?,
            // In Groovy that is the script, and not the settings.
            Expr::Call(Some((of, _)), name, args)
                if matches!(&**of, Expr::Name(n) if n == "this") && !self.kotlin() =>
            {
                self.settings_call(name, args, false)?
            }
            Expr::Call(Some((of, dot)), name, args) => {
                let on = self.value(of)?;
                self.call_on(&on, *dot, name, args)?
            }
            Expr::Invoke(of, args) => {
                let on = self.value(of)?;
                self.call_on(&on, Dot::Plain, "call", args)?
            }
            Expr::Index(of, at) => {
                let on = self.value(of)?;
                let mut all = Vec::new();
                for at in at {
                    all.push(self.value(at)?);
                }
                match &all[..] {
                    [at] => self.element(&on, at),
                    _ => self.read_of(&on, "[]", &all),
                }
            }
            Expr::Not(of) => match self.truth_of(of)? {
                Some(is) => Value::Flag(!is),
                None => {
                    let of = self.value(of)?;
                    self.read_of(&of, "!", &[])
                }
            },
            Expr::Two(op, a, b) => self.two(*op, a, b)?,
            Expr::Choice(cond, a, b) => match self.truth_of(cond)? {
                Some(true) => self.value(a)?,
                Some(false) => self.value(b)?,
                None => {
                    let a = self.maybe(a)?;
                    let b = self.maybe(b)?;
                    self.either(&a, &b)
                }
            },
            Expr::As(of, to) => {
                let of = self.value(of)?;
                self.cast(of, to)
            }
            Expr::New(name, args) => self.new_one(name, args)?,
            Expr::Handle(name) => self.handle(name),
            Expr::HandleOf(of, name) => {
                let on = self.value(of)?;
                match on {
                    Value::Settings => self.handle(name),
                    Value::Ext(gradle) => {
                        // Any of them can be given a value.
                        self.ext[usize::from(gradle)].clear();
                        self.new_unread()
                    }
                    on => {
                        self.hand_over(&on)?;
                        self.new_unread()
                    }
                }
            }
            Expr::Do(one) => {
                let flow = self.statement(one)?;
                let value = flow.value.unwrap_or(Value::Null);
                self.left.maybe.extend(flow.maybe);
                self.left.done = self.left.done.take().or(flow.done);
                value
            }
            Expr::Of(all) => {
                for e in all {
                    let value = self.value(e)?;
                    // `val x by lazy { ... }`
                    if matches!(value, Value::Closure(_)) {
                        self.hand_over(&value)?;
                    }
                }
                self.new_unread()
            }
            Expr::Unread(words) => {
                self.words(words)?;
                self.new_unread()
            }
        })
    }

    /// The value of an expression that may not be worked out.
    fn maybe(&mut self, e: &Expr) -> Done<Value> {
        let region = self.world.region;
        self.world.enter(None);
        let before = std::mem::take(&mut self.left);
        let value = self.value(e);
        self.world.region = region;
        // What it leaves it may leave.
        let mut left = std::mem::replace(&mut self.left, before);
        if self.tries == 0 {
            left.done = left.done.filter(|how| *how != Leave::Throw);
        }
        self.left.maybe.extend(left.maybe);
        self.left.maybe.extend(left.done);
        value
    }

    fn list(&mut self, all: Vec<Value>) -> Value {
        let known = all.len() <= MAX_LIST;
        self.lists.push(known.then(|| Row::new(all)));
        self.lists_born.push(self.world.region);
        Value::List(self.lists.len() - 1)
    }

    fn map(&mut self, all: Vec<(Value, Value)>) -> Value {
        let mut out: Vec<(Value, Value)> = Vec::new();
        let mut places: HashMap<String, usize> = HashMap::new();
        let mut known = true;
        for (k, v) in all {
            let Some(name) = literal(&k).filter(|_| !is_soft(&k)).map(str::to_string) else {
                // It is not known which of them it is the same as.
                known = false;
                break;
            };
            match places.get(&name).and_then(|at| out.get_mut(*at)) {
                Some(old) => old.1 = v,
                None => {
                    places.insert(name, out.len());
                    out.push((k, v));
                }
            }
        }
        self.maps.push(known.then(|| Row::new(out)));
        self.maps_born.push(self.world.region);
        Value::Map(self.maps.len() - 1)
    }

    /// The values of arguments or elements. `None`: how many there are is not
    /// known.
    fn arguments(&mut self, args: &[Arg]) -> Done<Option<Vec<Value>>> {
        let mut out = Vec::new();
        let mut known = true;
        for arg in args {
            let value = self.value(&arg.value)?;
            if !arg.spread {
                out.push(value);
                continue;
            }
            match self.items(&value).filter(Items::is_known) {
                Some(all) => out.extend(all.known.into_iter().map(|(v, _)| v)),
                None => known = false,
            }
        }
        Ok(known.then_some(out))
    }

    /// The text that its parts make.
    fn filled(&mut self, parts: &[Part], filled: bool) -> Done<Value> {
        let mut out = Text::new();
        for part in parts {
            match part {
                Part::Text(text) => add(&mut out, Piece::Text(text.clone())),
                Part::Of(e) => {
                    let value = self.value(e)?;
                    let of = self.as_text(&value);
                    of.into_iter().for_each(|piece| add(&mut out, piece));
                }
            }
        }
        Ok(Value::Text(Rc::new(out), filled && !self.kotlin()))
    }

    /// What a value is in a text.
    fn as_text(&mut self, value: &Value) -> Text {
        match value {
            Value::Text(text, _) => (**text).clone(),
            Value::Number(n) => vec![Piece::Text(n.to_string())],
            Value::Flag(flag) => vec![Piece::Text(flag.to_string())],
            Value::Null => vec![Piece::Text("null".to_string())],
            Value::Folder(dir) if dir.whole().is_some() => {
                vec![Piece::Folder(dir.whole().unwrap_or_default().to_string())]
            }
            Value::Unread(n) => vec![Piece::Unread(*n)],
            other => match self.read_of(other, "toString", &[]) {
                Value::Unread(n) => vec![Piece::Unread(n)],
                _ => Vec::new(),
            },
        }
    }

    fn two(&mut self, op: Op, a: &Expr, b: &Expr) -> Done<Value> {
        let left = self.value(a)?;
        match op {
            Op::And | Op::Or => {
                let ends = op == Op::Or;
                let known = self.truth(&left);
                if known == Some(ends) {
                    return Ok(Value::Flag(ends));
                }
                let right = if known.is_some() {
                    self.value(b)?
                } else {
                    self.maybe(b)?
                };
                let right_is = self.truth(&right);
                return Ok(match (known, right_is) {
                    (_, Some(is)) if is == ends => Value::Flag(ends),
                    (Some(_), Some(is)) => Value::Flag(is),
                    _ => self.read_of(&left, &format!("{op:?}"), &[right]),
                });
            }
            Op::Else => {
                let is = if self.kotlin() {
                    is_null(&left).map(|is| !is)
                } else {
                    self.truth(&left)
                };
                return match is {
                    Some(true) => Ok(left),
                    Some(false) => self.value(b),
                    None => {
                        let right = self.maybe(b)?;
                        let _ = self.either(&left, &right);
                        Ok(self.read_of(&left, "?:", &[right]))
                    }
                };
            }
            _ => {}
        }
        let right = self.value(b)?;
        let flag = |run: &mut Self, is: Option<bool>| match is {
            Some(is) => Value::Flag(is),
            None => run.read_of(&left, &format!("{op:?}"), std::slice::from_ref(&right)),
        };
        Ok(match op {
            Op::Is => {
                let is = self.equal(&left, &right);
                flag(self, is)
            }
            Op::IsNot => {
                let is = self.equal(&left, &right).map(|is| !is);
                flag(self, is)
            }
            Op::In => {
                let is = self.contains(&right, &left);
                flag(self, is)
            }
            Op::NotIn => {
                let is = self.contains(&right, &left).map(|is| !is);
                flag(self, is)
            }
            Op::Plus => self.plus(&left, &right)?,
            Op::Minus => self.minus(&left, &right),
            Op::Push => match &left {
                Value::List(_) => {
                    self.push(&left, right)?;
                    left
                }
                _ => {
                    self.hand_over(&left)?;
                    self.hand_over(&right)?;
                    self.new_unread()
                }
            },
            Op::To => Value::Entry(Box::new(left), Box::new(right)),
            Op::Range => match (&left, &right) {
                (Value::Number(a), Value::Number(b)) if a <= b && b - a < 1000 => {
                    let all = (*a..=*b).map(Value::Number).collect();
                    self.list(all)
                }
                _ => self.new_unread(),
            },
            Op::Reads => self.read_of(&left, "op", &[right]),
            Op::And | Op::Or | Op::Else => return Err(Stop),
        })
    }

    /// Whether `==` holds of them.
    fn equal(&self, a: &Value, b: &Value) -> Option<bool> {
        match (a, b) {
            (Value::Text(a, x), Value::Text(b, y)) => {
                if a == b && (x == y || !self.kotlin()) {
                    return Some(true);
                }
                same_text(a, b)
            }
            (Value::Number(a), Value::Number(b)) => Some(a == b),
            (Value::Flag(a), Value::Flag(b)) => Some(a == b),
            (Value::Null, other) | (other, Value::Null) => is_null(other),
            (Value::Project(a), Value::Project(b)) => match (a, b) {
                (Which::Root | Which::One(_), Which::Root | Which::One(_)) => Some(a == b),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether a list, a map or a text has `one` in it.
    fn contains(&self, all: &Value, one: &Value) -> Option<bool> {
        // A text with values in it is not equal to one without.
        if is_soft(one) {
            return None;
        }
        match all {
            Value::List(list) => {
                let all = self.lists.get(*list)?.as_ref()?;
                if let Some(text) = one.key().filter(|_| !all.places().others) {
                    return Some(all.place(text).is_some());
                }
                // What is not a text is compared with each of them.
                self.compared.set(self.compared.get() + all.len());
                if all.iter().any(is_soft) {
                    return None;
                }
                let mut known = Some(false);
                for is in all.iter().map(|each| self.equal(each, one)) {
                    match is {
                        Some(true) => return Some(true),
                        Some(false) => {}
                        None => known = None,
                    }
                }
                known
            }
            Value::Map(map) => {
                let all = self.maps.get(*map)?.as_ref()?;
                let one = literal(one)?;
                Some(all.place(one).is_some())
            }
            _ => None,
        }
    }

    fn plus(&mut self, a: &Value, b: &Value) -> Done<Value> {
        Ok(match (a, b) {
            (Value::Text(text, soft), b) => {
                let mut out = (**text).clone();
                let more = self.as_text(b);
                more.into_iter().for_each(|piece| add(&mut out, piece));
                let soft = *soft || is_soft(b);
                if length(&out) > MAX_TEXT {
                    return Ok(self.new_unread());
                }
                Value::Text(Rc::new(out), soft)
            }
            (Value::Number(a), Value::Number(b)) => match a.checked_add(*b) {
                Some(n) => Value::Number(n),
                None => self.new_unread(),
            },
            (Value::List(_), b) => {
                let first = self.items(a);
                let more = match b {
                    Value::List(_) => self.items(b),
                    Value::Text(..)
                    | Value::Number(_)
                    | Value::Flag(_)
                    | Value::Folder(_)
                    | Value::Project(_) => Some(Items {
                        known: vec![(b.clone(), Needs::Nothing)],
                        more: None,
                    }),
                    _ => None,
                };
                match first.zip(more) {
                    Some((first, more)) => {
                        let all = first.known.into_iter().chain(more.known);
                        let all = all.map(|(v, _)| v).collect();
                        self.list(all)
                    }
                    None => {
                        self.hand_over(b)?;
                        self.read_of(a, "+", std::slice::from_ref(b))
                    }
                }
            }
            (Value::Map(_), Value::Map(_)) => match self.items(a).zip(self.items(b)) {
                Some((a, b)) => {
                    let all = a.known.into_iter().chain(b.known);
                    let all = all.filter_map(|(v, _)| match v {
                        Value::Entry(k, v) => Some((*k, *v)),
                        _ => None,
                    });
                    let all = all.collect();
                    self.map(all)
                }
                None => self.new_unread(),
            },
            // What is not known can keep it, or can be a list of it.
            (a, b) => {
                let text = matches!(b, Value::Text(..));
                if !text {
                    self.hand_over(b)?;
                }
                self.read_of(a, "+", std::slice::from_ref(b))
            }
        })
    }

    fn minus(&mut self, a: &Value, b: &Value) -> Value {
        match (a, b) {
            (Value::Number(x), Value::Number(y)) => {
                x.checked_sub(*y).map_or(Value::Unread(ANY), Value::Number)
            }
            // The first of them is taken out.
            (Value::Text(..), Value::Text(..)) if !self.kotlin() => {
                match literal(a).zip(literal(b)) {
                    Some((x, y)) => text(&x.replacen(y, "", 1)),
                    None => self.read_of(a, "-", std::slice::from_ref(b)),
                }
            }
            (Value::List(_), Value::List(_) | Value::Text(..)) => {
                let Some(all) = self.items(a) else {
                    return self.new_unread();
                };
                let out = match b {
                    Value::List(_) => self.items(b).map(|i| i.known),
                    b => Some(vec![(b.clone(), Needs::Nothing)]),
                };
                let of = out.map(|out| out.into_iter().map(|(v, _)| v).collect());
                let Some(of) = of.map(|of: Vec<Value>| self.list(of)) else {
                    return self.new_unread();
                };
                // In Kotlin one text takes out the first that is equal to it.
                let one = self.kotlin() && matches!(b, Value::Text(..));
                let mut out = false;
                let mut left = Vec::new();
                for (value, _) in all.known {
                    match self.contains(&of, &value) {
                        Some(true) if one && out => left.push(value),
                        Some(true) => out = true,
                        Some(false) => left.push(value),
                        None => return self.new_unread(),
                    }
                }
                self.list(left)
            }
            (a, b) => self.read_of(a, "-", std::slice::from_ref(b)),
        }
    }

    /// `list << x`
    fn push(&mut self, list: &Value, value: Value) -> Done<()> {
        let mut sure = self.is_sure(list);
        if let Value::List(at) = list
            && self.sets.contains(at)
        {
            match self.contains(list, &value) {
                Some(true) => return Ok(()),
                Some(false) => {}
                None => sure = false,
            }
        }
        if !self.is_old(list) {
            self.untie(list);
        }
        if let Value::List(at) = list
            && let Some(Some(all)) = self.lists.get_mut(*at).filter(|_| sure)
            && all.len() < MAX_LIST
        {
            all.push(value);
            return Ok(());
        }
        if self.is_old(list) {
            return Ok(());
        }
        let Value::List(at) = list else {
            self.hand_over(list)?;
            return self.hand_over(&value);
        };
        // What it has now is not known.
        let had = self.lists.get_mut(*at).and_then(Option::take);
        if had.is_some() {
            self.changed.lists = self.changed.lists.min(*at);
        }
        let mut all = had.into_iter().flat_map(|of| of.all).chain([value]);
        if all.any(|value| is_a_project(&value)) {
            if self.holds.insert(*at) {
                self.changed.lists = self.changed.lists.min(*at);
            }
        }
        Ok(())
    }

    /// Whether a list or a map is there only where this is run, and is none of
    /// others.
    fn is_sure(&self, value: &Value) -> bool {
        let born = match value {
            Value::List(at) => self.lists_born.get(*at),
            Value::Map(at) => self.maps_born.get(*at),
            _ => None,
        };
        !self.is_old(value) && born.is_some_and(|born| self.world.covers(*born))
    }

    /// `of as To`
    fn cast(&mut self, of: Value, to: &str) -> Value {
        match (&of, to) {
            (Value::Text(..), "File") => match self.path(&of, "") {
                Some(dir) => Value::Folder(dir),
                None => self.new_unread(),
            },
            (Value::Text(text, _), "String") => Value::Text(text.clone(), false),
            (Value::List(_), "String[]" | "List" | "List<String>" | "ArrayList") => of,
            (Value::List(_), "Set" | "Set<String>" | "LinkedHashSet") => {
                // One that is a set already stays the same.
                let set = self.distinct(&of);
                self.tie(&of, &set);
                set
            }
            _ => self.read_of(&of, to, &[]),
        }
    }

    /// A list without those that are in it before.
    fn distinct(&mut self, of: &Value) -> Value {
        let Some(all) = self.items(of) else {
            return self.new_unread();
        };
        let all: Vec<Value> = all.known.into_iter().map(|(v, _)| v).collect();
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for value in all {
            match literal(&value).filter(|_| !is_soft(&value)) {
                Some(text) => {
                    if seen.insert(text.to_string()) {
                        out.push(value);
                    }
                }
                None => return self.new_unread(),
            }
        }
        let out = self.list(out);
        if let Value::List(at) = out {
            self.sets.insert(at);
        }
        out
    }

    /// `::f`, `this.&f`
    fn handle(&mut self, name: &str) -> Value {
        let own = self.functions_of(name);
        match &own[..] {
            [one] => Value::Closure(one.clone()),
            [] if ["include", "includeFlat"].contains(&name) => {
                // `{ include(it) }`
                let it = Expr::Name("it".to_string());
                let arg = Arg {
                    name: None,
                    spread: false,
                    value: it,
                };
                let of = Function {
                    name: String::new(),
                    closure: true,
                    params: None,
                    extends: false,
                    body: Rc::new(vec![Stmt::Expr(Expr::Call(
                        None,
                        name.to_string(),
                        vec![arg],
                    ))]),
                    short: false,
                    getter: false,
                };
                Value::Closure(Closure {
                    of: Rc::new(of),
                    scope: 0,
                    at: self.at.clone(),
                })
            }
            _ => {
                if LEADS.contains(&name) {
                    self.open();
                }
                self.new_unread()
            }
        }
    }

    fn new_one(&mut self, name: &str, args: &[Arg]) -> Done<Value> {
        let args = self.arguments(args)?.unwrap_or_default();
        if ["File", "java.io.File"].contains(&name) {
            return Ok(self.new_file(&args));
        }
        self.class(name);
        for arg in &args {
            self.hand_over(arg)?;
        }
        Ok(self.new_unread())
    }

    /// `new File(a, "b")`
    fn new_file(&mut self, args: &[Value]) -> Value {
        let dir = match args {
            [Value::Folder(dir)] => Some(dir.clone()),
            [path] => self.path(path, ""),
            [Value::Folder(dir), Value::Text(path, _)] => Some(inside(dir, path)),
            [Value::Text(..), Value::Text(path, _)] => {
                let dir = args.first().and_then(|dir| self.path(dir, ""));
                dir.map(|dir| inside(&dir, path))
            }
            _ => None,
        };
        Value::Folder(dir.unwrap_or_else(Dir::any))
    }

    /// The folder that a value names. `from`: where a path counts from.
    fn path(&self, value: &Value, from: &str) -> Option<Dir> {
        let from = if from.is_empty() {
            self.world.root
        } else {
            from
        };
        match value {
            Value::Folder(dir) => Some(dir.clone()),
            Value::Text(text, _) => Some(Dir::Is(from.to_string()).at(text)),
            _ => None,
        }
    }

    // ------------------------------------------------------------- names

    fn name_of(&mut self, name: &str) -> Done<Value> {
        let var = self.variable(name);
        if let Some((scope, false)) = var {
            return Ok(self
                .var(scope, name)
                .map_or(Value::Null, |v| v.value.clone()));
        }
        if name == "this" && self.kotlin() || name == "delegate" && !self.kotlin() {
            let on = self.receivers().next().cloned();
            return Ok(on.unwrap_or(Value::Settings));
        }
        if name == "this" || (name == "owner" && !self.kotlin()) {
            return Ok(Value::Settings);
        }
        let on: Vec<Value> = self.receivers().cloned().collect();
        for on in on {
            let found = match &on {
                Value::Project(_) if OF_A_PROJECT.contains(&name) => {
                    Some(self.member(&on, Dot::Plain, name)?)
                }
                Value::Settings if var.is_none() => self.of_the_settings(name),
                Value::Ext(gradle) => {
                    let of = self.ext[usize::from(*gradle)].get(name);
                    of.map(|var| var.value.clone())
                }
                // It can have such a property, and comes first.
                Value::Unread(_) if given(name).is_some() || name == "children" => {
                    Some(self.read_of(&on, name, &[]))
                }
                Value::Other if name == "name" => Some(Value::Other),
                Value::Apart if var.is_none() && !self.ext[0].contains_key(name) => {
                    Some(Value::Apart)
                }
                _ => None,
            };
            if let Some(found) = found {
                return Ok(found);
            }
        }
        if let Some((scope, _)) = var {
            return Ok(self
                .var(scope, name)
                .map_or(Value::Null, |v| v.value.clone()));
        }
        if let Some(var) = self.ext[0].get(name) {
            return Ok(var.value.clone());
        }
        if name.starts_with(char::is_uppercase) {
            self.class(name);
            return Ok(Value::Class(name.to_string()));
        }
        if let Some(value) = self.getter(None, name)? {
            return Ok(value);
        }
        // It has one of its own, or there is none that is known.
        const OF_THEM: &[&str] = &["repositories", "plugins", "resolutionStrategy", "requested"];
        if matches!(self.receivers().next(), Some(Value::Other)) && OF_THEM.contains(&name) {
            return Ok(Value::Other);
        }
        Ok(self.new_unread_of(name))
    }

    /// A class is used, which can do anything with what it can see: in a
    /// script it sees the settings, or gets them when a plugin is applied.
    fn class(&mut self, name: &str) {
        let of = self.classes.get(name);
        let leads = of.is_some_and(|w| w.0.iter().any(|w| LEADS.contains(&w.as_str())));
        if leads || name == "Eval" {
            self.open();
        }
    }

    /// A property of the settings. `None`: it has none of that name that is
    /// known.
    fn of_the_settings(&self, name: &str) -> Option<Value> {
        let folder = || Value::Folder(Dir::Is(self.world.root.to_string()));
        Some(match name {
            "settings" => Value::Settings,
            "rootProject" => Value::Project(Which::Root),
            "rootDir" | "settingsDir" => folder(),
            "gradle" => Value::Build,
            "ext" | "extra" => Value::Ext(false),
            "startParameter"
            | "providers"
            | "logger"
            | "logging"
            | "buildCache"
            | "pluginManagement"
            | "dependencyResolutionManagement"
            | "resources"
            | "buildscript"
            | "caches"
            | "layout" => Value::Other,
            _ => return None,
        })
    }

    /// A value of the script that is worked out each time: `val x get() = y`.
    fn getter(&mut self, on: Option<&Value>, name: &str) -> Done<Option<Value>> {
        if !self.kotlin() {
            return Ok(None);
        }
        let own = self.functions_of(name);
        let mut own = own
            .iter()
            .filter(|f| f.of.getter && f.of.extends == on.is_some());
        let Some(one) = own.next() else {
            return Ok(None);
        };
        if own.next().is_some() {
            self.open();
            return Ok(Some(Value::Unread(ANY)));
        }
        let (value, flow) = self.call(one, Vec::new(), on.cloned(), "")?;
        self.after(flow);
        Ok(Some(value))
    }

    /// `on.name`
    fn member(&mut self, on: &Value, dot: Dot, name: &str) -> Done<Value> {
        if let Some(value) = self.getter(Some(on), name)? {
            return Ok(value);
        }
        if dot == Dot::Safe && matches!(on, Value::Null) {
            return Ok(Value::Null);
        }
        // `list*.name`, and `list.name` in Groovy.
        if dot == Dot::Each {
            let Some(items) = self.items(on) else {
                return Ok(self.read_of(on, name, &[]));
            };
            let mut all = Vec::new();
            for (value, _) in &items.known {
                all.push(self.member(value, Dot::Plain, name)?);
            }
            let more = match &items.more {
                Some(value) => Some(self.member(value, Dot::Plain, name)?),
                None => None,
            };
            let needs = items.known.iter().map(|(_, needs)| *needs);
            return Ok(self.of_items(Items {
                known: all.into_iter().zip(needs).collect(),
                more,
            }));
        }
        let known = match on {
            Value::Text(..) => match name {
                "length" if self.kotlin() => self.of_text(on, "length", &[]),
                _ => None,
            },
            Value::List(_) => match name {
                "size" | "indices" | "first" | "last" if self.kotlin() => {
                    self.of_list(on, name, &[])?
                }
                _ => None,
            },
            Value::Map(map) => match name {
                "size" | "keys" | "values" | "entries" if self.kotlin() => {
                    self.of_map(on, name, &[])?
                }
                _ if self.kotlin() => None,
                // The value that has this key.
                name => match self.maps.get(*map).and_then(Option::as_ref) {
                    Some(of) => {
                        let of = of.place(name).and_then(|at| of.get(at));
                        Some(of.map_or(Value::Null, |(_, v)| v.clone()))
                    }
                    None => None,
                },
            },
            Value::Entry(k, v) => match name {
                "key" | "first" => Some((**k).clone()),
                "value" | "second" => Some((**v).clone()),
                _ => None,
            },
            Value::Folder(_) => match name {
                "name" | "path" | "absolutePath" | "canonicalPath" | "parentFile" | "parent"
                | "absoluteFile" | "canonicalFile" => self.of_folder(on, name, &[]),
                _ => None,
            },
            Value::Project(_) => match name {
                name if OF_A_PROJECT.contains(&name) => self.of_project(on, name, &[])?,
                _ => None,
            },
            Value::Children(_) => None,
            Value::Some(_) if name == "files" => Some(on.clone()),
            Value::Settings => match self.of_the_settings(name) {
                Some(value) => Some(value),
                None => self.ext[0].get(name).map(|var| var.value.clone()),
            },
            Value::Build => match name {
                "ext" | "extra" => Some(Value::Ext(true)),
                // The projects that are made of the settings.
                "taskGraph" | "lifecycle" | "rootProject" | "sharedServices" | "services" => {
                    Some(Value::Apart)
                }
                // What is run on these is run now, and with the settings around
                // it.
                "startParameter" | "gradleVersion" | "gradleUserHomeDir" | "gradleHomeDir"
                | "includedBuilds" | "parent" => Some(Value::Other),
                _ => self.ext[1].get(name).map(|var| var.value.clone()),
            },
            Value::Ext(gradle) => {
                let of = self.ext[usize::from(*gradle)].get(name);
                let of = of.map(|var| var.value.clone());
                Some(of.unwrap_or_else(|| self.new_unread_of(name)))
            }
            Value::Other => Some(Value::Other),
            Value::Plugin => Some(Value::Plugin),
            Value::Apart => Some(Value::Apart),
            Value::Some(_)
            | Value::Number(_)
            | Value::Flag(_)
            | Value::Null
            | Value::Files(..)
            | Value::Closure(_)
            | Value::Class(_)
            | Value::Unread(_) => None,
        };
        if let Some(value) = known {
            return Ok(value);
        }
        Ok(self.read_of(on, name, &[]))
    }

    /// `on[at]`
    fn element(&mut self, on: &Value, at: &Value) -> Value {
        let found = match (on, at) {
            (Value::List(list), Value::Number(at)) => {
                let all = self.lists.get(*list).and_then(Option::as_ref);
                all.and_then(|all| {
                    let at = if *at < 0 && !self.kotlin() {
                        at + all.len() as i64
                    } else {
                        *at
                    };
                    all.get(usize::try_from(at).ok()?).cloned()
                })
            }
            (Value::Map(map), at) if !is_soft(at) => {
                let all = self.maps.get(*map).and_then(Option::as_ref);
                let of = all.zip(literal(at));
                of.map(|(all, at)| {
                    let of = all.place(at).and_then(|at| all.get(at));
                    of.map_or(Value::Null, |(_, v)| v.clone())
                })
            }
            (Value::Ext(gradle), at) => {
                let of = literal(at).and_then(|at| self.ext[usize::from(*gradle)].get(at));
                of.map(|var| var.value.clone())
            }
            _ => None,
        };
        found.unwrap_or_else(|| self.read_of(on, "[]", std::slice::from_ref(at)))
    }

    // ------------------------------------------------------------- calls

    /// Run a closure or a function. `label`: what a `return@` names it by.
    fn call(
        &mut self,
        closure: &Closure,
        args: Vec<Value>,
        on: Option<Value>,
        label: &str,
    ) -> Done<(Value, Flow)> {
        self.step()?;
        // One that calls itself with what is not known does the same again.
        let unknown = args.iter().chain(&on).any(|value| {
            matches!(
                value,
                Value::Unread(_)
                    | Value::Project(
                        Which::Below(_) | Which::Another(_) | Which::Starts(_) | Which::Any
                    )
                    | Value::Children(
                        Which::Below(_) | Which::Another(_) | Which::Starts(_) | Which::Any
                    )
            )
        });
        let called = unknown.then(|| {
            let mut hasher = std::hash::DefaultHasher::new();
            for value in args.iter().chain(&on) {
                value.mark(&mut hasher);
            }
            (Rc::as_ptr(&closure.of), hasher.finish())
        });
        if let Some(called) = &called {
            if self.called.contains(called) {
                return Ok((Value::Unread(ANY), Flow::default()));
            }
            let within = self.called.iter().filter(|(of, _)| *of == called.0);
            if within.count() >= MAX_WITHIN {
                self.open();
                return Ok((Value::Unread(ANY), Flow::default()));
            }
            self.called.push(*called);
        }
        let done = self.run_closure(closure, args, on, label);
        if called.is_some() {
            self.called.pop();
        }
        done
    }

    fn run_closure(
        &mut self,
        closure: &Closure,
        args: Vec<Value>,
        on: Option<Value>,
        label: &str,
    ) -> Done<(Value, Flow)> {
        let of = &closure.of;
        let before = (self.scope, self.at.clone(), self.world.region);
        self.at = closure.at.clone();
        let kotlin = self.at.kotlin;
        // A function in Groovy sees only what is declared with it.
        let around = if of.closure || kotlin {
            Some(closure.scope)
        } else {
            None
        };
        let on = on.or_else(|| (!of.closure && !kotlin).then_some(Value::Settings));
        let kept = self.kept;
        self.scopes.push(Scope {
            around,
            on,
            ..Scope::default()
        });
        self.scope = self.scopes.len() - 1;
        if around.is_none() {
            let functions = self.scopes.get(closure.scope).map(|s| s.functions.clone());
            if let Some(scope) = self.scopes.get_mut(self.scope) {
                scope.functions = functions.unwrap_or_default();
            }
        }
        match &of.params {
            None => {
                let it = args.into_iter().next();
                // In Kotlin one that is run on something has none.
                if let Some(it) = it.or((!kotlin).then_some(Value::Null)) {
                    self.declare("it", it);
                }
            }
            Some(params) => self.bind(params, args)?,
        }
        self.functions(&of.body);
        self.given.push(Vec::new());
        let flow = self.block(&of.body);
        self.leave_scope(kept);
        let given = self.given.pop().unwrap_or_default();
        let mut flow = flow?;
        // What it gives back: that of each `return`, and of its last statement.
        let mut all = given;
        let returned = matches!(flow.done, Some(Leave::Return(_)));
        if !returned && (of.closure || of.short || !kotlin) {
            all.push(flow.value.take().unwrap_or(Value::Null));
        }
        let mut all = all.into_iter();
        let first = all.next().unwrap_or(Value::Null);
        let value = all.fold(first, |a, b| self.either(&a, &b));
        (self.scope, self.at, self.world.region) = before;
        // That of a function around it gives back something.
        let further = |how: &Leave| *how == Leave::Return(None);
        if kotlin
            && of.closure
            && (flow.done.iter().any(further) || flow.maybe.iter().any(further))
            && let Some(given) = self.given.last_mut()
        {
            given.push(Value::Unread(ANY));
        }
        // Which `return` is that of the closure itself.
        let own = |how: &Leave| match how {
            Leave::Return(None) => !(kotlin && of.closure),
            Leave::Return(Some(to)) => to == label || *to == of.name,
            Leave::Break | Leave::Continue => !(kotlin && of.closure),
            Leave::Throw => false,
        };
        flow.maybe.retain(|how| !own(how));
        flow.done = flow.done.filter(|how| !own(how));
        Ok((value, flow))
    }

    /// Give the parameters of a function their values.
    fn bind(&mut self, params: &[Param], args: Vec<Value>) -> Done<()> {
        let mut args = args;
        // `{ k, v -> }` takes an entry or a list apart in Groovy.
        if let [one] = &args[..]
            && params.len() > 1
            && !self.kotlin()
        {
            let one = one.clone();
            let apart = match &one {
                Value::Entry(..) => true,
                Value::List(list) => {
                    let all = self.lists.get(*list).and_then(Option::as_ref);
                    all.is_none_or(|all| all.len() == params.len())
                }
                _ => false,
            };
            if apart || matches!(one, Value::Unread(_)) {
                args = self.parts(&one, params.len());
            }
        }
        let mut args = args.into_iter();
        for param in params {
            let value = if param.rest {
                let all: Vec<Value> = args.by_ref().collect();
                self.list(all)
            } else {
                match (args.next(), &param.default) {
                    (Some(value), _) => value,
                    (None, Some(e)) => self.value(e)?,
                    (None, None) => self.new_unread(),
                }
            };
            self.name(&param.names, param.apart, value);
        }
        Ok(())
    }

    /// Call a closure for each element, as `each` does it, and what it gives
    /// back for each. `None`: it is not called for each of them.
    fn call_each(
        &mut self,
        of: &Value,
        closure: &Closure,
        label: &str,
        index: Option<bool>,
    ) -> Done<Option<(Items, Vec<Value>)>> {
        let items = self.items(of);
        let mut out: Vec<Value> = Vec::new();
        let mut at = 0;
        // These end with the first one that the closure holds of, or does not.
        let ends = match label {
            "any" | "none" | "find" | "first" | "firstOrNull" => Some(true),
            "every" | "all" => Some(false),
            _ => None,
        };
        let mut ended = false;
        // Where one may be missing, the place of the others is not known.
        let counted = items.as_ref().is_some_and(|items| {
            let known = matches!(of, Value::Children(_)) && !self.world.open;
            items
                .known
                .iter()
                .all(|(_, needs)| *needs == Needs::Nothing)
                && (items.more.is_none() || known)
        });
        // `map.forEach { k, v -> }` is that of Java in Kotlin.
        let two = closure.of.params.as_ref().map_or(0, Vec::len) == 2;
        let apart = self.kotlin() && label == "forEach" && two;
        let flow = self.each(of, &mut |run, value| {
            let args = match index {
                None if apart => run.parts(&value, 2),
                None => vec![value],
                Some(first) => {
                    let n = if counted {
                        Value::Number(at)
                    } else {
                        Value::Unread(ANY)
                    };
                    at += 1;
                    if first {
                        vec![n, value]
                    } else {
                        vec![value, n]
                    }
                }
            };
            let (gives, mut flow) = run.call(closure, args, None, label)?;
            if let Some(ends) = ends {
                match run.truth(&gives) {
                    Some(is) if is == ends => {
                        ended |= flow.done.is_none() && flow.maybe.is_empty();
                        flow.done = flow.done.or(Some(Leave::Break));
                    }
                    Some(_) => {}
                    None => flow.maybe.push(Leave::Break),
                }
            }
            out.push(gives);
            flow.value = None;
            Ok(flow)
        })?;
        // `return` in a function around it.
        let left = flow.done.is_some() || !flow.maybe.is_empty();
        self.after(flow);
        let mut items = items.filter(|items| !left && (ended || out.len() >= items.known.len()));
        if let Some(items) = items.as_mut().filter(|items| out.len() < items.known.len()) {
            items.known.truncate(out.len());
            items.more = None;
        }
        Ok(items.map(|items| (items, out)))
    }

    /// The closure that is all of `args`.
    fn closure(args: &[Value]) -> Option<&Closure> {
        match args {
            [Value::Closure(closure)] => Some(closure),
            _ => None,
        }
    }

    /// `on.name(args)`
    fn call_on(&mut self, on: &Value, dot: Dot, name: &str, args: &[Arg]) -> Done<Value> {
        if dot == Dot::Safe && matches!(on, Value::Null) {
            return Ok(Value::Null);
        }
        let named = args.iter().any(|a| a.name.is_some());
        if dot == Dot::Each {
            let args = self.arguments(args)?;
            let known = self.items(on).filter(|_| !named && args.is_some());
            let args = args.unwrap_or_default();
            let Some(items) = known.filter(Items::is_known) else {
                self.names_scripts(name);
                self.hand_over(on)?;
                args.iter().try_for_each(|arg| self.hand_over(arg))?;
                return Ok(self.new_unread());
            };
            let mut all = Vec::new();
            for (value, _) in items.known {
                all.push(self.call_known(&value, name, &args)?);
            }
            return Ok(self.list(all));
        }
        // `settings.include(...)`, `settings.f(...)`
        if matches!(on, Value::Settings) && !Self::is_a_block(args) {
            return self.settings_call(name, args, true);
        }
        let values = if named { None } else { self.arguments(args)? };
        let Some(values) = values else {
            let others = matches!(on, Value::Other | Value::Apart);
            for arg in args.iter().filter(|_| named) {
                let value = self.value(&arg.value)?;
                if others {
                    self.hand_to_others(&value, on)?;
                } else {
                    self.hand_over(&value)?;
                }
            }
            if matches!(on, Value::Plugin) {
                self.open();
            }
            self.hand_over(on)?;
            return Ok(if others {
                on.clone()
            } else {
                self.new_unread()
            });
        };
        // An extension of the script: `"x".f()`.
        let own = self.functions_of(name);
        let own: Vec<&Closure> = own.iter().filter(|f| f.of.extends).collect();
        if let [one] = own[..] {
            let one = one.clone();
            let (value, flow) = self.call(&one, values, Some(on.clone()), "")?;
            self.after(flow);
            return Ok(value);
        }
        // `block: Project.() -> Unit`, called on one.
        if let Some((scope, _)) = self.variable(name).filter(|_| self.kotlin())
            && let Some(Value::Closure(closure)) = self.var(scope, name).map(|v| v.value.clone())
        {
            let (value, flow) = self.call(&closure, values, Some(on.clone()), "")?;
            self.after(flow);
            return Ok(value);
        }
        if !own.is_empty() {
            self.hand_over(on)?;
            values.iter().try_for_each(|arg| self.hand_over(arg))?;
            for f in own {
                self.sometimes(|run| run.call_with_any(f))?;
            }
            return Ok(self.new_unread());
        }
        if matches!(on, Value::Settings) {
            if let Some(value) = self.of_any(on, name, &values)? {
                return Ok(value);
            }
            return self.settings_call(name, args, true);
        }
        self.call_known(on, name, &values)
    }

    /// A closure leaves what is around the statement that it stands in too:
    /// `return` in a function.
    fn after(&mut self, flow: Flow) {
        if flow.done.is_some() || !flow.maybe.is_empty() {
            // What is behind it in the statement may not be run.
            self.world.enter(None);
        }
        self.left.maybe.extend(flow.maybe);
        self.left.done = self.left.done.take().or(flow.done);
    }

    /// `on.name(args)`, by the kind of `on`.
    fn call_known(&mut self, on: &Value, name: &str, args: &[Value]) -> Done<Value> {
        if let Some(value) = self.of_any(on, name, args)? {
            return Ok(value);
        }
        let known = match on {
            Value::Text(..) => self.of_text(on, name, args),
            Value::List(_) => self.of_list(on, name, args)?,
            Value::Map(_) => self.of_map(on, name, args)?,
            Value::Folder(_)
                if ["eachDirRecurse", "eachFileRecurse"].contains(&name) && !self.kotlin() =>
            {
                match Self::closure(args).cloned() {
                    Some(closure) => {
                        let files = self.all_below(on, name == "eachFileRecurse");
                        self.with_each(&files, "each", &closure)?
                    }
                    None => None,
                }
            }
            Value::Folder(dir) if ["eachDir", "eachFile"].contains(&name) && !self.kotlin() => {
                match Self::closure(args).cloned() {
                    Some(closure) => {
                        let files = Value::Files(dir.clone(), name == "eachDir");
                        self.with_each(&files, "each", &closure)?
                    }
                    None => None,
                }
            }
            // Which of them it is for goes by a pattern.
            Value::Folder(dir) if name == "eachDirMatch" || name == "eachFileMatch" => match args {
                [_, Value::Closure(closure)] => {
                    let files = Value::Files(dir.clone(), name == "eachDirMatch");
                    let mut some = self.items(&files).unwrap_or_default();
                    for (_, needs) in &mut some.known {
                        *needs = Needs::Something;
                    }
                    let closure = closure.clone();
                    let some = self.of_items(some);
                    self.with_each(&some, "each", &closure)?
                }
                _ => None,
            },
            // The names of what is in it.
            Value::Folder(dir) if name == "list" && args.is_empty() => {
                let files = Value::Files(dir.clone(), false);
                let some = self.items(&files).unwrap_or_default();
                let name = |(file, needs): (Value, Needs)| match &file {
                    Value::Folder(dir) => dir.name().map(|name| (text(name), needs)),
                    _ => None,
                };
                let some = Items {
                    known: some.known.into_iter().filter_map(name).collect(),
                    more: Some(Value::Unread(ANY)),
                };
                Some(self.of_items(some))
            }
            // Which of them it has goes by the filter.
            Value::Folder(dir) if name == "listFiles" && !args.is_empty() => {
                let files = Value::Files(dir.clone(), false);
                let mut some = self.items(&files).unwrap_or_default();
                for (_, needs) in &mut some.known {
                    *needs = Needs::Something;
                }
                for arg in args {
                    self.hand_to_others(arg, &Value::Other)?;
                }
                Some(self.of_items(some))
            }
            Value::Folder(_) => self.of_folder(on, name, args),
            Value::Files(..) | Value::Children(_) | Value::Some(_) => {
                self.of_some(on, name, args)?
            }
            Value::Project(_) => self.of_project(on, name, args)?,
            Value::Build => self.of_build(name, args)?,
            Value::Ext(gradle) => match (name, args) {
                ("set", [at, value]) if literal(at).is_some() => {
                    let at = literal(at).unwrap_or_default().to_string();
                    self.set_ext(*gradle, &at, value.clone());
                    Some(Value::Null)
                }
                ("has" | "find" | "hasProperty" | "containsKey" | "getProperties", _) => {
                    Some(self.new_unread())
                }
                ("get", [at]) => Some(self.element(on, at)),
                _ => None,
            },
            Value::Closure(closure) => match name {
                "call" | "invoke" => {
                    let closure = closure.clone();
                    let (value, flow) = self.call(&closure, args.to_vec(), None, "")?;
                    self.after(flow);
                    Some(value)
                }
                _ => None,
            },
            Value::Entry(k, v) => match (name, args) {
                ("getKey" | "component1", []) => Some((**k).clone()),
                ("getValue" | "component2", []) => Some((**v).clone()),
                _ => None,
            },
            Value::Other | Value::Apart => {
                if let ("id", [id], Some(all)) = (name, args, &mut self.plugins) {
                    all.extend(literal(id).map(str::to_string));
                }
                for arg in args {
                    self.hand_to_others(arg, on)?;
                }
                Some(Value::Other)
            }
            Value::Plugin => {
                self.open();
                None
            }
            // Of the system, or of what is not known.
            Value::Number(_)
            | Value::Flag(_)
            | Value::Null
            | Value::Settings
            | Value::Class(_)
            | Value::Unread(_) => None,
        };
        if let Some(value) = known {
            return Ok(value);
        }
        // What is not known can be a project.
        if let (Value::Unread(_), Some(what), [value]) = (on, given(name), args) {
            self.give(&Which::Any, what, value);
        }
        let changes = !matches!(on, Value::Unread(_) | Value::Class(_));
        if changes {
            self.hand_over(on)?;
        }
        let mut reads = true;
        for arg in args {
            reads &= is_plain(arg);
            self.hand_over(arg)?;
        }
        if reads {
            return Ok(self.read_of(on, name, args));
        }
        Ok(self.new_unread())
    }

    /// A block of something that no project can be changed by.
    fn hand_to_others(&mut self, value: &Value, on: &Value) -> Done<()> {
        let closure = match value {
            Value::Closure(closure) => closure,
            // `substitute(module("g:a")).using(project(":a"))`
            Value::Project(_) => return Ok(()),
            value => return self.hand_over(value),
        };
        let closure = closure.clone();
        let on = on.clone();
        self.sometimes(|run| {
            run.call(&closure, vec![on.clone()], Some(on.clone()), "")?;
            Ok(())
        })
    }

    /// What every value has: `x.with { ... }`, `x.toString()`.
    fn of_any(&mut self, on: &Value, name: &str, args: &[Value]) -> Done<Option<Value>> {
        let kotlin = self.kotlin();
        let block = Self::closure(args).cloned();
        if let Some(closure) = block {
            let run_on = match name {
                "with" | "tap" if !kotlin => true,
                "apply" | "run" if kotlin => true,
                "also" | "let" if kotlin => false,
                _ => return Ok(None),
            };
            let of = on.clone();
            // In Kotlin it is `this` or `it`, and in Groovy both.
            let it = if run_on && kotlin {
                Vec::new()
            } else {
                vec![of.clone()]
            };
            let this = run_on.then_some(of.clone());
            let (value, flow) = self.call(&closure, it, this, name)?;
            self.after(flow);
            let itself = ["tap", "apply", "also"].contains(&name);
            return Ok(Some(if itself { of } else { value }));
        }
        Ok(match (name, args) {
            ("toString", []) => {
                let text = self.as_text(on);
                Some(Value::Text(Rc::new(text), false))
            }
            ("equals", [other]) if !is_soft(on) && !is_soft(other) => {
                let is = self.equal(on, other);
                Some(is.map_or_else(|| self.read_of(on, "equals", args), Value::Flag))
            }
            _ => None,
        })
    }

    /// What is read of a text.
    fn of_text(&mut self, on: &Value, name: &str, args: &[Value]) -> Option<Value> {
        let Value::Text(all, soft) = on else {
            return None;
        };
        let kotlin = self.kotlin();
        let flag = |is: Option<bool>| is.map(Value::Flag);
        // How it starts can be known where the rest is not.
        if let ("startsWith" | "endsWith", [other]) = (name, args)
            && let Some(other) = literal(other)
        {
            let end = if name == "startsWith" {
                all.first()
            } else {
                all.last()
            };
            if let Some(Piece::Text(end)) = end {
                let is = if name == "startsWith" {
                    end.starts_with(other)
                } else {
                    end.ends_with(other)
                };
                if is || end.len() >= other.len() || all.len() == 1 {
                    return Some(Value::Flag(is));
                }
            }
        }
        let own = literal(on)?.to_string();
        let ascii = own.is_ascii();
        let texts: Vec<Option<&str>> = args.iter().map(literal).collect();
        match (name, &texts[..]) {
            ("toLowerCase", []) | ("lowercase", []) if ascii && (kotlin || name != "lowercase") => {
                Some(text(&own.to_ascii_lowercase()))
            }
            ("toUpperCase", []) | ("uppercase", []) if ascii && (kotlin || name != "uppercase") => {
                Some(text(&own.to_ascii_uppercase()))
            }
            ("trim", []) if ascii => Some(text(own.trim_matches(|c: char| c <= ' '))),
            ("capitalize", []) if ascii => {
                let mut chars = own.chars();
                let first = chars.next().map(|c| c.to_ascii_uppercase());
                Some(text(&first.into_iter().chain(chars).collect::<String>()))
            }
            ("startsWith", [Some(other)]) => Some(Value::Flag(own.starts_with(other))),
            ("endsWith", [Some(other)]) => Some(Value::Flag(own.ends_with(other))),
            ("contains", [Some(other)]) => Some(Value::Flag(own.contains(other))),
            ("equals", [Some(other)]) if !soft && args.iter().all(|a| !is_soft(a)) => {
                flag(Some(own == *other))
            }
            ("isEmpty", []) => Some(Value::Flag(own.is_empty())),
            ("isNotEmpty", []) if kotlin => Some(Value::Flag(!own.is_empty())),
            ("isBlank", []) if ascii => Some(Value::Flag(own.trim().is_empty())),
            ("isNotBlank", []) if ascii && kotlin => Some(Value::Flag(!own.trim().is_empty())),
            ("length", []) if ascii => Some(Value::Number(own.len() as i64)),
            ("size", []) if ascii && !kotlin => Some(Value::Number(own.len() as i64)),
            ("replace", [Some(what), Some(by)]) if !what.is_empty() => {
                Some(text(&own.replace(what, by)))
            }
            ("indexOf" | "lastIndexOf", [Some(what)]) if ascii => {
                let at = if name == "indexOf" {
                    own.find(what)
                } else {
                    own.rfind(what)
                };
                Some(Value::Number(at.map_or(-1, |at| at as i64)))
            }
            ("substring", [_]) | ("substring", [_, _]) if ascii => {
                let at = |k: usize| match args.get(k) {
                    Some(Value::Number(n)) => usize::try_from(*n).ok(),
                    Some(_) => None,
                    None => Some(own.len()),
                };
                own.get(at(0)?..at(1)?).map(text)
            }
            ("removePrefix", [Some(what)]) if kotlin => {
                Some(text(own.strip_prefix(what).unwrap_or(&own)))
            }
            ("removeSuffix", [Some(what)]) if kotlin => {
                Some(text(own.strip_suffix(what).unwrap_or(&own)))
            }
            // Where it is not in it the text stays as it is.
            ("substringAfter", [Some(what)]) if kotlin => {
                Some(text(own.split_once(what).map_or(&*own, |(_, b)| b)))
            }
            ("substringBefore", [Some(what)]) if kotlin => {
                Some(text(own.split_once(what).map_or(&*own, |(a, _)| a)))
            }
            ("substringAfterLast", [Some(what)]) if kotlin => {
                Some(text(own.rsplit_once(what).map_or(&*own, |(_, b)| b)))
            }
            ("substringBeforeLast", [Some(what)]) if kotlin => {
                Some(text(own.rsplit_once(what).map_or(&*own, |(a, _)| a)))
            }
            ("removeSurrounding", [Some(what)]) if kotlin => {
                let inner = own.strip_prefix(what).and_then(|t| t.strip_suffix(what));
                let long = own.len() >= 2 * what.len();
                Some(text(inner.filter(|_| long).unwrap_or(&own)))
            }
            ("split", [Some(by)]) => {
                // In Groovy it is a pattern, and leaves out empty ones at the
                // end.
                let one = by.chars().count() == 1 && !"|.*+?^$\\()[]{}".contains(by);
                if by.is_empty() || !(kotlin || one) {
                    return None;
                }
                let mut all: Vec<&str> = own.split(by).collect();
                while !kotlin && all.len() > 1 && all.last() == Some(&"") {
                    all.pop();
                }
                let all = all.into_iter().map(text).collect();
                Some(self.list(all))
            }
            ("tokenize", []) if !kotlin => {
                let all = own.split_ascii_whitespace().map(text).collect();
                Some(self.list(all))
            }
            ("tokenize", [Some(by)]) if !kotlin => {
                let all = own.split(|c| by.contains(c)).filter(|t| !t.is_empty());
                let all = all.map(text).collect();
                Some(self.list(all))
            }
            ("minus", [Some(_)]) if !kotlin => Some(self.minus(on, args.first()?)),
            _ => None,
        }
    }

    /// What is read of a list, and what changes it.
    fn of_list(&mut self, on: &Value, name: &str, args: &[Value]) -> Done<Option<Value>> {
        let kotlin = self.kotlin();
        // These do not go through it.
        if let Value::List(at) = on
            && let Some(Some(all)) = self.lists.get(*at)
        {
            let len = all.len();
            match (name, args) {
                ("contains", [one]) => return Ok(self.contains(on, one).map(Value::Flag)),
                ("size", []) => return Ok(Some(Value::Number(len as i64))),
                ("isEmpty", []) => return Ok(Some(Value::Flag(len == 0))),
                ("get" | "getAt", [at @ Value::Number(_)]) => {
                    return Ok(Some(self.element(on, at)));
                }
                ("add", [one]) => {
                    self.push(on, one.clone())?;
                    return Ok(Some(Value::Flag(true)));
                }
                _ => {}
            }
        }
        let Some(items) = self.items(on) else {
            // Of one that is not known.
            return self.of_unknown(on, name, args);
        };
        if let Some(closure) = Self::closure(args).cloned() {
            return self.with_each(on, name, &closure);
        }
        let all: Vec<Value> = items.known.into_iter().map(|(v, _)| v).collect();
        let texts: Option<Vec<String>> = (all.iter())
            .map(|v| literal(v).filter(|_| !is_soft(v)).map(str::to_string))
            .collect();
        Ok(match (name, args) {
            ("toList" | "toTypedArray" | "toMutableList", []) => Some(self.list(all)),
            ("asList" | "asIterable" | "iterator", []) => {
                let of = self.list(all);
                self.tie(on, &of);
                Some(of)
            }
            ("toArray", [] | [_]) => Some(self.list(all)),
            ("toSet" | "toMutableSet", []) => Some(self.distinct(on)),
            ("distinct", []) if kotlin => Some(self.distinct(on)),
            ("sorted" | "toSorted", []) if texts.is_some() => {
                let mut all = texts.unwrap_or_default();
                all.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
                let all = all.iter().map(|t| text(t)).collect();
                Some(self.list(all))
            }
            // It sorts the list itself.
            ("sort", []) if texts.is_some() && !kotlin && self.is_sure(on) => {
                let mut all = texts.unwrap_or_default();
                all.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
                self.fill(on, all.iter().map(|t| text(t)).collect());
                Some(on.clone())
            }
            ("unique", []) if !kotlin && self.is_sure(on) => {
                let of = self.distinct(on);
                let Some(items) = self.items(&of) else {
                    return Ok(None);
                };
                self.fill(on, items.known.into_iter().map(|(v, _)| v).collect());
                Some(on.clone())
            }
            ("reversed", []) if kotlin => Some(self.list(all.into_iter().rev().collect())),
            ("reverse", []) if !kotlin => Some(self.list(all.into_iter().rev().collect())),
            ("count", []) => Some(Value::Number(all.len() as i64)),
            ("isNotEmpty", []) if kotlin => Some(Value::Flag(!all.is_empty())),
            ("first" | "firstOrNull", []) => all.first().cloned(),
            ("last" | "lastOrNull", []) => all.last().cloned(),
            ("addAll", [more @ Value::List(_)]) if self.is_sure(on) => {
                let Some(more) = self.items(more) else {
                    return Ok(None);
                };
                for (value, _) in more.known {
                    self.push(on, value)?;
                }
                Some(Value::Flag(true))
            }
            ("addAll", [more]) => {
                self.push(on, more.clone())?;
                Some(Value::Flag(true))
            }
            ("plus", [more]) => Some(self.plus(on, more)?),
            ("minus", [less]) => Some(self.minus(on, less)),
            ("join" | "joinToString", [] | [_]) if texts.is_some() => {
                let none = if name == "join" { "" } else { ", " };
                let by = args.first().map_or(Some(none), literal);
                by.map(|by| text(&texts.unwrap_or_default().join(by)))
            }
            _ => None,
        })
    }

    /// Give a list other elements.
    fn fill(&mut self, list: &Value, all: Vec<Value>) {
        self.untie(list);
        if let Value::List(at) = list
            && let Some(of) = self.lists.get_mut(*at)
        {
            *of = Some(Row::new(all));
        }
    }

    /// A call with a closure for the elements of something.
    fn with_each(&mut self, on: &Value, name: &str, closure: &Closure) -> Done<Option<Value>> {
        let kotlin = self.kotlin();
        let index = match name {
            "eachWithIndex" if !kotlin => Some(false),
            "forEachIndexed" if kotlin => Some(true),
            _ => None,
        };
        const GROOVY: &[&str] = &["each", "eachWithIndex", "collect", "findAll", "every"];
        const KOTLIN: &[&str] = &[
            "onEach",
            "forEachIndexed",
            "map",
            "filter",
            "filterNot",
            "first",
            "firstOrNull",
            "single",
            "all",
            "none",
        ];
        const BOTH: &[&str] = &["forEach", "find", "any"];
        let own = if kotlin { KOTLIN } else { GROOVY };
        if !own.contains(&name) && !BOTH.contains(&name) {
            return Ok(None);
        }
        let asked = self.call_each(on, closure, name, index)?;
        if [
            "each",
            "forEach",
            "onEach",
            "eachWithIndex",
            "forEachIndexed",
        ]
        .contains(&name)
        {
            return Ok(Some(on.clone()));
        }
        let Some((items, gives)) = asked else {
            return Ok(Some(self.any_of(on)));
        };
        let mut gives = gives.into_iter();
        let known: Vec<((Value, Needs), Value)> = items.known.into_iter().zip(&mut gives).collect();
        let more = items.more.zip(gives.last());
        if name == "collect" || name == "map" {
            let known = known.into_iter().map(|((_, needs), gives)| (gives, needs));
            let items = Items {
                known: known.collect(),
                more: more.map(|(_, gives)| gives),
            };
            return Ok(Some(self.of_items(items)));
        }
        let not = name == "filterNot";
        let mut out = Items::default();
        for ((value, needs), gives) in known {
            match self.truth(&gives).map(|is| is != not) {
                Some(true) => out.known.push((value, needs)),
                Some(false) => {}
                None => out.known.push((value, Needs::Something)),
            }
        }
        let all = self.items(on).map_or(0, |i| i.known.len());
        let every = out.known.len() == all && out.is_known();
        // One that is not known is left out where that is known of each.
        let is_more = |run: &Self, gives: &Value| run.truth(gives).is_none_or(|is| is != not);
        out.more = more
            .filter(|(_, gives)| is_more(self, gives))
            .map(|(value, _)| value);
        let first = out.known.first().cloned();
        let sure = first.filter(|(_, needs)| *needs == Needs::Nothing);
        let none = out.known.is_empty() && out.more.is_none();
        Ok(Some(match name {
            "findAll" | "filter" | "filterNot" => {
                if matches!(on, Value::Map(_)) && out.is_known() {
                    let entry = |(v, _)| match v {
                        Value::Entry(k, v) => Some((*k, *v)),
                        _ => None,
                    };
                    let all = out.known.into_iter().filter_map(entry).collect();
                    self.map(all)
                } else {
                    self.of_items(out)
                }
            }
            "find" | "first" | "firstOrNull" | "single" => match sure {
                Some((value, _)) => value,
                None if none => Value::Null,
                None => self.any_of(on),
            },
            "any" | "none" => match (sure.is_some(), none) {
                (true, _) => Value::Flag(name == "any"),
                (_, true) => Value::Flag(name == "none"),
                _ => Value::Unread(ANY),
            },
            "all" | "every" if every && out.more.is_none() => Value::Flag(true),
            _ => Value::Unread(ANY),
        }))
    }

    /// A list of these.
    fn of_items(&mut self, items: Items) -> Value {
        if items.is_known() {
            return self.list(items.known.into_iter().map(|(v, _)| v).collect());
        }
        self.picks.push(items);
        Value::Some(self.picks.len() - 1)
    }

    /// One of the elements of `on`, which one is not known.
    fn any_of(&mut self, on: &Value) -> Value {
        let holds = match on {
            Value::List(at) if self.holds.contains(at) => true,
            Value::Children(_) => true,
            on => {
                let items = self.items(on).unwrap_or_default();
                let mut all = items.known.iter().map(|(v, _)| v).chain(&items.more);
                all.any(is_a_project)
            }
        };
        if holds {
            // It is not the root project.
            return Value::Project(Which::Starts(ALL.to_string()));
        }
        Value::Unread(ANY)
    }

    /// A call of a list or a map whose elements are not known.
    fn of_unknown(&mut self, on: &Value, name: &str, args: &[Value]) -> Done<Option<Value>> {
        if ["add", "addAll"].contains(&name) {
            for arg in args {
                self.push(on, arg.clone())?;
            }
            return Ok(Some(Value::Flag(true)));
        }
        if let Some(closure) = Self::closure(args).cloned() {
            return self.with_each(on, name, &closure);
        }
        Ok(None)
    }

    fn of_map(&mut self, on: &Value, name: &str, args: &[Value]) -> Done<Option<Value>> {
        let kotlin = self.kotlin();
        // These do not go through it.
        if let Value::Map(at) = on
            && let Some(Some(all)) = self.maps.get(*at)
        {
            let len = all.len();
            match (name, args) {
                ("size", []) => return Ok(Some(Value::Number(len as i64))),
                ("isEmpty", []) => return Ok(Some(Value::Flag(len == 0))),
                ("get" | "getValue", [at]) => return Ok(Some(self.element(on, at))),
                ("containsKey", [one]) => return Ok(self.contains(on, one).map(Value::Flag)),
                ("put", [at, value]) => {
                    self.put(on, at.clone(), value.clone())?;
                    return Ok(Some(self.new_unread()));
                }
                _ => {}
            }
        }
        let Some(items) = self.items(on) else {
            return self.of_unknown(on, name, args);
        };
        if let Some(closure) = Self::closure(args).cloned() {
            return self.with_each(on, name, &closure);
        }
        let all = items.known.into_iter().filter_map(|(v, _)| match v {
            Value::Entry(k, v) => Some((*k, *v)),
            _ => None,
        });
        let all: Vec<(Value, Value)> = all.collect();
        Ok(match (name, args) {
            ("keySet" | "keys" | "values" | "entrySet" | "entries", []) => {
                let entry = |(k, v)| match name {
                    "keySet" | "keys" => k,
                    "values" => v,
                    _ => Value::Entry(Box::new(k), Box::new(v)),
                };
                let of = self.list(all.into_iter().map(entry).collect());
                self.tie(on, &of);
                Some(of)
            }
            ("isNotEmpty", []) if kotlin => Some(Value::Flag(!all.is_empty())),
            _ => None,
        })
    }

    /// What is read of a file.
    fn of_folder(&mut self, on: &Value, name: &str, args: &[Value]) -> Option<Value> {
        let Value::Folder(dir) = on else {
            return None;
        };
        let known = dir.whole();
        let is_folder = known.is_some_and(|dir| {
            let below = format!("{dir}/");
            let folders = self.world.folders;
            let next = folders.range(below.clone()..).next();
            folders.contains(dir) || next.is_some_and(|dir| dir.starts_with(&below))
        });
        let is_script = known.is_some_and(self.scripts.has);
        match (name, args) {
            ("name" | "getName", []) => dir.name().map(text),
            (
                "path" | "absolutePath" | "canonicalPath" | "getPath" | "getAbsolutePath"
                | "getCanonicalPath",
                [],
            ) => {
                let of = self.as_text(on);
                Some(Value::Text(Rc::new(of), false))
            }
            (
                "absoluteFile" | "canonicalFile" | "getAbsoluteFile" | "getCanonicalFile"
                | "toPath" | "toFile" | "normalize",
                [],
            ) => Some(on.clone()),
            ("parentFile" | "parent" | "getParentFile" | "getParent", []) => {
                Some(Value::Folder(dir.parent()))
            }
            ("resolve", [Value::Text(path, _)]) => Some(Value::Folder(dir.at(path))),
            // That there is none in the snapshot says nothing of the disk.
            ("exists", []) if is_folder || is_script => Some(Value::Flag(true)),
            ("isDirectory", []) if is_folder || is_script => Some(Value::Flag(is_folder)),
            ("isFile", []) if is_folder || is_script => Some(Value::Flag(is_script)),
            // It is not known which: `d` itself among them.
            ("walk" | "walkTopDown", []) => {
                let below = match dir.whole() {
                    Some(dir) => Dir::Starts(dir.to_string()),
                    None => Dir::any(),
                };
                Some(self.of_items(Items {
                    known: Vec::new(),
                    more: Some(Value::Folder(below)),
                }))
            }
            ("listFiles", []) => Some(Value::Files(dir.clone(), false)),
            _ => None,
        }
    }

    /// Calls for the files in a folder, and for elements that may be there.
    fn of_some(&mut self, on: &Value, name: &str, args: &[Value]) -> Done<Option<Value>> {
        if name == "matching" {
            for arg in args {
                self.hand_to_others(arg, &Value::Apart)?;
            }
            // Which of them stay goes by patterns.
            let mut some = self.items(on).unwrap_or_default();
            for (_, needs) in &mut some.known {
                *needs = Needs::Something;
            }
            return Ok(Some(self.of_items(some)));
        }
        if let Some(closure) = Self::closure(args).cloned() {
            // In what order they are says nothing of which they are.
            const SORTS: &[&str] = &[
                "sort",
                "toSorted",
                "sortBy",
                "sortedBy",
                "sortedByDescending",
            ];
            if SORTS.contains(&name) {
                self.hand_to_others(&args[0], &Value::Other)?;
                return Ok(Some(on.clone()));
            }
            return self.with_each(on, name, &closure);
        }
        const SAME: &[&str] = &[
            "toList",
            "toSet",
            "asList",
            "asSequence",
            "sorted",
            "toSorted",
            "sort",
            "orEmpty",
            "toMutableList",
            "stream",
            "getFiles",
        ];
        const READS: &[&str] = &["size", "isEmpty", "isNotEmpty", "count"];
        Ok(match args {
            [] if SAME.contains(&name) => Some(on.clone()),
            [] if READS.contains(&name) => Some(Value::Unread(ANY)),
            _ => None,
        })
    }

    /// What is read of a project, and what changes it.
    fn of_project(&mut self, on: &Value, name: &str, args: &[Value]) -> Done<Option<Value>> {
        let Value::Project(which) = on else {
            return Ok(None);
        };
        let which = which.clone();
        let name = property_of(name, args);
        let unread = |run: &mut Self| Some(run.read_of(on, &name, &[]));
        Ok(match (name.as_str(), args) {
            ("name", []) => match (&which, self.world.one(&which)) {
                (Which::Root, _) => match self.world.name_of_root() {
                    Some(name) => Some(text(&name)),
                    None => unread(self),
                },
                (_, Some(one)) => match one.at.as_ref().and_then(|at| at.rsplit(':').next()) {
                    Some(name) => Some(text(name)),
                    None => unread(self),
                },
                (Which::Path(path), None) => {
                    Some(text(path.rsplit(':').next().unwrap_or_default()))
                }
                _ => unread(self),
            },
            ("path", []) => match (&which, self.world.one(&which)) {
                (Which::Root, _) => Some(text(":")),
                (_, Some(one)) => match &one.at {
                    Some(at) => Some(text(at)),
                    None => unread(self),
                },
                (Which::Path(path), None) => Some(text(path)),
                _ => unread(self),
            },
            ("projectDir", []) => Some(Value::Folder(self.world.dir_of(&which))),
            ("children", []) => Some(Value::Children(which)),
            ("parent", []) => match which {
                Which::Root => Some(Value::Null),
                which => match self.world.above(&which) {
                    Which::Any => unread(self),
                    above => Some(Value::Project(above)),
                },
            },
            ("buildFileName" | "buildFile", []) => unread(self),
            ("setName" | "setProjectDir" | "setBuildFileName", [value]) => {
                if let Some(what) = given(&name) {
                    self.give(&which, what, value);
                }
                Some(Value::Null)
            }
            _ => None,
        })
    }

    /// Calls of `gradle`.
    fn of_build(&mut self, name: &str, args: &[Value]) -> Done<Option<Value>> {
        Ok(match (name, args) {
            ("settingsEvaluated", [Value::Closure(closure)]) => {
                self.late.push((closure.clone(), self.world.region));
                Some(Value::Null)
            }
            ("ext" | "extra", [Value::Closure(closure)]) => {
                let closure = closure.clone();
                let ext = Value::Ext(true);
                let (_, flow) = self.call(&closure, vec![ext.clone()], Some(ext), "")?;
                self.after(flow);
                Some(Value::Null)
            }
            // They are run when the projects are made of what is said here.
            (
                "allprojects" | "subprojects" | "beforeProject" | "afterProject" | "rootProject"
                | "projectsLoaded" | "projectsEvaluated" | "buildFinished" | "useLogger"
                | "addListener" | "addBuildListener" | "includedBuild",
                args,
            ) => {
                for arg in args {
                    self.hand_to_others(arg, &Value::Apart)?;
                }
                Some(Value::Apart)
            }
            _ => None,
        })
    }

    /// A call without a receiver.
    fn bare_call(&mut self, name: &str, args: &[Arg]) -> Done<Value> {
        // A variable that holds a closure.
        if let Some((scope, false)) = self.variable(name) {
            let on = self.var(scope, name).map(|v| v.value.clone());
            return self.call_on(&on.unwrap_or(Value::Null), Dot::Plain, "call", args);
        }
        self.settings_call(name, args, false)
    }

    /// A function of the script or of the settings. `on`: it is called on
    /// those.
    fn settings_call(&mut self, name: &str, args: &[Arg], on: bool) -> Done<Value> {
        let mut own: Vec<Closure> = self.functions_of(name);
        // `settings.f()` is one that the settings have.
        own.retain(|f| !on || f.of.extends);
        if !own.is_empty() {
            return self.own_call(&own, args, on);
        }
        let named = args.iter().any(|a| a.name.is_some());
        if !on {
            // What the closures around are run on comes first.
            let receivers: Vec<Value> = self.receivers().cloned().collect();
            for receiver in receivers {
                let has = match &receiver {
                    Value::Project(_) => {
                        let getter = property_of(name, &[]);
                        OF_A_PROJECT.contains(&getter.as_str()) || given(name).is_some()
                    }
                    Value::Unread(_) => !OF_SETTINGS.contains(&name),
                    Value::Other => !OF_SETTINGS.contains(&name) && name != "apply",
                    Value::Apart => true,
                    Value::Ext(_) => name == "set",
                    Value::Settings => false,
                    Value::Text(..) | Value::List(_) | Value::Map(_) | Value::Folder(_) => {
                        !OF_SETTINGS.contains(&name) && self.kotlin()
                    }
                    _ => false,
                };
                if has {
                    return self.call_on(&receiver, Dot::Plain, name, args);
                }
            }
        }
        // In Kotlin a variable of the script comes behind those.
        if let Some((scope, true)) = self.variable(name).filter(|_| !on) {
            let on = self.var(scope, name).map(|v| v.value.clone());
            return self.call_on(&on.unwrap_or(Value::Null), Dot::Plain, "call", args);
        }
        if name == "apply" && !(self.kotlin() && Self::is_a_block(args)) {
            return self.apply(args);
        }
        if let Some(var) = self.ext[0].get(name).map(|v| v.value.clone()) {
            return self.call_on(&var, Dot::Plain, "call", args);
        }
        if let [
            Arg {
                name: Some(typed),
                value: Expr::Name(of),
                ..
            },
            rest @ ..,
        ] = args
            && typed == TYPE
        {
            let is_known = OF_PLUGINS.contains(&of.as_str());
            let on = if is_known {
                Value::Other
            } else {
                Value::Plugin
            };
            if name == "configure" {
                let args = self.arguments(rest)?.unwrap_or_default();
                for arg in &args {
                    self.hand_to_others(arg, &on)?;
                }
                if !is_known {
                    self.open();
                }
            }
            return Ok(on);
        }
        if named {
            // `fileTree(dir: "x", include: "y")`
            if OF_FILES.contains(&name) {
                return self.file_tree(args);
            }
            let known = HARMLESS.contains(&name);
            for arg in args {
                let value = self.value(&arg.value)?;
                self.hand_over(&value)?;
            }
            if !known {
                self.open();
            }
            return Ok(if known {
                Value::Apart
            } else {
                self.new_unread()
            });
        }
        let Some(values) = self.arguments(args)? else {
            if ["include", "includeFlat"].contains(&name) {
                self.include_unread(None);
                return Ok(Value::Null);
            }
            for arg in args {
                let value = self.value(&arg.value)?;
                self.hand_over(&value)?;
            }
            if !HARMLESS.contains(&name) {
                self.open();
            }
            return Ok(self.new_unread());
        };
        if let Some(value) = self.of_settings(name, &values)? {
            return Ok(value);
        }
        // In Kotlin one that is run on something else comes last.
        for value in &values {
            self.hand_over(value)?;
        }
        if name.starts_with(char::is_uppercase) && !LEADS.contains(&name) {
            // It makes one of a class, with nothing of the settings.
            return Ok(self.new_unread());
        }
        self.open();
        Ok(self.new_unread())
    }

    /// `fileTree(dir: "x", include: "*/y")`
    fn file_tree(&mut self, args: &[Arg]) -> Done<Value> {
        let mut dir = None;
        let mut asks = Patterns::default();
        for arg in args {
            let value = self.value(&arg.value)?;
            match arg.name.as_deref() {
                Some("dir") => dir = Some(value),
                Some(how @ ("include" | "includes" | "exclude" | "excludes")) => {
                    let not = how.starts_with("ex");
                    let of = match &value {
                        Value::List(_) => self.items(&value).filter(Items::is_known),
                        _ => Some(Items {
                            known: vec![(value, Needs::Nothing)],
                            more: None,
                        }),
                    };
                    let of = of.map(|of| of.known).unwrap_or_default();
                    asks.open |= of.is_empty();
                    for (one, _) in of {
                        asks.add(literal(&one), not);
                    }
                }
                _ => {
                    asks.of_closure(&value);
                    asks.open |= arg.name.is_some();
                    self.hand_to_others(&value, &Value::Apart)?;
                }
            }
        }
        Ok(self.files_in(dir.as_ref(), &asks))
    }

    /// The files below a folder that meet `asks`. Only scripts are known, and
    /// others can be among them.
    fn files_in(&mut self, dir: Option<&Value>, asks: &Patterns) -> Value {
        let folder = self.at.folder.clone();
        let dir = dir.and_then(|dir| self.path(dir, &folder));
        let Some(root) = dir.as_ref().and_then(Dir::whole) else {
            return self.of_items(Items {
                known: Vec::new(),
                more: Some(Value::Folder(Dir::any())),
            });
        };
        let below = if root.is_empty() {
            String::new()
        } else {
            format!("{root}/")
        };
        let mut known = Vec::new();
        let all = self.scripts.all.range(below.clone()..);
        for path in all
            .take(MAX_LIST)
            .map_while(|path| path.strip_prefix(&below))
        {
            let needs = match asks.has(path) {
                Some(true) => Needs::Nothing,
                Some(false) => continue,
                None => Needs::Something,
            };
            known.push((Value::Folder(Dir::Is(format!("{below}{path}"))), needs));
        }
        self.of_items(Items {
            known,
            more: Some(Value::Folder(Dir::Starts(below))),
        })
    }

    /// The folders below one, at any depth, and with `files` the scripts too.
    fn all_below(&mut self, on: &Value, files: bool) -> Value {
        let scripts = self.files_in(Some(on), &Patterns::default());
        let mut some = self.items(&scripts).unwrap_or_default();
        let root = match on {
            Value::Folder(dir) => dir.whole().map(str::to_string),
            _ => None,
        };
        let mut folders: BTreeSet<String> = BTreeSet::new();
        for (file, _) in &some.known {
            let mut at = match file {
                Value::Folder(dir) => dir.parent(),
                _ => continue,
            };
            while let Some(dir) = at.whole().filter(|dir| Some(*dir) != root.as_deref()) {
                if !folders.insert(dir.to_string()) {
                    break;
                }
                at = at.parent();
            }
        }
        if !files {
            some.known.clear();
        }
        let folders = folders.into_iter().map(|dir| Value::Folder(Dir::Is(dir)));
        some.known.extend(folders.map(|dir| (dir, Needs::Nothing)));
        self.of_items(some)
    }

    fn is_a_block(args: &[Arg]) -> bool {
        matches!(
            args,
            [Arg {
                value: Expr::Closure(_),
                ..
            }]
        )
    }

    /// What settings and every script have.
    fn of_settings(&mut self, name: &str, args: &[Value]) -> Done<Option<Value>> {
        let kotlin = self.kotlin();
        let folder = self.at.folder.clone();
        Ok(match (name, args) {
            ("include", args) => {
                for arg in args {
                    self.include(arg, false);
                }
                Some(Value::Null)
            }
            ("includeFlat", args) => {
                for arg in args {
                    self.include(arg, true);
                }
                Some(Value::Null)
            }
            ("project" | "findProject", [Value::Text(path, _)]) => {
                Some(Value::Project(self.world.named(path)))
            }
            ("project", [Value::Folder(dir)]) => Some(Value::Project(self.world.in_dir(dir))),
            ("project" | "findProject", [_]) => Some(Value::Project(Which::Any)),
            ("file", [path]) => Some(match self.path(path, &folder) {
                Some(dir) => Value::Folder(dir),
                None => Value::Folder(Dir::any()),
            }),
            ("File", args) if kotlin => Some(self.new_file(args)),
            ("getRootProject", []) => Some(Value::Project(Which::Root)),
            ("getRootDir" | "getSettingsDir", []) => self.of_the_settings("rootDir"),
            ("getSettings", []) => Some(Value::Settings),
            ("getGradle", []) => Some(Value::Build),
            ("ext" | "extra", [Value::Closure(closure)]) => {
                let closure = closure.clone();
                let ext = Value::Ext(false);
                let (_, flow) = self.call(&closure, vec![ext.clone()], Some(ext), "")?;
                self.after(flow);
                Some(Value::Null)
            }
            ("with", [on, Value::Closure(closure)]) if kotlin => {
                let (on, closure) = (on.clone(), closure.clone());
                let (value, flow) = self.call(&closure, Vec::new(), Some(on), "with")?;
                self.after(flow);
                Some(value)
            }
            ("with", [Value::Closure(closure)]) if !kotlin => {
                let closure = closure.clone();
                let on = Value::Settings;
                let (value, flow) = self.call(&closure, vec![on.clone()], Some(on), "with")?;
                self.after(flow);
                Some(value)
            }
            ("run", [Value::Closure(closure)]) if kotlin => {
                let closure = closure.clone();
                let (value, flow) = self.call(&closure, Vec::new(), None, "run")?;
                self.after(flow);
                Some(value)
            }
            (
                "listOf" | "setOf" | "arrayOf" | "mutableListOf" | "mutableSetOf" | "linkedSetOf"
                | "sequenceOf" | "arrayListOf",
                args,
            ) if kotlin => {
                let all = self.list(args.to_vec());
                Some(if name.to_lowercase().contains("set") {
                    self.distinct(&all)
                } else {
                    all
                })
            }
            ("mapOf" | "mutableMapOf" | "linkedMapOf", args) if kotlin => {
                let mut all = Vec::new();
                for arg in args {
                    let Value::Entry(k, v) = arg else {
                        return Ok(Some(self.new_unread()));
                    };
                    all.push(((**k).clone(), (**v).clone()));
                }
                Some(self.map(all))
            }
            ("getProperty" | "property" | "findProperty", [name]) => {
                if literal(name).is_none_or(|name| LEADS.contains(&name)) {
                    self.open();
                }
                Some(self.read_of(&Value::Settings, "getProperty", args))
            }
            ("requireNotNull" | "checkNotNull", [one, ..]) if kotlin => Some(one.clone()),
            (name, args) if OF_FILES.contains(&name) => {
                let mut asks = Patterns::default();
                for arg in args {
                    asks.of_closure(arg);
                    self.hand_to_others(arg, &Value::Apart)?;
                }
                Some(self.files_in(args.first(), &asks))
            }
            (name, args) if OF_OTHERS.contains(&name) => {
                let of_plugins = name == "plugins" && self.scope_is_top();
                self.plugins = of_plugins.then(Vec::new);
                for arg in args {
                    self.hand_to_others(arg, &Value::Other)?;
                }
                for id in self.plugins.take().unwrap_or_default() {
                    self.plugin(&id)?;
                }
                Some(Value::Other)
            }
            (name, args) if HARMLESS.contains(&name) => {
                for arg in args {
                    // It is only written, or looked at.
                    if matches!(arg, Value::Closure(_)) {
                        self.hand_over(arg)?;
                    }
                }
                Some(self.read_of(&Value::Settings, name, args))
            }
            _ => None,
        })
    }

    /// Whether the statement that is read is one of the script itself.
    fn scope_is_top(&self) -> bool {
        self.scopes.get(self.scope).is_some_and(|scope| scope.top)
    }

    /// Apply a plugin, which can be a script of the build.
    fn plugin(&mut self, id: &str) -> Done<()> {
        match (self.scripts.plugin)(id) {
            None => Ok(()),
            Some(Some(path)) => self.applied(Some(Dir::Is(path)), Value::Settings),
            Some(None) => {
                self.open();
                Ok(())
            }
        }
    }

    fn include(&mut self, path: &Value, beside: bool) {
        match path {
            Value::Text(all, _) => match literal(path) {
                // A pattern is one of something else.
                Some(path) if path.contains('*') => {}
                Some(path) => {
                    if self.quiet.is_some() {
                        return;
                    }
                    let path = path.trim_matches(':').to_string();
                    if path.is_empty() {
                        return;
                    }
                    if beside {
                        self.world.include_beside(&path);
                    } else {
                        self.world.include(&format!(":{path}"));
                    }
                }
                None if beside => self.include_unread(None),
                None => self.include_unread(Some((**all).clone())),
            },
            Value::List(_) => match self.items(path) {
                Some(items) => {
                    for (path, _) in items.known {
                        self.include(&path, beside);
                    }
                }
                None => self.include_unread(None),
            },
            other => {
                let of = self.as_text(other);
                self.include_unread(Some(of));
            }
        }
    }

    fn include_unread(&mut self, path: Option<Text>) {
        if self.quiet.is_some() {
            return;
        }
        match path {
            Some(path) => self.world.include_unread(path),
            None => {
                let any = self.new_unread();
                let any = self.as_text(&any);
                self.world.include_unread(any);
            }
        }
    }

    /// Call one of the functions that the script has of a name.
    fn own_call(&mut self, own: &[Closure], args: &[Arg], on: bool) -> Done<Value> {
        let values = if args.iter().any(|a| a.name.is_some()) {
            match own {
                [one] if self.kotlin() => self.named_arguments(one, args)?,
                _ => None,
            }
        } else {
            self.arguments(args)?
        };
        // `f(*list)` has as many as there are in the list.
        let many = values.as_ref().map_or(args.len(), Vec::len);
        let fits = |f: &&Closure| {
            let params = f.of.params.as_deref().unwrap_or_default();
            let least = params
                .iter()
                .filter(|p| p.default.is_none() && !p.rest)
                .count();
            let rest = params.iter().any(|p| p.rest);
            many >= least && (rest || many <= params.len())
        };
        let mut fitting = own.iter().filter(fits);
        let one = fitting.next().filter(|_| fitting.next().is_none());
        if let Some((one, values)) = one.zip(values) {
            let one = one.clone();
            // `fun Settings.f()`
            let this = one.of.extends.then(|| {
                let first = self.receivers().next().filter(|_| !on);
                first.cloned().unwrap_or(Value::Settings)
            });
            let (value, flow) = self.call(&one, values, this, "")?;
            self.after(flow);
            return Ok(value);
        }
        for arg in args {
            let value = self.value(&arg.value)?;
            self.hand_over(&value)?;
        }
        for f in own {
            self.sometimes(|run| run.call_with_any(f))?;
        }
        Ok(self.new_unread())
    }

    /// The arguments of `f(b = 1, a = 2)` in the order of the parameters.
    fn named_arguments(&mut self, f: &Closure, args: &[Arg]) -> Done<Option<Vec<Value>>> {
        let params = f.of.params.clone().unwrap_or_default();
        let mut out: Vec<Option<Value>> = params.iter().map(|_| None).collect();
        for (k, arg) in args.iter().enumerate() {
            let value = self.value(&arg.value)?;
            let place = match &arg.name {
                Some(name) => params.iter().position(|p| p.names.first() == Some(name)),
                None => Some(k),
            };
            let place = place.and_then(|k| out.get_mut(k)).filter(|_| !arg.spread);
            let Some(place) = place.filter(|p| p.is_none()) else {
                return Ok(None);
            };
            *place = Some(value);
        }
        let mut all = Vec::new();
        for (value, param) in out.into_iter().zip(&params) {
            all.push(match (value, &param.default) {
                (Some(value), _) => value,
                (None, Some(e)) => self.value(e)?,
                (None, None) => return Ok(None),
            });
        }
        Ok(Some(all))
    }

    // ----------------------------------------------------------- scripts

    /// `apply from: "x.gradle"`, `apply { from("x.gradle") }`
    fn apply(&mut self, args: &[Arg]) -> Done<Value> {
        // What it is applied to is no project here.
        let mut from = None;
        let mut on = Value::Settings;
        let mut known = true;
        for arg in args {
            match (arg.name.as_deref(), &arg.value) {
                (Some("from"), e) => from = Some(self.value(e)?),
                (Some("to"), e) => {
                    on = self.value(e)?;
                    known &= matches!(on, Value::Settings | Value::Other | Value::Build);
                }
                (Some("plugin"), e) => {
                    let of = self.value(e)?;
                    if let Some(id) = literal(&of).map(str::to_string) {
                        self.plugin(&id)?;
                    }
                }
                (None, Expr::Closure(of)) => match &of.body[..] {
                    [Stmt::Expr(Expr::Call(None, name, args))] if name == "from" => match &args[..]
                    {
                        [
                            Arg {
                                name: None,
                                spread: false,
                                value,
                            },
                        ] => from = Some(self.value(value)?),
                        _ => known = false,
                    },
                    [Stmt::Expr(Expr::Call(None, name, args))] if name == "plugin" => {
                        self.arguments(args)?;
                    }
                    _ => known = false,
                },
                _ => known = false,
            }
        }
        if !known {
            self.open();
        }
        if let Some(from) = from {
            let folder = self.at.folder.clone();
            let file = self.path(&from, &folder);
            self.applied(file, on)?;
        }
        Ok(Value::Null)
    }

    /// Run the script `file` at its place.
    fn applied(&mut self, file: Option<Dir>, on: Value) -> Done<()> {
        self.applied = self.applied.saturating_sub(1);
        let read = self.within < MAX_APPLIED && self.applied > 0;
        let path = file.as_ref().and_then(Dir::whole).filter(|_| read);
        let found = path.and_then(|path| Some((path, (self.scripts.get)(path)?)));
        let Some((path, script)) = found else {
            self.open();
            return Ok(());
        };
        let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
        let at = Rc::new(Place {
            kotlin: script.kotlin,
            folder: folder.to_string(),
        });
        let before = (self.scope, std::mem::replace(&mut self.at, at));
        self.scopes.push(Scope {
            on: Some(on),
            top: true,
            ..Scope::default()
        });
        self.scope = self.scopes.len() - 1;
        self.within += 1;
        let region = self.world.region;
        let done = self.script(&script.script);
        self.world.region = region;
        self.within -= 1;
        (self.scope, self.at) = before;
        done
    }
}

/// Which files of a folder are asked for.
#[derive(Debug, Default)]
struct Patterns {
    /// One of these. None: all of them.
    all: Vec<String>,
    /// None of these.
    not: Vec<String>,
    /// Something else decides too.
    open: bool,
}

impl Patterns {
    fn add(&mut self, pattern: Option<&str>, not: bool) {
        let all = if not { &mut self.not } else { &mut self.all };
        // A `{` or a `[` stands for itself, as every other character does.
        let known = |p: &&str| !p.is_empty() && !p.contains('\\') && !p.contains("//");
        let pattern = pattern.map(|p| p.strip_prefix('/').unwrap_or(p));
        match pattern.filter(known) {
            // `x/` is all that is in `x`.
            Some(pattern) if pattern.ends_with('/') => all.push(format!("{pattern}**")),
            Some(pattern) => all.push(pattern.to_string()),
            None => self.open = true,
        }
    }

    /// `{ include "*/x" }`
    fn of_closure(&mut self, value: &Value) {
        let Value::Closure(closure) = value else {
            return;
        };
        for one in closure.of.body.iter() {
            let (args, not) = match one {
                Stmt::Expr(Expr::Call(None, name, args)) if name == "include" => (args, false),
                Stmt::Expr(Expr::Call(None, name, args)) if name == "exclude" => (args, true),
                _ => {
                    self.open = true;
                    continue;
                }
            };
            for arg in args {
                let text = match &arg.value {
                    Expr::Text(parts, false) if arg.name.is_none() && !arg.spread => {
                        match &parts[..] {
                            [Part::Text(text)] => Some(text.as_str()),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                self.add(text, not);
            }
        }
    }

    /// Whether the file `path` is one of them. `None`: that is not known.
    fn has(&self, path: &str) -> Option<bool> {
        let parts: Vec<&str> = path.split('/').collect();
        let is = |pattern: &String| meets(&pattern.split('/').collect::<Vec<_>>(), &parts);
        // With a folder all that is in it is left out.
        let not = |pattern: &String| {
            let pattern: Vec<&str> = pattern.split('/').collect();
            (1..=parts.len()).any(|n| meets(&pattern, &parts[..n]))
        };
        if self.not.iter().any(not) {
            return Some(false);
        }
        // Another pattern can take it in or leave it out.
        (!self.open).then(|| self.all.is_empty() || self.all.iter().any(is))
    }
}

/// Whether the parts of a path meet those of a pattern of Ant.
fn meets(pattern: &[&str], path: &[&str]) -> bool {
    // Which of the parts are met up to now, one more than their places.
    let mut met = vec![false; path.len() + 1];
    met[0] = true;
    for one in pattern {
        let mut next = vec![false; path.len() + 1];
        if *one == "**" {
            let mut any = false;
            for (k, is) in met.iter().enumerate() {
                any |= is;
                next[k] = any;
            }
        } else {
            for (k, part) in path.iter().enumerate() {
                next[k + 1] = met[k] && is_like(one, part);
            }
        }
        met = next;
    }
    met[path.len()]
}

/// Whether a name meets a pattern with `*` and `?`.
fn is_like(pattern: &str, name: &str) -> bool {
    let name: Vec<char> = name.chars().collect();
    let mut met = vec![false; name.len() + 1];
    met[0] = true;
    for c in pattern.chars() {
        let mut next = vec![false; name.len() + 1];
        let mut any = false;
        for k in 0..=name.len() {
            any |= met[k];
            next[k] = match c {
                '*' => any,
                c => k > 0 && met[k - 1] && (c == '?' || c == name[k - 1]),
            };
        }
        met = next;
    }
    met[name.len()]
}

/// What a project has that is read.
const OF_A_PROJECT: &[&str] = &[
    "name",
    "path",
    "projectDir",
    "children",
    "parent",
    "buildFileName",
    "buildFile",
];

/// Functions of the settings that a block of something else does not have.
const OF_SETTINGS: &[&str] = &[
    "include",
    "includeFlat",
    "project",
    "findProject",
    "getRootProject",
    "getSettings",
    "getGradle",
    "file",
    "File",
    "with",
    "run",
    "ext",
];

/// `getName()` is `name`.
fn property_of(name: &str, args: &[Value]) -> String {
    let rest = name.strip_prefix("get").filter(|_| args.is_empty());
    let mut chars = rest.unwrap_or_default().chars();
    match chars.next().filter(char::is_ascii_uppercase) {
        Some(first) => first.to_ascii_lowercase().to_string() + chars.as_str(),
        None => name.to_string(),
    }
}

/// The list or the map that a value is.
fn tied(value: &Value) -> Option<Tied> {
    match value {
        Value::List(at) => Some(Tied::List(*at)),
        Value::Map(at) => Some(Tied::Map(*at)),
        _ => None,
    }
}

/// Whether a value is `null`. `None`: that is not known.
fn is_null(value: &Value) -> Option<bool> {
    match value {
        Value::Null => Some(true),
        Value::Text(..)
        | Value::Number(_)
        | Value::Flag(_)
        | Value::List(_)
        | Value::Map(_)
        | Value::Entry(..)
        | Value::Folder(_)
        | Value::Project(Which::Root | Which::One(_))
        | Value::Children(_)
        | Value::Closure(_)
        | Value::Settings
        | Value::Build
        | Value::Ext(_) => Some(false),
        Value::Files(..)
        | Value::Project(_)
        | Value::Some(_)
        | Value::Other
        | Value::Plugin
        | Value::Apart
        | Value::Class(_)
        | Value::Unread(_) => None,
    }
}

/// What the assignment to a name gives a project.
fn given(name: &str) -> Option<Given> {
    match name {
        "name" | "setName" => Some(Given::Name),
        "projectDir" | "setProjectDir" => Some(Given::Dir),
        "buildFileName" | "setBuildFileName" => Some(Given::Script),
        _ => None,
    }
}

fn text(of: &str) -> Value {
    let mut out = Text::new();
    add(&mut out, Piece::Text(of.to_string()));
    Value::Text(Rc::new(out), false)
}

/// Add a part to a text.
fn add(out: &mut Text, piece: Piece) {
    match (out.last_mut(), piece) {
        (_, Piece::Text(more)) if more.is_empty() => {}
        (Some(Piece::Text(last)), Piece::Text(more)) => last.push_str(&more),
        (_, piece) => out.push(piece),
    }
}

fn length(of: &Text) -> usize {
    let long = |piece: &Piece| match piece {
        Piece::Text(text) | Piece::Folder(text) => text.len(),
        Piece::Unread(_) => 1,
    };
    of.iter().map(long).sum()
}

/// The text where all of it is known.
fn literal(value: &Value) -> Option<&str> {
    match value {
        Value::Text(text, _) => match &text[..] {
            [] => Some(""),
            [Piece::Text(text)] => Some(text),
            _ => None,
        },
        _ => None,
    }
}

/// Whether it is a text of Groovy with values in it.
fn is_soft(value: &Value) -> bool {
    matches!(value, Value::Text(_, true))
}

/// Whether it is a project, or some of them.
fn is_a_project(value: &Value) -> bool {
    matches!(
        value,
        Value::Project(_) | Value::Children(_) | Value::Settings | Value::Build
    )
}

/// Whether nothing can be changed by way of it.
fn is_plain(value: &Value) -> bool {
    matches!(
        value,
        Value::Text(..)
            | Value::Number(_)
            | Value::Flag(_)
            | Value::Null
            | Value::Folder(_)
            | Value::Other
            | Value::Class(_)
            | Value::Unread(_)
    )
}

/// Whether two texts are equal, where that can be told.
fn same_text(a: &Text, b: &Text) -> Option<bool> {
    let whole = |of: &Text| match &of[..] {
        [] => Some(String::new()),
        [Piece::Text(text)] => Some(text.clone()),
        _ => None,
    };
    if let (Some(a), Some(b)) = (whole(a), whole(b)) {
        return Some(a == b);
    }
    // They start or end in different ways.
    let differ = |a: Option<&Piece>, b: Option<&Piece>, at_the_end: bool| match (a, b) {
        (Some(Piece::Text(a)), Some(Piece::Text(b))) => {
            let n = a.len().min(b.len());
            if at_the_end {
                a.as_bytes()[a.len() - n..] != b.as_bytes()[b.len() - n..]
            } else {
                a.as_bytes()[..n] != b.as_bytes()[..n]
            }
        }
        _ => false,
    };
    let differ = differ(a.first(), b.first(), false) || differ(a.last(), b.last(), true);
    differ.then_some(false)
}

/// The file `path` in `dir`, where a `/` at its start makes no difference.
fn inside(dir: &Dir, path: &Text) -> Dir {
    let mut path = path.clone();
    if let Some(Piece::Text(first)) = path.first_mut() {
        *first = first.trim_start_matches('/').to_string();
    }
    path.retain(|piece| !matches!(piece, Piece::Text(t) if t.is_empty()));
    if matches!(path.first(), Some(Piece::Unread(_))) {
        // It stays below the folder.
        path.insert(0, Piece::Text("./".to_string()));
    }
    if matches!(path.first(), Some(Piece::Folder(_))) {
        return Dir::any();
    }
    dir.at(&path)
}
