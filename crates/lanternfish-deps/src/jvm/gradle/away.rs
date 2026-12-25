//! Build logic that is away: a part of it lies in a symbolic link or a
//! submodule, neither of which is followed. This is one rule, and it errs on
//! the side of a note.
//!
//! **Build logic** of a build is its `buildSrc`, every build that it includes
//! or that is included beside it, and what these include in turn. All their
//! projects belong to it, wherever the settings place them.
//!
//! It is **not whole** when a link or a submodule is one of these folders, is
//! above one, or can hold sources or scripts of one ([`Builds::holds`]). When
//! settings or a script do not say for certain where a build has its projects
//! or its sources, every link or submodule there counts.
//!
//! Then nothing is known of what the logic does, whatever else of it was
//! read. So a script that can use it is noted unless all in it is **Gradle's
//! own** ([`super::known`]): every plugin and every name. A plugin with a version
//! comes from outside only where no included build can be in its place: Gradle
//! ignores the version then, and refuses one for a plugin of `buildSrc`.
//!
//! What such a script applies can add to any project of its build, so all of
//! these are noted with it.
//!
//! An included build whose sources are in a folder that is not looked at is
//! there, and its scripts are read. So only the names count for that.
//!
//! **Who can use it** is what Gradle does ([`Seen`]); a note that it makes
//! impossible is none:
//!
//! - A build has no plugin and no class of its own in its scripts, nor in
//!   those of its `buildSrc`.
//! - The plugins of an included build are there for every other build that is
//!   made with it. Those of one that `pluginManagement` includes are there
//!   only for the build that has the block, but what such a build includes in
//!   the usual way is there for all.
//! - A settings script runs before the builds that it includes are known. It
//!   has the plugins of those in its `pluginManagement`, and one in a
//!   `buildSrc` those of all.
//! - The classes of an included build come with a plugin of it, also with one
//!   that is not applied (`apply false`), or by a `buildscript` block. Those of
//!   `buildSrc` are always there.

use std::collections::{BTreeSet, HashMap, HashSet};

use super::given::target_of;
use super::unread::Files;
use super::{Facts, Gradle, ScriptKind, dirname, gradle_reach, join, known, script_kind, under};
use crate::folders::Folders;
use crate::work::step;
use gradle_reach::Named;

/// Whether a build script makes plugins: then what it compiles matters to
/// whoever uses it.
fn makes_plugins(f: &Facts, words: &HashSet<String>) -> bool {
    let makers = ["groovy-gradle-plugin", "java-gradle-plugin", "kotlin-dsl"];
    let uses = f.uses.iter().any(|u| match &u.named {
        Named::Id(id) => makers.contains(&id.trim_matches('`')),
        _ => false,
    });
    uses || words.contains("gradleApi")
}

/// How much of a script is not Gradle's own.
#[derive(Clone, Copy, Default)]
struct Uses {
    /// A plugin that it applies.
    plugin: bool,
    /// The same, of those without a version.
    bare: bool,
    /// A plugin that a build here can have and that is no script.
    class: bool,
    /// A name.
    names: bool,
    /// What gives it classes.
    loads: Loads,
}

/// The plugins that a script names, not Gradle's own.
#[derive(Debug, Clone, Copy, Default)]
struct Loads {
    /// Any, applied or not.
    any: bool,
    /// One that an included build whose sources are not looked at can have:
    /// it has no version, or a script says that a build here makes it.
    here: bool,
    /// Such a one that is not applied, so that nothing else notes it.
    off: bool,
}

impl Loads {
    fn add(&mut self, o: Loads) {
        self.any |= o.any;
        self.here |= o.here;
        self.off |= o.off;
    }
}

/// The folders that the projects of the settings `f` in `root` can have, with
/// the line that names them.
pub(super) fn projects_of<'f>(
    f: &'f Facts,
    root: &'f str,
) -> impl Iterator<Item = (Option<String>, u32)> + 'f {
    f.layout.places().map(move |(dir, line)| {
        step(1);
        (join(root, &dir), line)
    })
}

/// A build of the repository; or a folder that settings name as a project,
/// which stands for every build that has it.
#[derive(Default)]
struct Place {
    includes: Vec<usize>,
    /// Those that `pluginManagement` includes.
    managed: Vec<usize>,
    /// Its `buildSrc`.
    src: Option<usize>,
    /// It may be none: only a `buildSrc` says that there is one, and the
    /// folder can be a project of the build above.
    weak: bool,
    said: Said,
}

