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

use std::collections::{BTreeSet, HashMap, HashSet};

use super::given::target_of;
use super::unread::Files;
use super::{Facts, Gradle, ScriptKind, dirname, gradle_reach, join, script_kind, under};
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
#[derive(Clone, Copy)]
struct Uses {
    /// A plugin or a name.
    any: bool,
    /// The same, less the plugins with a version.
    more: bool,
    /// A name.
    names: bool,
}

/// The projects that the settings `f` in `root` name, with the line. Of two
/// places for one the last counts.
pub(super) fn projects_of<'f>(
    f: &'f Facts,
    root: &'f str,
) -> impl Iterator<Item = (Option<String>, u32)> + 'f {
    let mut moved: HashMap<&str, &str> = HashMap::new();
    for (path, dir) in &f.project_dirs {
        step(1);
        moved.insert(path, dir);
    }
    let below = f.includes.iter().map(|i| (i, false));
    let beside = f.include_flat.iter().map(|i| (i, true));
    below.chain(beside).map(move |((path, line), flat)| {
        step(1);
        let name = path.trim_start_matches(':');
        let dir = match moved.get(path.as_str()) {
            Some(d) => (*d).to_string(),
            None if flat => format!("../{name}"),
            None => name.replace(':', "/"),
        };
        (join(root, &dir), *line)
    })
}

/// A build of the repository; or a folder that settings name as a project,
/// which stands for every build that has it.
#[derive(Default)]
struct Place {
    includes: Vec<usize>,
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
}