/// What is known of a place.
#[derive(Debug, Clone, Copy, Default)]
struct Said {
    /// Its projects or sources can be anywhere.
    anywhere: bool,
    /// It can include builds that are not known.
    open: bool,
    /// The same in `pluginManagement`.
    managed_open: bool,
    /// It has a build script that makes plugins.
    makes: bool,
    /// It has a script that is a plugin, which gives whoever applies it the
    /// other classes of the build.
    gives: bool,
    /// It takes classes by a `buildscript` block.
    takes: bool,
    /// Itself, without what it uses, is not whole.
    away: bool,
    /// A script of it has something that is not Gradle's own.
    strange: bool,
    loads: Loads,
}

impl Said {
    fn add(&mut self, o: Said) {
        self.anywhere |= o.anywhere;
        self.open |= o.open;
        self.managed_open |= o.managed_open;
        self.makes |= o.makes;
        self.gives |= o.gives;
        self.takes |= o.takes;
        self.away |= o.away;
        self.strange |= o.strange;
        self.loads.add(o.loads);
    }
}

/// The places, and the folders of the repository that say whose a path is.
struct Builds<'g> {
    /// The builds, then the folders that have [`Builds::members`].
    all: Vec<Place>,
    folders: Folders<'g>,
    /// By folder: the build that has it for its root.
    roots: Vec<Option<usize>>,
    /// By folder: the nearest project that settings name, the nearest build
    /// and the nearest one that is not weak, itself included.
    near: Vec<[Option<usize>; 3]>,
    /// By folder: that project has settings of its own above the folder, so a
    /// script here is no part of the build that names the project.
    apart: Vec<bool>,
    /// The folder that is a project, and a build that has it.
    members: Vec<(usize, usize)>,
}

impl Builds<'_> {
    /// The places that a script in the folder can belong to.
    fn at(&self, path: &str) -> impl Iterator<Item = usize> + use<> {
        let near = self.folders.find(path).map(|f| match self.near[f] {
            [_, any, sure] if self.apart[f] => [None, any, sure],
            near => near,
        });
        near.into_iter().flatten().flatten()
    }

    /// The build whose root is `path`.
    fn root(&self, path: &str) -> Option<usize> {
        self.folders.find(path).and_then(|f| self.roots[f])
    }

    fn say(&mut self, places: impl Iterator<Item = usize>, said: Said) {
        for b in places {
            self.all[b].said.add(said);
        }
    }

    /// With what holds for some builds, the folders that one of these has.
    fn with_members(&self, mut has: Vec<bool>) -> Vec<bool> {
        for &(folder, b) in &self.members {
            step(1);
            has[folder] |= has[b];
        }
        has
    }
}

/// Whether a link or a submodule at `path`, as seen from its build, can hold
/// sources that Gradle compiles there, or is a script.
fn holds(path: &str) -> bool {
    let mut parts = path.split('/').peekable();
    while let Some(p) = parts.next() {
        if p == "src" && parts.peek().is_none_or(|n| *n == "main") {
            return true;
        }
    }
    path.ends_with(".gradle") || path.ends_with(".gradle.kts")
}

/// The words that say which projects and builds there are, and where.
const PLACES: &[&str] = &[
    "include",
    "includeBuild",
    "includeFlat",
    "projectDir",
    "setProjectDir",
];

/// Those of [`PLACES`] that a class only has to say so.
const SETTERS: &[&str] = &["includeBuild", "includeFlat", "setProjectDir"];

/// Whether `dir` is in a `buildSrc`: all that is there is build logic.
pub(super) fn in_src(dir: &str) -> bool {
    dir.split('/').any(|p| p == "buildSrc")
}

/// Whether `path` can be a folder of a build at all: the settings of agents
/// and editors and a text are none.
fn plausible(path: &str) -> bool {
    !path.ends_with(".md") && !path.split('/').any(|p| p.starts_with('.'))
}

/// The scripts that logic which is not whole can add to: by number, those of
/// projects and of settings. `applies`: by script, those it applies.
/// `unread`: the included builds whose sources are in no folder of those that
/// are looked at. `there`: the folders that have something of a build in them.
pub(super) fn noted(
    g: &Gradle<'_>,
    files: &Files<'_>,
    at: &HashMap<&str, usize>,
    applies: &[Vec<usize>],
    away: &[&str],
    unread: &BTreeSet<String>,
    there: &HashSet<&str>,
) -> HashSet<usize> {
    let sources = files.reach.values().any(|r| r.strange.sources);
    let mut settings = g
        .settings
        .keys()
        .filter_map(|r| Some((r, g.settings_facts(r)?)));
    let gone = settings.any(|(root, f)| {
        let mut all = f.include_builds.iter().map(|b| join(root, b));
        all.any(|d| d.is_none_or(|d| !there.contains(d.as_str())))
    });
    if away.is_empty() && !sources && unread.is_empty() && !gone {
        return HashSet::new();
    }
    let uses = uses(g, files, applies);
    let mut paths = Paths::new(g, away);
    let all = std::mem::take(&mut paths.all);
    let mut builds = Builds::new(g, &paths, all, away);
    builds.read(g, files, at, &uses);
    builds.compare(away);
    let all = &builds.all;
    let web = Web::new(all);
    let sees = web.sees(|b| all[b].said.away, |b| all[b].said);
    let included = builds.with_members(sees.projects.clone());
    let own = builds.with_members(sees.own.clone());
    // The sources of these are not read, but what plugins they have is known.
    let lost = |b: usize| paths.roots.get(b).is_some_and(|r| unread.contains(r));
    // Of these nothing is: they can have any, and be a library too.
    let gone = |b: usize| {
        let root = paths.roots.get(b).map(String::as_str);
        paths.included.contains(&b) && root.is_some_and(|r| !there.contains(r))
    };
    let none = |_: usize| Said::default();
    // Logic that is read hands on what it takes from such a build. (One in
    // `pluginManagement` is no library of it.)
    let hands_on = |b: usize| {
        let mut all_of = all[b].includes.iter();
        (all[b].said.gives || all[b].said.makes)
            && all_of.any(|&i| gone(i) || (lost(i) && !all[i].said.gives))
    };
    let scripts = web.sees(|b| gone(b) || (lost(b) && all[b].said.gives), none);
    let classes = web.sees(|b| gone(b) || (lost(b) && all[b].said.makes), none);
    let handed = web.sees(hands_on, none);
    let hidden = (0..all.len()).map(|b| {
        let said = all[b].said;
        let plugin = scripts.projects[b] || handed.projects[b];
        let class = classes.projects[b] && said.loads.off;
        (plugin && said.loads.here)
            || class
            || ((plugin || classes.projects[b]) && said.takes)
            || [&scripts, &classes, &handed].iter().any(|s| s.own[b])
    });
    let hidden = builds.with_members(hidden.collect());
    // A plugin of that logic which is a class can call what it was handed.
    let by_class = (0..all.len()).map(|b| handed.projects[b] || handed.own[b]);
    let by_class = builds.with_members(by_class.collect());

    // The classes come with a plugin, whichever script of the build has it.
    let loads = all.iter().map(|b| b.said.loads.any || b.said.takes);
    let loads = builds.with_members(loads.collect());
    let strange = |b: usize, s: usize| {
        let of = uses[s];
        (included[b] && (of.plugin || (of.names && loads[b])))
            || (own[b] && (of.bare || of.names))
            || (hidden[b] && of.names)
            || (by_class[b] && of.class)
    };
    // What settings do is for all projects, and their note says so.
    let settings = g.settings.iter().filter(|(root, s)| {
        let of = uses[**s];
        builds.root(root).is_some_and(|b| {
            (sees.settings[b] && (of.plugin || (of.names && of.loads.any)))
                || ((scripts.settings[b] || handed.settings[b]) && of.names && of.loads.here)
                || (handed.settings[b] && of.class)
                || (classes.settings[b] && of.names && of.loads.off)
        })
    });
    let mut out: HashSet<usize> = settings.map(|(_, &s)| s).collect();
    // The builds with a script that is noted. A note at the root script
    // counts for all below it.
    let mut root = vec![false; all.len()];
    let mut hit = root.clone();
    for p in &g.projects {
        for b in builds.at(&p.dir).filter(|&b| strange(b, p.script)) {
            out.insert(p.script);
            let at_root = paths.roots.get(b) == Some(&p.dir);
            root[b] |= at_root;
            hit[b] |= !at_root;
        }
    }
    for &(folder, b) in &builds.members {
        hit[b] |= hit[folder];
    }
    for (&(folder, b), (dir, _)) in builds.members.iter().zip(&paths.projects) {
        step(dir.len());
        hit[folder] |= hit[b] || (root[b] && !under(dir, &paths.roots[b]));
    }
    let hit = |p: &&super::Project| builds.at(&p.dir).any(|b| hit[b]);
    out.extend(g.projects.iter().filter(hit).map(|p| p.script));
    out
}