impl Said {
    fn add(&mut self, o: Said) {
        self.anywhere |= o.anywhere;
        self.open |= o.open;
        self.makes |= o.makes;
        self.gives |= o.gives;
        self.takes |= o.takes;
        self.away |= o.away;
        self.strange |= o.strange;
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
/// are looked at.
pub(super) fn noted(
    g: &Gradle<'_>,
    files: &Files<'_>,
    at: &HashMap<&str, usize>,
    applies: &[Vec<usize>],
    away: &[&str],
    unread: &BTreeSet<String>,
) -> HashSet<usize> {
    let sources = files.reach.values().any(|r| r.strange.sources);
    if away.is_empty() && !sources && unread.is_empty() {
        return HashSet::new();
    }
    let uses = uses(g, files, applies);
    let mut paths = Paths::new(g, away);
    let all = std::mem::take(&mut paths.all);
    let mut builds = Builds::new(g, &paths, all, away);
    builds.read(g, files, at, &uses);
    builds.compare(away);
    let all = &builds.all;
    let users = users(all);
    let gone = carry(&users, all.iter().map(|b| b.said.away).collect());
    let open = all.iter().map(|b| b.said.open).collect();
    let own = all.iter().map(|b| b.src.is_some_and(|s| gone[s])).collect();
    let included = builds.with_members(sees(all, &gone, open));
    let own = builds.with_members(own);
    // The classes of a build come with a plugin that is applied. One that is
    // not read is noted for itself, and a `buildscript` block needs none.
    let classes = |b: &Place, i: usize| {
        let of = all[i].said;
        unread.contains(&paths.roots[i]) && (of.gives || (b.said.takes && of.makes))
    };
    let hidden = all
        .iter()
        .map(|b| b.includes.iter().any(|&i| classes(b, i)));
    let hidden: Vec<bool> = hidden.collect();
    let hidden = sees(all, &carry(&users, hidden.clone()), hidden);
    let hidden = builds.with_members(hidden);

    let strange = |b: usize, s: usize| {
        let of = uses[s];
        (included[b] && of.any) || (own[b] && of.more) || (hidden[b] && of.names)
    };
    // What settings do is for all projects, and their note says so.
    let settings = g.settings.iter().filter(|(root, s)| {
        let b = builds.root(root);
        b.is_some_and(|b| (included[b] && uses[**s].any) || (hidden[b] && uses[**s].names))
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

/// What `has` something, and all that is reached from it: `to`, by number.
fn carry(to: &[Vec<usize>], mut has: Vec<bool>) -> Vec<bool> {
    let mut open: Vec<usize> = (0..has.len()).filter(|&n| has[n]).collect();
    while let Some(n) = open.pop() {
        for &t in &to[n] {
            step(1);
            if !std::mem::replace(&mut has[t], true) {
                open.push(t);
            }
        }
    }
    has
}

/// By build, those that are made with it.
fn users(all: &[Place]) -> Vec<Vec<usize>> {
    let mut users: Vec<Vec<usize>> = vec![Vec::new(); all.len()];
    for (b, of) in all.iter().enumerate() {
        // The sources of a build do not see its `buildSrc`; its scripts do.
        let src = of.src.filter(|_| of.said.strange);
        for i in of.includes.iter().copied().chain(src) {
            step(1);
            users[i].push(b);
        }
    }
    users
}

/// The builds that see an included one of `gone`: those that include it, and
/// all that is included beside it, with their `buildSrc`.
fn sees(all: &[Place], gone: &[bool], mut has: Vec<bool>) -> Vec<bool> {
    let mut to = Vec::with_capacity(all.len());
    for (b, has) in all.iter().zip(&mut has) {
        *has |= b.includes.iter().any(|&i| gone[i]);
        to.push(b.includes.iter().copied().chain(b.src).collect());
    }
    carry(&to, has)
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
    let of = |s: &super::Script<'_>| {
        let reach = files.reach.get(s.file.path.as_str());
        let mut out = Uses {
            names: reach.is_some_and(|r| r.strange.names),
            more: reach.is_some_and(|r| r.strange.names),
            any: false,
        };
        let dir = dirname(&s.file.path);
        let root = g.build_root(dir);
        for u in &s.facts.uses {
            step(root.len());
            let versioned = |id: &str| versions.contains(&(root.clone(), id));
            let known = match &u.named {
                Named::Id(id) if gradle_reach::is_core_plugin(id) => continue,
                Named::Id(id) => versioned(id),
                Named::Alias(catalog, alias) => g
                    .catalog_near(dir, catalog.as_deref().unwrap_or("libs"))
                    .and_then(|c| c.plugins.get(&super::alias_key(alias)))
                    .is_some_and(|p| has_version(p) || versioned(&p.id)),
                Named::Class(_) | Named::Computed => false,
            };
            out.any = true;
            out.more |= !known;
        }
        out.any |= out.more;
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
    let carry = |has: fn(&Uses) -> bool| carry(&used_by, own.iter().map(has).collect());
    let (any, more, names) = (carry(|u| u.any), carry(|u| u.more), carry(|u| u.names));
    let all = any.into_iter().zip(more).zip(names);
    all.map(|((any, more), names)| Uses { any, more, names })
        .collect()
}

/// The folders of builds and projects, by their paths.
#[derive(Default)]
struct Paths {
    /// The folder of each build, in order.
    roots: Vec<String>,
    at: HashMap<String, usize>,
    all: Vec<Place>,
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
            for i in f.include_builds.iter().filter_map(|d| join(root, d)) {
                let i = p.build(&i);
                p.all[b].includes.push(i);
            }
            let dirs = projects_of(f, root).filter_map(|(dir, _)| dir);
            p.projects.extend(dirs.map(|dir| (dir, b)));
            p.all[b].said = Said {
                anywhere: f.names_unread || f.places_unread,
                open: f.include_unread,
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
            let src = |root: &str| join(root, "buildSrc").unwrap_or_default();
            let first = src(&p.roots[b]);
            let second = src(&first);
            let (first, second) = (p.build(&first), p.build(&second));
            p.all[b].src = Some(first);
            p.all[first].src = Some(second);
        }
        for b in &mut p.all {
            b.includes.sort_unstable();
            b.includes.dedup();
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
                }) || (by_plugin && uses.any);
                if let Some(b) = self.root(dir).filter(|_| more) {
                    self.all[b].said.open = true;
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
                strange: uses.more,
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
            s.away |= s.open || (s.anywhere && any);
        }
    }
}