/// Where something is from: up to two builds, which are enough to say whether
/// there is another one than a given one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct From([Option<usize>; 2]);

/// The build that is none of those that are known.
const UNKNOWN: usize = usize::MAX;

impl From {
    /// Whether it was not there and is now.
    fn add(&mut self, b: usize) -> bool {
        let new = !self.0.contains(&Some(b));
        let free = self.0.iter_mut().find(|s| s.is_none());
        match free.filter(|_| new) {
            Some(slot) => {
                *slot = Some(b);
                true
            }
            None => false,
        }
    }

    fn all(self) -> impl Iterator<Item = usize> {
        self.0.into_iter().flatten()
    }

    fn other_than(self, b: usize) -> bool {
        self.all().any(|o| o != b)
    }
}

/// What each `has`, and all that is reached from it: `to`, by number. One
/// changes twice at most.
fn carry(to: &[Vec<usize>], mut has: Vec<From>) -> Vec<From> {
    let mut open: Vec<usize> = (0..has.len())
        .filter(|&n| has[n].all().count() > 0)
        .collect();
    while let Some(n) = open.pop() {
        let from = has[n];
        for &t in &to[n] {
            step(1);
            let mut new = false;
            for b in from.all() {
                new |= has[t].add(b);
            }
            if new {
                open.push(t);
            }
        }
    }
    has
}

/// [`carry`] of what has no place it is from.
fn reached(to: &[Vec<usize>], has: impl Iterator<Item = bool>) -> Vec<bool> {
    let from = |h: bool| From([h.then_some(0), None]);
    let has = carry(to, has.map(from).collect());
    has.into_iter().map(|h| h.all().count() > 0).collect()
}

/// Which builds are made with which.
struct Web<'a> {
    all: &'a [Place],
    /// By build, those that are made with it: they hand on its classes.
    users: Vec<Vec<usize>>,
    /// By build, those that include it, and the other way round, there with
    /// its `buildSrc`.
    up: Vec<Vec<usize>>,
    down: Vec<Vec<usize>>,
    /// By build, the one it is the `buildSrc` of, or itself.
    family: Vec<usize>,
    /// It is a `buildSrc`, or one includes it.
    of_src: Vec<bool>,
}

/// Which builds can use something that a part of the logic has.
struct Seen {
    /// Those whose projects can, by a plugin.
    projects: Vec<bool>,
    /// Those whose settings can.
    settings: Vec<bool>,
    /// Those whose `buildSrc` has it.
    own: Vec<bool>,
}

impl<'a> Web<'a> {
    fn new(all: &'a [Place]) -> Self {
        let mut users = vec![Vec::new(); all.len()];
        let mut up = users.clone();
        let mut down = users.clone();
        let mut family: Vec<usize> = (0..all.len()).collect();
        for (b, of) in all.iter().enumerate() {
            // The sources of a build do not see its `buildSrc`; its scripts do.
            // What `pluginManagement` includes is no library for them.
            let libraries = of.includes.iter().copied();
            for i in libraries.chain(of.src.filter(|_| of.said.strange)) {
                step(1);
                users[i].push(b);
            }
            let included = of.includes.iter().chain(&of.managed).copied();
            for i in included {
                step(1);
                up[i].push(b);
                down[b].push(i);
            }
            down[b].extend(of.src);
            // One in another: `buildSrc/buildSrc`.
            let mut above = b;
            while let Some(src) = all[above].src {
                step(1);
                family[src] = family[b];
                above = src;
            }
        }
        let src: HashSet<usize> = all.iter().filter_map(|p| p.src).collect();
        let of_src = reached(&down, (0..all.len()).map(|b| src.contains(&b)));
        Web {
            all,
            users,
            up,
            down,
            family,
            of_src,
        }
    }

    /// Who can use what the builds `gone` have. `said`: which builds include
    /// some that are not known.
    fn sees(&self, gone: impl Fn(usize) -> bool, said: impl Fn(usize) -> Said) -> Seen {
        let count = self.all.len();
        let from = |b: usize| From([gone(b).then(|| self.family[b]), None]);
        let gone = carry(&self.users, (0..count).map(from).collect());
        let add = |to: &mut From, more: From| {
            for b in more.all() {
                to.add(b);
            }
        };
        // What is included in the usual way is there for all builds that some
        // build is made with.
        let mut below = vec![From::default(); count];
        for (b, of) in self.all.iter().enumerate() {
            for &i in &of.includes {
                step(1);
                add(&mut below[b], gone[i]);
            }
            if said(b).open {
                below[b].add(UNKNOWN);
            }
        }
        let below = carry(&self.up, below);
        let around = carry(&self.down, below.clone());
        let mut seen = Seen {
            projects: Vec::with_capacity(count),
            settings: Vec::with_capacity(count),
            own: Vec::with_capacity(count),
        };
        for (b, of) in self.all.iter().enumerate() {
            let mut managed = From::default();
            for &i in &of.managed {
                step(1);
                add(&mut managed, gone[i]);
                add(&mut managed, below[i]);
            }
            if said(b).managed_open {
                managed.add(UNKNOWN);
            }
            let other = |from: From| from.other_than(self.family[b]);
            let all = other(around[b]);
            // What its `buildSrc` includes is there for its own projects.
            let by_src = of.src.is_some_and(|s| other(below[s]));
            seen.projects.push(all || other(managed) || by_src);
            seen.settings
                .push(other(managed) || (all && self.of_src[b]));
            seen.own
                .push(of.src.is_some_and(|s| gone[s] != From::default()));
        }
        seen
    }
}

/// What each script uses, also through the scripts that it applies.
fn uses(g: &Gradle<'_>, files: &Files<'_>, applies: &[Vec<usize>]) -> Vec<Uses> {
    let has_version = |p: &super::CatPlugin| {
        let raw = p.version.as_ref().map_or("", |v| v.raw.as_str());
        !raw.is_empty() && raw != "unspecified"
    };
    // By build, the plugins that something there gives a version.
    let mut versions: HashSet<(String, &str)> = HashSet::new();
    for s in &g.scripts {
        let root = g.build_root(dirname(&s.file.path));
        let with = s.facts.plugins.iter().filter(|u| u.version.is_some());
        let ids = with.filter_map(|u| u.id.as_deref());
        for id in ids.chain(s.facts.managed.iter().map(String::as_str)) {
            step(root.len());
            versions.insert((root.clone(), id));
        }
    }
    for (dir, named) in &g.catalog_at {
        for c in named.values().filter_map(|&c| g.catalogs.get(c)) {
            for p in c.plugins.values().filter(|p| has_version(p)) {
                step(dir.len());
                versions.insert((dir.clone(), &p.id));
            }
        }
    }
    let known = Known::new(g, files);
    let named = |r: &gradle_reach::Reach| r.strange.calls || (known.sets && r.strange.names);
    let of = |s: &super::Script<'_>| {
        let reach = files.reach.get(s.file.path.as_str());
        let mut out = Uses {
            names: reach.is_some_and(named),
            ..Uses::default()
        };
        let dir = dirname(&s.file.path);
        let root = g.build_root(dir);
        let applied = s.facts.uses.iter().map(|u| (&u.named, true));
        let off = s.facts.off.iter().map(|n| (n, false));
        for (named, applied) in applied.chain(off) {
            step(root.len());
            let versioned = |id: &str| versions.contains(&(root.clone(), id));
            // Its id, and whether it has a version.
            let (id, pinned) = match named {
                Named::Id(id) if gradle_reach::is_core_plugin(id) => continue,
                Named::Id(id) => (Some(id.as_str()), versioned(id)),
                Named::Alias(catalog, alias) => {
                    let near = g.catalog_near(dir, catalog.as_deref().unwrap_or("libs"));
                    let p = near.and_then(|c| c.plugins.get(&super::alias_key(alias)));
                    let pinned = p.is_some_and(|p| has_version(p) || versioned(&p.id));
                    (p.map(|p| p.id.as_str()), pinned)
                }
                Named::Class(_) | Named::Computed => (None, false),
            };
            out.plugin |= applied;
            out.bare |= applied && !pinned;
            let here = !pinned || id.is_none_or(|id| known.makes(id));
            let script =
                |id: &str| g.conventions.contains_key(id) || known.for_settings.contains_key(id);
            out.class |= applied && here && !id.is_some_and(script);
            // A script that is a plugin of settings has names of its own.
            let settings = script_kind(&s.file.path) == Some(ScriptKind::Settings);
            let calls = |id: &str| known.for_settings.get(id) == Some(&true);
            out.names |= applied && settings && id.is_some_and(calls);
            out.loads.add(Loads {
                any: true,
                here,
                off: here && !applied,
            });
        }
        out
    };
    let own: Vec<Uses> = g.scripts.iter().map(of).collect();
    let mut used_by: Vec<Vec<usize>> = vec![Vec::new(); own.len()];
    for (s, all) in applies.iter().enumerate() {
        for &t in all {
            step(1);
            if let Some(u) = used_by.get_mut(t) {
                u.push(s);
            }
        }
    }
    // Whoever applies a script has what it has.
    let carry = |has: fn(&Uses) -> bool| reached(&used_by, own.iter().map(has));
    let plugin = carry(|u| u.plugin);
    let bare = carry(|u| u.bare);
    let class = carry(|u| u.class);
    let names = carry(|u| u.names);
    let all = own.iter().enumerate().map(|(s, u)| Uses {
        plugin: plugin[s],
        bare: bare[s],
        class: class[s],
        names: names[s],
        loads: u.loads,
    });
    all.collect()
}

/// The plugins that some build of the repository makes, as far as the scripts
/// say.
struct Known<'g> {
    ids: HashSet<&'g str>,
    /// One has an id that is computed: it can be any.
    any: bool,
    /// One that is a script gives its projects functions of any name.
    sets: bool,
    /// Those of settings that are scripts: whether one, or another that it
    /// applies, has a name that is not Gradle's own.
    for_settings: HashMap<&'g str, bool>,
}

impl<'g> Known<'g> {
    fn new(g: &'g Gradle<'_>, files: &'g Files<'_>) -> Self {
        let mut ids: HashSet<&str> = g.conventions.keys().map(String::as_str).collect();
        let mut any = false;
        let own = g.conventions.values().filter_map(|&s| g.scripts.get(s));
        let own = own.map(|s| s.file.path.as_str());
        let sets = own.chain(files.settings_plugins.iter().map(|(p, _)| *p));
        let sets = sets.filter_map(|p| files.reach.get(p)).any(|r| {
            step(known::SETS.len());
            known::SETS.iter().any(|w| r.words.contains(*w))
        });
        let name_of = |path: &'g str| {
            let name = super::basename(path);
            let name = name.strip_suffix(".kts").unwrap_or(name);
            name.strip_suffix(".settings.gradle")
        };
        let plugins = &files.settings_plugins;
        let at: HashMap<&str, usize> = plugins
            .iter()
            .enumerate()
            .filter_map(|(n, (path, _))| Some((name_of(path)?, n)))
            .collect();
        ids.extend(at.keys());
        let mut used_by: Vec<Vec<usize>> = vec![Vec::new(); plugins.len()];
        for (n, (_, facts)) in plugins.iter().enumerate() {
            for u in &facts.uses {
                step(1);
                if let Named::Id(id) = &u.named
                    && let Some(&used) = at.get(id.as_str())
                {
                    used_by[used].push(n);
                }
            }
        }
        let names = plugins.iter().map(|(path, _)| {
            let reach = files.reach.get(path);
            reach.is_some_and(|r| r.strange.calls || (sets && r.strange.names))
        });
        let names = reached(&used_by, names);
        // Two builds can have one of the same name.
        let mut for_settings: HashMap<&str, bool> = HashMap::new();
        for ((path, _), &calls) in plugins.iter().zip(&names) {
            step(1);
            if let Some(name) = name_of(path) {
                *for_settings.entry(name).or_default() |= calls;
            }
        }
        for (_, named, _) in &files.registered {
            step(1);
            match named {
                Named::Id(id) => {
                    ids.insert(id);
                }
                _ => any = true,
            }
        }
        Known {
            ids,
            any,
            sets,
            for_settings,
        }
    }

    fn makes(&self, id: &str) -> bool {
        self.any || self.ids.contains(id)
    }
}

/// The folder of the builds outside of the repository; a path in it has none
/// of this name.
const OUTSIDE: &str = "..";

/// The folders of builds and projects, by their paths.
#[derive(Default)]
struct Paths {
    /// The folder of each build, in order.
    roots: Vec<String>,
    at: HashMap<String, usize>,
    all: Vec<Place>,
    /// Those that some settings include.
    included: HashSet<usize>,
    /// The folders of the projects that settings name, with the build.
    projects: Vec<(String, usize)>,
}

impl Paths {
    fn build(&mut self, root: &str) -> usize {
        step(root.len());
        if let Some(&b) = self.at.get(root) {
            return b;
        }
        self.at.insert(root.to_string(), self.roots.len());
        self.roots.push(root.to_string());
        self.all.push(Place::default());
        self.roots.len() - 1
    }

    fn new(g: &Gradle<'_>, away: &[&str]) -> Self {
        let mut p = Paths::default();
        p.build("");
        for root in g.settings.keys() {
            let b = p.build(root);
            let Some(f) = g.settings_facts(root) else {
                continue;
            };
            for (n, dir) in f.include_builds.iter().enumerate() {
                // All that are outside of the repository are one.
                let i = p.build(join(root, dir).as_deref().unwrap_or(OUTSIDE));
                p.included.insert(i);
                let of = &mut p.all[b];
                match f.managed_builds.binary_search(&n) {
                    Ok(_) => of.managed.push(i),
                    Err(_) => of.includes.push(i),
                }
            }
            let dirs = projects_of(f, root).filter_map(|(dir, _)| dir);
            p.projects.extend(dirs.map(|dir| (dir, b)));
            p.all[b].said = Said {
                anywhere: f.layout.has_more(),
                open: f.include_unread,
                managed_open: f.managed_unread,
                ..Said::default()
            };
        }
        // Settings that are a link can include anything.
        for path in away {
            if script_kind(path) == Some(ScriptKind::Settings) {
                let b = p.build(dirname(path));
                p.all[b].said.open = true;
            }
        }
        // Whoever has a `buildSrc` is a build, also without settings.
        for path in away {
            let src = path.split('/').position(|s| s == "buildSrc");
            if let Some(n) = src.filter(|n| *n > 0) {
                let end: usize = path.split('/').take(n).map(|s| s.len() + 1).sum();
                let known = p.roots.len();
                let b = p.build(&path[..end - 1]);
                p.all[b].weak = b >= known;
            }
        }
        for b in 0..p.roots.len() {
            if p.roots[b] == OUTSIDE {
                continue;
            }
            let src = |root: &str| join(root, "buildSrc").unwrap_or_default();
            let first = src(&p.roots[b]);
            let second = src(&first);
            let (first, second) = (p.build(&first), p.build(&second));
            p.all[b].src = Some(first);
            p.all[first].src = Some(second);
        }
        for b in &mut p.all {
            for all in [&mut b.includes, &mut b.managed] {
                all.sort_unstable();
                all.dedup();
            }
        }
        p
    }
}

impl<'g> Builds<'g> {
    fn new(g: &'g Gradle<'_>, paths: &'g Paths, mut all: Vec<Place>, away: &[&'g str]) -> Self {
        let scripts = g.scripts.iter().map(|s| dirname(&s.file.path));
        let named = paths
            .roots
            .iter()
            .chain(paths.projects.iter().map(|p| &p.0));
        let named = named.map(String::as_str).chain(away.iter().copied());
        let folders = Folders::new(named.chain(scripts));
        let mut project: Vec<Option<usize>> = vec![None; folders.len()];
        let mut members = Vec::new();
        for (dir, b) in &paths.projects {
            if let Some(p) = folders.find(dir).and_then(|f| project.get_mut(f)) {
                let place = *p.get_or_insert_with(|| {
                    all.push(Place::default());
                    all.len() - 1
                });
                members.push((place, *b));
            }
        }
        let root = |f| {
            step(folders.path(f).len());
            paths.at.get(folders.path(f)).copied()
        };
        let roots: Vec<Option<usize>> = (0..folders.len()).map(root).collect();
        let mut near: Vec<[Option<usize>; 3]> = Vec::with_capacity(folders.len());
        let mut apart: Vec<bool> = Vec::with_capacity(folders.len());
        for (f, (project, root)) in project.iter().zip(&roots).enumerate() {
            let sure = |b: &usize| !all[*b].weak;
            let above = folders.above(f);
            let mut now = above.map_or([None; 3], |a| near[a]);
            now[0] = project.or(now[0]);
            now[1] = root.or(now[1]);
            now[2] = root.filter(sure).or(now[2]);
            let below = above.is_some_and(|a| apart[a] || roots[a].is_some_and(|b| sure(&b)));
            apart.push(project.is_none() && (below || root.as_ref().is_some_and(sure)));
            near.push(now);
        }
        Builds {
            all,
            folders,
            roots,
            near,
            apart,
            members,
        }
    }

    /// What the scripts of each build say of it.
    fn read(
        &mut self,
        g: &Gradle<'_>,
        files: &Files<'_>,
        at: &HashMap<&str, usize>,
        uses: &[Uses],
    ) {
        let applied: HashMap<usize, &gradle_reach::Reach> = at
            .iter()
            .filter_map(|(path, &s)| Some((s, files.reach.get(path)?)))
            .collect();
        // A plugin of settings can say the same for whoever applies it.
        let says = |words: &HashSet<String>, of: &[&str]| of.iter().any(|w| words.contains(*w));
        let mut plugins = files.settings_plugins.iter();
        let mut classes = files.logic.iter().flat_map(|l| &l.of.defines);
        let by_plugin = plugins.any(|(p, _)| {
            let reach = files.reach.get(p);
            reach.is_some_and(|r| says(&r.words, PLACES))
        }) || classes.any(|d| says(&d.words, SETTERS));
        for (s, uses) in g.scripts.iter().zip(uses) {
            let path = s.file.path.as_str();
            let Some(reach) = files.reach.get(path) else {
                continue;
            };
            let dir = dirname(path);
            let kind = script_kind(path);
            if kind == Some(ScriptKind::Settings) {
                // The script that settings apply can say more of the projects.
                let more = reach.applies.iter().any(|(_, t)| {
                    let of = target_of(at, dir, dir, t).and_then(|t| applied.get(&t));
                    of.is_none_or(|of| says(&of.words, PLACES))
                }) || (by_plugin && uses.plugin);
                if let Some(b) = self.root(dir) {
                    self.all[b].said.open |= more;
                    self.all[b].said.loads.add(uses.loads);
                }
                continue;
            }
            let lost = !reach.applies.is_empty() && {
                let root = g.build_root(dir);
                let mut all = reach.applies.iter();
                all.any(|(_, t)| target_of(at, dir, &root, t).is_none())
            };
            let makes = kind == Some(ScriptKind::Build)
                && (in_src(dir) || makes_plugins(&s.facts, &reach.words));
            let said = Said {
                anywhere: lost || (makes && reach.words.contains("sourceSets")),
                // Sources of the logic that are not read, even when they are
                // there.
                away: makes && reach.strange.sources,
                makes,
                gives: kind == Some(ScriptKind::Convention),
                takes: reach.words.contains("buildscript"),
                strange: uses.bare || uses.names,
                loads: uses.loads,
                ..Said::default()
            };
            self.say(self.at(dir), said);
        }
    }

    /// Mark the builds that a link or a submodule makes less than whole.
    fn compare(&mut self, away: &[&str]) {
        let gone = Said {
            away: true,
            ..Said::default()
        };
        let mut places: Vec<usize> = away.iter().filter_map(|p| self.folders.find(p)).collect();
        places.sort_unstable();
        // Of a link below a link, which no real tree has, the upper one counts.
        let mut end = 0usize;
        for f in places {
            let from = f.max(end);
            end = end.max(self.folders.below(f).end);
            // The folders of builds and projects that are away with it.
            for f in from..end {
                step(1);
                let project = self.near[f][0].filter(|_| {
                    let above = self.folders.above(f);
                    above.and_then(|a| self.near[a][0]) != self.near[f][0]
                });
                self.say(project.into_iter().chain(self.roots[f]), gone);
            }
            let path = self.folders.path(f);
            let said = Said {
                away: holds(path),
                ..Said::default()
            };
            self.say(self.near[f].into_iter().flatten(), said);
        }
        for &(folder, b) in &self.members {
            let said = self.all[folder].said;
            self.all[b].said.add(said);
        }
        let any = away.iter().any(|p| plausible(p));
        for b in &mut self.all {
            let s = &mut b.said;
            s.open &= any;
            s.managed_open &= any;
            s.away |= s.open || (s.anywhere && any);
        }
    }
}
