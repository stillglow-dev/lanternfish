//! Which scripts may add a dependency that has no row, over a whole build.
//!
//! [`gradle_reach`] says what one file does. Here the files are linked: a
//! script applies scripts and plugins, a plugin is a script or a class of
//! the build logic, and a class uses helpers, other plugins and scripts.
//! What one of them adds counts for everything that uses it. The rows of a
//! convention script are read for the projects that apply it; those of a
//! script that is applied by path, by a class or by settings are not.
//!
//! Every link is looked at once ([`Links::settle`]), so the work grows with
//! the size of the build and not with its square.

use std::collections::{BTreeSet, HashMap, HashSet};

use super::cond::Asked;
use super::given::target_of;
use super::{
    Applied, Excl, Facts, Gradle, On, Out, Placed, Project, ScriptKind, Spread, alias_key, away,
    basename, dirname, gradle_reach, join, logic_dir, script_kind,
};
use crate::folders::Starts;
use crate::model::{DiagCode, Severity, not_in_full};
use crate::parser::{Gitlink, ups};
use crate::work::step;
use gradle_reach::{Named, Reach};

/// A source file of the build logic.
pub(super) struct LogicSource {
    /// The folder of its project.
    pub(super) dir: String,
    pub(super) of: gradle_reach::Source,
}

/// What the files of a build hold, beside [`Gradle`].
#[derive(Default)]
pub(super) struct Files<'a> {
    /// By path: every script, also the settings plugins that [`Gradle`]
    /// does not have.
    pub(super) reach: HashMap<&'a str, Reach>,
    /// What the settings plugins apply, by path.
    pub(super) settings_plugins: Vec<(&'a str, Facts)>,
    pub(super) logic: Vec<LogicSource>,
    /// The plugins that build scripts register: the folder of the script,
    /// the id and the name of the class.
    pub(super) registered: Vec<(&'a str, Named, Option<String>)>,
}

/// Most convention plugins that one project is read with. A project with
/// more is noted.
pub(in crate::jvm) const MAX_CONVENTIONS: usize = 256;

/// Most uses of one by another that are followed for one project. A project
/// with more is noted.
pub(in crate::jvm) const MAX_FOLLOWED: usize = 4096;

/// Most filters of cross-project blocks that are compared with every
/// project. A plugin behind a later one counts for all of them.
pub(in crate::jvm) const MAX_FILTERS: usize = 64;

/// The folders of `dirs` and all above them. Each is looked at once.
fn all_ups<'d>(dirs: impl Iterator<Item = &'d str>) -> HashSet<&'d str> {
    let mut out = HashSet::new();
    for d in dirs {
        for u in ups(d) {
            if !out.insert(u) {
                break;
            }
        }
    }
    out
}

/// What a plugin is that something applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plugin {
    /// One of Gradle's own, or one with a version: it comes from outside.
    Outside,
    /// A script plugin of the build logic, by its index.
    Script(usize),
    /// One that a build script of this snapshot registers.
    Registered(usize),
    /// None of these: it may be a class of the build logic.
    Unknown,
    /// An alias that is in no catalog.
    NoAlias,
    /// A class, whose name says which.
    Class,
    /// Named by an expression.
    Computed,
}

/// Finds what a [`Named`] plugin is.
struct Plugins<'g> {
    /// Id by alias, over every catalog: for the build logic, whose catalogs
    /// its settings can take from anywhere.
    aliases: HashMap<&'g str, &'g str>,
    /// Ids that something gives a version.
    versioned: HashSet<&'g str>,
    /// Ids that are registered, with their place in `Files::registered`.
    registered: HashMap<String, usize>,
    /// The places there of those whose id is not known: they can have any.
    unnamed: Vec<usize>,
    /// Whether an included build has one of these: Gradle ignores the version
    /// of its plugins, so that a version says nothing then.
    any_id: bool,
}

impl<'g> Plugins<'g> {
    fn new(g: &'g Gradle<'_>, files: &Files<'_>) -> Self {
        let mut p = Plugins {
            aliases: HashMap::new(),
            versioned: HashSet::new(),
            registered: HashMap::new(),
            unnamed: Vec::new(),
            any_id: false,
        };
        // An included build can give its plugins the version "unspecified".
        let pinned = |raw: &str| !raw.is_empty() && raw != "unspecified";
        for c in &g.catalogs {
            for (alias, pl) in &c.plugins {
                step(1);
                p.aliases.entry(alias).or_insert(&pl.id);
                if pl.version.as_ref().is_some_and(|v| pinned(&v.raw)) {
                    p.versioned.insert(&pl.id);
                }
            }
        }
        for f in g.scripts.iter().map(|s| &s.facts) {
            p.versioned.extend(f.managed.iter().map(String::as_str));
            let ids = f.plugins.iter().filter(|u| u.version.is_some());
            p.versioned.extend(ids.filter_map(|u| u.id.as_deref()));
        }
        // Only a build that this one includes can make a plugin for it. One
        // that is not known can be any.
        let any = g.settings.keys().any(|root| {
            g.settings_facts(root).is_some_and(|f| {
                f.include_unread || f.include_builds.iter().any(|b| join(root, b).is_none())
            })
        });
        let included: HashSet<&str> = g.included.iter().map(String::as_str).collect();
        for (i, (dir, named, _)) in files.registered.iter().enumerate() {
            if !any && logic_dir(dir).is_none() && !ups(dir).any(|d| included.contains(d)) {
                continue;
            }
            match p.id(g, dir, named, true) {
                Some(id) => {
                    p.registered.entry(id.to_string()).or_insert(i);
                }
                None => {
                    p.unnamed.push(i);
                    p.any_id |= !away::in_src(dir);
                }
            }
        }
        p
    }

    /// The id that `named` stands for in a script of `dir`. `logic`: a file
    /// of the build logic, which may use a catalog of another folder.
    fn id<'n>(&self, g: &'n Gradle<'_>, dir: &str, named: &'n Named, logic: bool) -> Option<&'n str>
    where
        'g: 'n,
    {
        match named {
            Named::Id(id) => Some(id),
            Named::Alias(catalog, alias) => {
                let key = alias_key(alias);
                let name = catalog.as_deref().unwrap_or("libs");
                let near = g.catalog_near(dir, name);
                match near.and_then(|c| c.plugins.get(&key)) {
                    Some(pl) => Some(&pl.id),
                    None if logic => self.aliases.get(key.as_str()).copied(),
                    None => None,
                }
            }
            Named::Class(_) | Named::Computed => None,
        }
    }

    fn find(&self, g: &Gradle<'_>, dir: &str, named: &Named, logic: bool) -> Plugin {
        let Some(id) = self.id(g, dir, named, logic) else {
            return match named {
                Named::Alias(..) => Plugin::NoAlias,
                Named::Class(_) => Plugin::Class,
                _ => Plugin::Computed,
            };
        };
        match g.convention_near(dir, id) {
            Ok(Some(s)) => return Plugin::Script(s),
            Ok(None) => {}
            // One of several, and nothing says which.
            Err(()) => return Plugin::Computed,
        }
        if let Some(&r) = self.registered.get(id) {
            Plugin::Registered(r)
        } else if gradle_reach::is_core_plugin(id) || (self.versioned.contains(id) && !self.any_id)
        {
            Plugin::Outside
        } else {
            Plugin::Unknown
        }
    }
}

/// What is known of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Is {
    /// It may add a dependency that has no row.
    Adds,
    /// That, or it declares one: whoever does not read its rows misses it.
    Declares,
}

/// Why a script is noted.
type Why = (Option<u32>, &'static str);

/// `from` uses something: when that thing `on`, then `from` is `gives`.
struct Link {
    from: usize,
    on: Is,
    gives: Is,
    why: Why,
}

/// Every file and name of the build, and what uses what.
#[derive(Default)]
struct Links {
    /// By the thing that is used.
    used_by: Vec<Vec<Link>>,
    adds: Vec<Option<Why>>,
    declares: Vec<bool>,
    todo: Vec<(usize, Is)>,
}

impl Links {
    fn node(&mut self) -> usize {
        self.used_by.push(Vec::new());
        self.adds.push(None);
        self.declares.push(false);
        self.adds.len() - 1
    }

    fn link(&mut self, from: usize, to: usize, on: Is, gives: Is, why: Why) {
        if let Some(l) = self.used_by.get_mut(to) {
            l.push(Link {
                from,
                on,
                gives,
                why,
            });
        }
    }

    fn mark(&mut self, n: usize, is: Is, why: Why) {
        if is == Is::Adds
            && let Some(a @ None) = self.adds.get_mut(n)
        {
            *a = Some(why);
            self.todo.push((n, Is::Adds));
        }
        if let Some(d @ false) = self.declares.get_mut(n) {
            *d = true;
            self.todo.push((n, Is::Declares));
        }
    }

    /// Carry every mark along the links. A file gets each of its two marks
    /// once, so a link is looked at twice at most.
    fn settle(&mut self) {
        while let Some((n, is)) = self.todo.pop() {
            let links = self.used_by.get_mut(n).map(std::mem::take);
            let links = links.unwrap_or_default();
            for l in &links {
                step(1);
                if l.on == is {
                    self.mark(l.from, l.gives, l.why);
                }
            }
            if let Some(u) = self.used_by.get_mut(n) {
                *u = links;
            }
        }
    }

    fn adds(&self, n: usize) -> Option<Why> {
        self.adds.get(n).copied().flatten()
    }
}

/// A plugin that the root script applies to other projects.
struct FromRoot<'g> {
    plugin: Plugin,
    spread: &'g Spread,
    /// What it is behind there.
    conds: &'g [usize],
}

/// One use of a convention script by another script.
struct Use<'g> {
    script: usize,
    id: String,
    by: &'g Applied,
}

/// The projects of a build that scripts of others add to. By build root, the
/// projects by path and those below a path (with `true`), each with the
/// script that does it; `None` when there are several.
#[derive(Default)]
struct Cross {
    projects: HashMap<String, HashMap<(String, bool), Option<usize>>>,
}

/// The paths that `path` can stand for in the script of the project `at`:
/// one without a colon in front is below the project.
fn paths_of(path: &str, at: &str) -> impl Iterator<Item = String> {
    let below = !path.starts_with(':') && at != ":";
    let below = below.then(|| format!("{at}:{path}"));
    let top = format!(":{}", path.trim_start_matches(':'));
    std::iter::once(top).chain(below)
}

impl Gradle<'_> {
    /// Fill [`super::Project::conventions`], and note every settings and
    /// build script that may add a dependency which has no row.
    pub(super) fn link(
        &mut self,
        files: &Files<'_>,
        symlinks: &[String],
        submodules: &[Gitlink],
        out: &mut Out<'_>,
    ) {
        let found = self.find_unread(files, symlinks, submodules);
        for (p, (c, maybe)) in self.projects.iter_mut().zip(found.conventions) {
            p.conventions = c;
            p.maybe = maybe;
        }
        self.applied_scripts = found.applied_scripts;
        let by = self.applied_scripts.iter().enumerate();
        let by = by.flat_map(|(i, all)| all.iter().map(move |(s, _)| (i, *s)));
        self.applied_by = by.collect();
        self.noted = found.notes.iter().map(|n| n.0).collect();
        // That a script which is applied declares more says nothing of the names here.
        let of_others = found.notes.iter().filter(|n| n.2 == not_in_full::APPLIED);
        self.misses = of_others.map(|n| n.0).collect();
        for (s, line, msg) in found.notes {
            if let Some(sc) = self.scripts.get(s) {
                out.diag(
                    sc.file.at(line),
                    Severity::Info,
                    DiagCode::UnevaluatedExpression,
                    msg.into(),
                );
            }
        }
    }

    fn find_unread(&self, files: &Files<'_>, symlinks: &[String], submodules: &[Gitlink]) -> Found {
        let plugins = Plugins::new(self, files);
        let mut links = Links::default();
        let mut found = Found::default();

        // One node per script, in the order of `self.scripts`; then the
        // settings plugins, the sources and the names these define.
        for _ in &self.scripts {
            links.node();
        }
        let mut at: HashMap<&str, usize> = HashMap::new();
        for (i, s) in self.scripts.iter().enumerate() {
            at.insert(s.file.path.as_str(), i);
        }
        for (path, _) in &files.settings_plugins {
            let n = links.node();
            at.insert(path, n);
        }
        let settings_plugin: HashMap<&str, usize> = files
            .settings_plugins
            .iter()
            .filter_map(|(path, _)| {
                let b = basename(path);
                let id = b
                    .strip_suffix(".settings.gradle.kts")
                    .or_else(|| b.strip_suffix(".settings.gradle"))?;
                Some((id, *at.get(path)?))
            })
            .collect();
        // A source, and by source each thing that it defines: who uses one
        // of these does not use the others.
        let sources: Vec<usize> = files.logic.iter().map(|_| links.node()).collect();
        let parts: Vec<Vec<usize>> = files
            .logic
            .iter()
            .map(|l| l.of.defines.iter().map(|_| links.node()).collect())
            .collect();
        let mut names: HashMap<&str, usize> = HashMap::new();
        let mut classes: HashSet<&str> = HashSet::new();
        for ((l, &n), parts) in files.logic.iter().zip(&sources).zip(&parts) {
            for (d, &part) in l.of.defines.iter().zip(parts) {
                step(1);
                links.link(n, part, Is::Adds, Is::Adds, CODE);
                if d.adds || l.of.adds {
                    links.mark(part, Is::Adds, CODE);
                }
                for name in d.name.iter().chain(&d.nested) {
                    step(1);
                    let node = *names.entry(name).or_insert_with(|| links.node());
                    links.link(node, part, Is::Adds, Is::Adds, CODE);
                    if d.class || d.name.as_ref() != Some(name) {
                        classes.insert(name);
                    }
                }
            }
            if l.of.adds {
                links.mark(n, Is::Adds, CODE);
            }
        }
        // A registered plugin is its class. Nothing says what one adds whose
        // class was not read: see `missing`.
        let class_of = |r: usize| files.registered.get(r)?.2.as_deref();
        let registered: Vec<Option<usize>> = (0..files.registered.len())
            .map(|r| {
                let class = class_of(r).filter(|c| classes.contains(c))?;
                names.get(class).copied()
            })
            .collect();
        let mut has_id: HashSet<&str> = plugins
            .registered
            .values()
            .filter_map(|&r| class_of(r))
            .collect();
        for &r in &plugins.unnamed {
            if let Some(class) = class_of(r) {
                has_id.remove(class);
            }
        }

        // Anything local that a plugin named by an expression could be.
        let local = links.node();
        for c in self.conventions.scripts() {
            links.link(local, c, Is::Declares, Is::Adds, CODE);
        }
        // A class that no script registers: it can have any id.
        let nameless = links.node();
        for (l, &n) in files.logic.iter().zip(&sources) {
            links.link(local, n, Is::Adds, Is::Adds, CODE);
            let own = l.of.defines.iter().filter(|d| d.class);
            let own = own.flat_map(|d| d.name.iter().chain(&d.nested));
            let mut own = own.map(String::as_str).peekable();
            if own.peek().is_some() && !own.any(|c| has_id.contains(c)) {
                links.link(nameless, n, Is::Adds, Is::Adds, CODE);
            }
        }

        let missing = links.node();
        links.mark(missing, Is::Adds, CODE);
        // The folders of registrations that say neither the id nor the code.
        let lost = plugins
            .unnamed
            .iter()
            .filter(|&&r| registered.get(r).copied().flatten().is_none())
            .filter_map(|&r| files.registered.get(r).map(|(dir, ..)| *dir));
        let scopes = Scopes::new(self, files, lost);
        // What an included build may hold whose sources are not read.
        let foreign = links.node();
        if !scopes.unread.is_empty() || !scopes.hidden.is_empty() {
            links.mark(local, Is::Adds, CODE);
            links.mark(foreign, Is::Adds, CODE);
        }

        // What each file applies. `reads`: the rows of a convention script
        // are read for whoever applies it here.
        let use_plugin = |links: &mut Links, n: usize, plugin: Plugin, line, reads: bool| {
            let why = (line, not_in_full::CODE);
            let on = if reads { Is::Adds } else { Is::Declares };
            match plugin {
                Plugin::Outside | Plugin::Class => {}
                Plugin::Script(s) => {
                    links.link(n, s, on, Is::Adds, why);
                    links.link(n, s, Is::Declares, Is::Declares, why);
                }
                Plugin::Registered(r) => match registered.get(r).copied().flatten() {
                    Some(class) => links.link(n, class, Is::Adds, Is::Adds, why),
                    None => links.link(n, missing, Is::Adds, Is::Adds, why),
                },
                // For the scripts of projects and conventions this rests
                // on the build of the project: see below.
                Plugin::Unknown if reads => {}
                Plugin::Unknown => {
                    links.link(n, nameless, Is::Adds, Is::Adds, why);
                    links.link(n, foreign, Is::Adds, Is::Adds, why);
                }
                Plugin::NoAlias | Plugin::Computed => {
                    links.link(n, local, Is::Adds, Is::Adds, why);
                }
            }
        };
        let mention = |links: &mut Links, n: usize, words: &HashSet<String>| {
            let mut hit: Vec<&str> = words
                .iter()
                .filter(|w| {
                    step(1);
                    names.contains_key(w.as_str())
                })
                .map(String::as_str)
                .collect();
            // The first reason wins: always the same one.
            hit.sort_unstable();
            for w in hit {
                if let Some(&name) = names.get(w) {
                    links.link(n, name, Is::Adds, Is::Adds, CODE);
                }
            }
        };

        let own = self
            .scripts
            .iter()
            .map(|s| (s.file.path.as_str(), &s.facts));
        let extra = files.settings_plugins.iter().map(|(p, f)| (*p, f));
        let mut unknown = vec![false; self.scripts.len()];
        let mut script_uses: Vec<Vec<Use<'_>>> = Vec::new();
        script_uses.resize_with(self.scripts.len(), Vec::new);
        // By script: the ones it uses, as a plugin or by path.
        let mut applies: Vec<Vec<usize>> = vec![Vec::new(); self.scripts.len()];
        let mut cross = Cross::default();
        for (n, (path, facts)) in own.chain(extra).enumerate() {
            let dir = dirname(path);
            let kind = script_kind(path);
            let settings = matches!(kind, None | Some(ScriptKind::Settings));
            let convention = kind == Some(ScriptKind::Convention);
            let is_root = self
                .root_project(dir)
                .is_some_and(|r| r.script == n && r.dir == r.root);
            if let Some(r) = files.reach.get(path) {
                if let Some(l) = r.adds {
                    links.mark(n, Is::Adds, (Some(l), not_in_full::CODE));
                }
                let applied = self.link_scripts(&mut links, &at, path, n, r);
                if let Some(uses) = applies.get_mut(n) {
                    uses.extend(applied);
                }
                // A project uses the names of its own build: see below.
                if kind != Some(ScriptKind::Build) {
                    mention(&mut links, n, &r.words);
                }
            }
            if !facts.deps.is_empty()
                || (kind == Some(ScriptKind::ScriptPlugin) && !facts.plugins.is_empty())
            {
                links.mark(n, Is::Declares, CODE);
            }
            // What a plugin does to other projects than its user's.
            let others = facts.elsewhere.iter().any(|(on, _)| !matches!(on, On::Own));
            if kind != Some(ScriptKind::Build) && others {
                links.mark(n, Is::Adds, CODE);
            }
            for u in &facts.uses {
                step(1);
                let plugin = match plugins.id(self, dir, &u.named, convention) {
                    Some(id) if settings && settings_plugin.contains_key(id) => {
                        if let Some(&s) = settings_plugin.get(id) {
                            links.link(n, s, Is::Adds, Is::Adds, (Some(u.line), CODE.1));
                        }
                        continue;
                    }
                    _ => plugins.find(self, dir, &u.named, convention),
                };
                // A plugin block names the plugin as a dependency too.
                let nowhere = match plugin {
                    Plugin::NoAlias => !convention,
                    Plugin::Computed => u.block && !convention,
                    _ => false,
                };
                if nowhere {
                    links.mark(n, Is::Adds, (Some(u.line), not_in_full::PLUGIN));
                    continue;
                }
                let reads = !settings
                    && match &u.on {
                        On::Own => true,
                        On::Spread(_) => is_root,
                        On::Project(p) => p == ":" && is_root,
                        On::Others => false,
                    };
                use_plugin(&mut links, n, plugin, Some(u.line), reads);
                let class = match &u.named {
                    Named::Class(c) => !names.contains_key(c.as_str()),
                    _ => false,
                };
                if (plugin == Plugin::Unknown || class)
                    && let Some(x) = unknown.get_mut(n)
                {
                    *x = true;
                }
                if let (Plugin::Script(s), Some(uses)) = (plugin, applies.get_mut(n)) {
                    uses.push(s);
                }
                if let (Plugin::Script(s), Some(v)) = (plugin, script_uses.get_mut(n))
                    && here(u)
                    && let Some(id) = plugins.id(self, dir, &u.named, convention)
                {
                    v.push(Use {
                        script: s,
                        id: id.to_string(),
                        by: u,
                    });
                }
            }
        }
        for (l, parts) in files.logic.iter().zip(&parts) {
            for (d, &n) in l.of.defines.iter().zip(parts) {
                for u in &d.plugins {
                    let plugin = plugins.find(self, &l.dir, u, true);
                    use_plugin(&mut links, n, plugin, None, false);
                }
                mention(&mut links, n, &d.words);
            }
        }
        links.settle();
        let submodules = submodules.iter().map(|g| &g.path);
        let away = symlinks.iter().chain(submodules.clone());
        let away: Vec<&str> = away.map(String::as_str).collect();
        let away = away::noted(
            self,
            files,
            &at,
            &applies,
            &away,
            &scopes.unread,
            &scopes.there,
        );

        // Settings scripts.
        let linked = Starts::new(symlinks.iter().cloned());
        let submodules = Starts::new(submodules.cloned());
        for (root, &s) in &self.settings {
            let away = away.contains(&s).then_some(CODE);
            if let Some((line, msg)) = links.adds(s).or(away) {
                found.notes.push((s, line, msg));
            }
            if let Some(line) = self.settings_facts(root).and_then(|f| f.build_file) {
                found.notes.push((s, Some(line), not_in_full::BUILD_FILE));
            }
            if let Some(line) = self.layout(root).and_then(|l| l.unread.or(l.gated)) {
                let line = (line > 0).then_some(line);
                found.notes.push((s, line, not_in_full::MEMBERS));
            }
            if let Some(line) = self.project_in(root, &linked) {
                found.notes.push((s, Some(line), not_in_full::LINK));
            }
            if let Some(line) = self.project_in(root, &submodules) {
                found.notes.push((s, Some(line), not_in_full::MEMBER));
            }
        }

        // What scripts apply to projects other than their own.
        let brings = |plugin: Plugin| match plugin {
            Plugin::Script(s) => links.declares.get(s).copied().unwrap_or(false),
            Plugin::Registered(r) => {
                let class = registered.get(r).copied().flatten().unwrap_or(missing);
                links.adds(class).is_some()
            }
            Plugin::Unknown => links.adds(nameless).or(links.adds(foreign)).is_some(),
            Plugin::NoAlias | Plugin::Computed => links.adds(local).is_some(),
            Plugin::Outside | Plugin::Class => false,
        };
        let mut from_root: HashMap<&str, Vec<FromRoot<'_>>> = HashMap::new();
        for p in &self.projects {
            let Some(sc) = self.scripts.get(p.script) else {
                continue;
            };
            let is_root = p.dir == p.root;
            // What the code of the root script does, its note says for all.
            let reach = files.reach.get(sc.file.path.as_str());
            if let Some(o) = reach.map(|r| &r.others).filter(|_| !is_root) {
                cross.reach(p, o);
            }
            for u in &sc.facts.uses {
                step(1);
                let targets = match &u.on {
                    On::Own => continue,
                    On::Spread(spread) if is_root => {
                        let plugin = plugins.find(self, &p.dir, &u.named, false);
                        if matches!(plugin, Plugin::Script(_)) || brings(plugin) {
                            let list = from_root.entry(p.root.as_str()).or_default();
                            list.push(FromRoot {
                                plugin,
                                spread,
                                conds: &u.conds,
                            });
                        }
                        continue;
                    }
                    on => cross_targets(on, &p.path),
                };
                if brings(plugins.find(self, &p.dir, &u.named, false)) {
                    for target in targets {
                        cross.add(&p.root, target, None);
                    }
                }
            }
            // Its `dependencies` blocks for others: the rows are its own, save
            // those of blocks whose projects are known.
            for (on, given) in &sc.facts.elsewhere {
                step(1);
                if matches!(on, On::Own) || self.settled(p, given) {
                    continue;
                }
                for target in cross_targets(on, &p.path) {
                    cross.add(&p.root, target, Some(p.script));
                }
            }
        }
        for list in from_root.values_mut() {
            distinct(list);
        }
        // What the scripts that a project uses do to others.
        let reaches = |s: usize| {
            let path = self.scripts.get(s).map(|s| s.file.path.as_str());
            let of = path.and_then(|p| files.reach.get(p)).map(|r| &r.others);
            of.filter(|o| **o != gradle_reach::Others::default())
        };
        // Their blocks for others: the rows are those of who uses them.
        let blocks = |s: usize| {
            let facts = self.scripts.get(s).map(|s| &s.facts.elsewhere);
            facts.into_iter().flatten().map(|(on, _)| on)
        };
        let own: HashSet<usize> = self.projects.iter().map(|p| p.script).collect();
        let any = (0..self.scripts.len())
            .any(|s| !own.contains(&s) && (reaches(s).is_some() || blocks(s).next().is_some()));
        for p in self.projects.iter().filter(|_| any) {
            let (used, all) = used_scripts(p.script, &applies);
            for s in used {
                if let Some(o) = reaches(s) {
                    cross.reach(p, o);
                }
                for target in blocks(s).flat_map(|on| cross_targets(on, &p.path)) {
                    step(1);
                    cross.add(&p.root, target, None);
                }
            }
            if !all {
                cross.add(&p.root, (":".to_string(), true), None);
            }
        }

        // Projects.
        let logic_dirs: HashSet<&str> = files.logic.iter().map(|l| l.dir.as_str()).collect();
        let opaque: HashSet<&str> = names
            .iter()
            .filter(|(_, n)| links.adds(**n).is_some())
            .map(|(w, _)| *w)
            .collect();
        let served = scopes.served(
            files
                .logic
                .iter()
                .zip(&sources)
                .filter(|(_, n)| links.adds(**n).is_some())
                .map(|(l, _)| l.dir.as_str()),
        );
        // Builds that have a project beside their root project.
        let with_others: HashSet<&str> = self
            .projects
            .iter()
            .filter(|p| p.dir != p.root)
            .map(|p| p.root.as_str())
            .collect();
        for p in &self.projects {
            // Whether `p` has what the script `s` applies there.
            let has = |s: usize, u: &Use<'_>| {
                let to: &[Spread] = match &u.by.on {
                    On::Spread(sp) => std::slice::from_ref(sp),
                    _ => &[],
                };
                let of = Asked {
                    row: Some(p),
                    runs: p,
                    turn: None,
                };
                self.holds(s, &u.by.conds, to, of)
            };
            let own = script_uses.get(p.script).map(Vec::as_slice).unwrap_or(&[]);
            // With whether it is there for sure.
            let mut roots: Vec<(usize, bool)> = Vec::new();
            for u in own {
                match has(p.script, u) {
                    Some(false) => {}
                    runs => roots.push((u.script, runs.is_some())),
                }
            }
            let mut note: Option<Why> = links.adds(p.script);
            if p.dir != p.root {
                for r in from_root.get(p.root.as_str()).into_iter().flatten() {
                    step(1);
                    let root = self.root_project(&p.root).unwrap_or(p);
                    if self.excluded(root, p, r.spread).is_some() {
                        continue;
                    }
                    let of = Asked {
                        row: Some(p),
                        runs: root,
                        turn: None,
                    };
                    let to = std::slice::from_ref(r.spread);
                    let runs = self.holds(root.script, r.conds, to, of);
                    if runs == Some(false) {
                        continue;
                    }
                    let sure = runs.is_some() && !self.may_exclude(root, p, r.spread);
                    match r.plugin {
                        Plugin::Script(s) => roots.push((s, sure)),
                        _ => note = note.or(Some(CODE)),
                    }
                }
            } else if from_root
                .get(p.root.as_str())
                .is_some_and(|l| l.iter().any(|r| !r.spread.with_self))
                && !with_others.contains(p.root.as_str())
            {
                // `subprojects { ... }` of a build with one project here.
                let l = from_root.get(p.root.as_str()).into_iter().flatten();
                roots.extend(l.filter_map(|r| match r.plugin {
                    Plugin::Script(s) => Some((s, r.conds.is_empty())),
                    _ => None,
                }));
            }
            let max = self.limits.max_indirection;
            let (conventions, all) =
                closure(&roots, &script_uses, max, |s, u| has(s, u) != Some(false));
            let mut maybe = HashSet::new();
            let gated = |s: &usize| {
                let mut uses = script_uses.get(*s).into_iter().flatten();
                uses.any(|u| {
                    step(1);
                    !u.by.conds.is_empty()
                })
            };
            if roots.iter().any(|(_, sure)| !sure) || conventions.iter().any(gated) {
                roots.retain(|(_, sure)| *sure);
                let (sure, _) = closure(&roots, &script_uses, max, |s, u| has(s, u) == Some(true));
                let sure: HashSet<usize> = sure.into_iter().collect();
                maybe.extend(conventions.iter().filter(|c| !sure.contains(c)));
            }
            if !all || conventions.iter().any(|&c| links.adds(c).is_some()) {
                note = note.or(Some(CODE));
            }
            // What the build that it is of gives all of its projects.
            let lost = p.placed == Placed::Lost;
            if note.is_none() && (lost || cross.reaches(p) || away.contains(&p.script)) {
                note = Some(CODE);
            }
            // The build logic does not use itself.
            let logic = logic_dir(&p.dir).is_some()
                || ups(&p.dir).any(|d| logic_dirs.contains(d) || scopes.unread.contains(d));
            if note.is_none() && !logic {
                let hidden = scopes.hidden.contains(p.root.as_str());
                let serves = served.contains(p.root.as_str());
                let mut scripts = std::iter::once(p.script).chain(conventions.iter().copied());
                let any_id = hidden || (serves && links.adds(nameless).is_some());
                let words = |s: usize| {
                    let path = self.scripts.get(s).map(|s| s.file.path.as_str());
                    path.and_then(|p| files.reach.get(p)).map(|r| &r.words)
                };
                let names = serves
                    && words(p.script).is_some_and(|w| {
                        w.iter().any(|w| {
                            step(1);
                            opaque.contains(w.as_str())
                        })
                    });
                if names || (any_id && scripts.any(|s| unknown.get(s) == Some(&true))) {
                    note = Some(CODE);
                }
            }
            if let Some((line, msg)) = note {
                found.notes.push((p.script, line, msg));
            }
            found.conventions.push((conventions, maybe));
        }
        let ids = |all: Vec<Use<'_>>| all.into_iter().map(|u| (u.script, u.id)).collect();
        found.applied_scripts = script_uses.into_iter().map(ids).collect();
        found
    }

    /// Link the scripts that `apply from:` of the script `n` names, and give
    /// those that are there.
    fn link_scripts(
        &self,
        links: &mut Links,
        at: &HashMap<&str, usize>,
        path: &str,
        n: usize,
        r: &Reach,
    ) -> Vec<usize> {
        let mut found = Vec::new();
        if r.applies.is_empty() {
            return found;
        }
        let dir = dirname(path);
        let root = self.build_root(dir);
        for (line, target) in &r.applies {
            step(1);
            let why = (Some(*line), not_in_full::APPLIED);
            match target_of(at, dir, &root, target) {
                Some(t) => {
                    links.link(n, t, Is::Declares, Is::Adds, why);
                    found.push(t);
                }
                None => links.mark(n, Is::Adds, why),
            }
        }
        found
    }

    /// Whether each of the projects `to`, which are named in the script of `p`,
    /// has the rows of a block for them.
    fn settled(&self, p: &Project, to: &[Spread]) -> bool {
        let read = p.path == ":" || p.placed == Placed::Known;
        let all = |sp: &Spread| match sp.only() {
            Some(path) => p.names_read && self.named(p, Some(path)).is_some(),
            None if sp.template().is_some() => false,
            None => p.dir == p.root || self.layout(&p.root).is_none_or(|l| l.unread.is_none()),
        };
        read && !to.is_empty() && to.iter().all(all)
    }

    /// The line of an `include(":a")` or `includeFlat("a")` whose folder, or
    /// one above it, is in `away`: the symbolic links or the submodules of
    /// the snapshot.
    fn project_in(&self, root: &str, away: &Starts) -> Option<u32> {
        if away.is_empty() {
            return None;
        }
        let f = self.settings_facts(root)?;
        away::projects_of(f, root)
            .find(|(dir, _)| dir.as_deref().is_some_and(|d| away.has_start_of(d)))
            .map(|(_, line)| line)
    }
}

const CODE: Why = (None, not_in_full::CODE);

/// The projects that a block or a plugin `on` others in the script of the
/// project `at` is for; with `true`, those below.
fn cross_targets(on: &On, at: &str) -> Vec<(String, bool)> {
    match on {
        On::Own => Vec::new(),
        On::Spread(_) => vec![(at.to_string(), true)],
        On::Project(x) => paths_of(x, at).map(|p| (p, false)).collect(),
        On::Others => vec![(":".to_string(), true)],
    }
}

/// The scripts that `script` uses, in whatever way, and whether these are
/// all.
fn used_scripts(script: usize, applies: &[Vec<usize>]) -> (Vec<usize>, bool) {
    let mut seen = HashSet::from([script]);
    let mut open = vec![script];
    let mut out = Vec::new();
    let mut followed = 0usize;
    while let Some(s) = open.pop() {
        for &t in applies.get(s).into_iter().flatten() {
            step(1);
            followed += 1;
            if followed > MAX_FOLLOWED {
                return (out, false);
            }
            if seen.insert(t) {
                out.push(t);
                open.push(t);
            }
        }
    }
    (out, true)
}

/// Whether the project of the script has the plugin itself.
fn here(u: &Applied) -> bool {
    match &u.on {
        On::Own => true,
        // `project(":x") { allprojects { ... } }` has no root project.
        On::Spread(s) => {
            let outside = |e: &Excl| matches!(e, Excl::Outside { .. });
            s.with_self && !s.excl.iter().any(outside)
        }
        On::Project(p) => p == ":",
        On::Others => false,
    }
}

/// Leave out what is there already, and every filter after the first
/// [`MAX_FILTERS`].
fn distinct(list: &mut Vec<FromRoot<'_>>) {
    static ALL: Spread = Spread {
        of_root: false,
        with_self: true,
        excl: Vec::new(),
        open: true,
    };
    let mut filters = 0usize;
    let mut scripts = 0usize;
    let mut seen: HashSet<String> = HashSet::new();
    list.retain_mut(|r| {
        step(1);
        if !(r.spread.excl.is_empty() && r.conds.is_empty()) {
            filters += 1;
            if filters <= MAX_FILTERS {
                return true;
            }
            r.spread = &ALL;
            r.conds = &[];
        }
        // What is no script only says that something is missing.
        let key = match r.plugin {
            Plugin::Script(s) => format!("{s} {}", r.spread.open),
            _ => String::new(),
        };
        // One more than a project is read with, so that it is noted.
        let script = matches!(r.plugin, Plugin::Script(_));
        let new = !(script && scripts > MAX_CONVENTIONS) && seen.insert(key);
        scripts += usize::from(new && script);
        new
    });
}

/// The convention plugins that `roots` apply, themselves included, nearest
/// first, and whether these are all. `has`: whether a use of a script counts.
fn closure(
    roots: &[(usize, bool)],
    uses: &[Vec<Use<'_>>],
    max_depth: usize,
    has: impl Fn(usize, &Use<'_>) -> bool,
) -> (Vec<usize>, bool) {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut open: Vec<(usize, usize)> = Vec::new();
    let mut whole = true;
    let visit = |c: usize, d: usize, out: &mut Vec<usize>, open: &mut Vec<(usize, usize)>| {
        step(1);
        if out.len() >= MAX_CONVENTIONS {
            return false;
        }
        out.push(c);
        open.push((c, d));
        true
    };
    for &(c, _) in roots {
        if seen.insert(c) {
            whole &= visit(c, 1, &mut out, &mut open);
        }
    }
    let mut followed = 0usize;
    while let Some((s, d)) = open.pop() {
        for u in uses.get(s).into_iter().flatten() {
            step(1);
            let c = &u.script;
            if !has(s, u) {
                continue;
            }
            followed += 1;
            if followed > MAX_FOLLOWED {
                return (out, false);
            }
            if seen.contains(c) {
                continue;
            }
            if d > max_depth || out.len() >= MAX_CONVENTIONS {
                whole = false;
                break;
            }
            seen.insert(*c);
            whole &= visit(*c, d + 1, &mut out, &mut open);
        }
    }
    (out, whole)
}

impl Cross {
    /// Add what a script that `p` has does to the projects `o`.
    fn reach(&mut self, p: &Project, o: &gradle_reach::Others) {
        step(o.paths.len());
        for path in o.paths.iter().flat_map(|s| paths_of(s, &p.path)) {
            self.add(&p.root, (path, false), None);
        }
        if o.below {
            self.add(&p.root, (p.path.clone(), true), None);
        }
        if o.any {
            self.add(&p.root, (":".to_string(), true), None);
        }
    }

    fn add(&mut self, root: &str, target: (String, bool), by: Option<usize>) {
        let t = self.projects.entry(root.to_string()).or_default();
        let had = t.entry(target).or_insert(by);
        if *had != by {
            *had = None;
        }
    }

    /// Whether a script adds something to the project that is not in its
    /// rows: any script for a plugin, another than its own for a block.
    fn reaches(&self, p: &Project) -> bool {
        let Some(t) = self.projects.get(&p.root) else {
            return false;
        };
        // It can be any of them.
        if p.placed != Placed::Known {
            step(t.len());
            return t.values().any(|by| *by != Some(p.script));
        }
        let adds = |at: &str, below: bool| {
            t.get(&(at.to_string(), below))
                .is_some_and(|by| *by != Some(p.script))
        };
        if adds(&p.path, false) {
            return true;
        }
        let mut up = p.path.as_str();
        loop {
            step(1);
            let at = if up.is_empty() { ":" } else { up };
            if adds(at, true) {
                return true;
            }
            match up.rsplit_once(':') {
                Some((u, _)) => up = u,
                None => return false,
            }
        }
    }
}

/// Which build a source of the build logic serves.
struct Scopes<'g> {
    /// The folders that a settings script includes as a build, by root.
    includes: Vec<(&'g str, Vec<String>)>,
    /// Included builds that make plugins and whose sources are not read,
    /// because their folder does not have one of the usual names.
    unread: BTreeSet<String>,
    /// The folders with a script or a source of build logic in them or below.
    there: HashSet<&'g str>,
    /// The builds that include one of `unread`.
    hidden: HashSet<&'g str>,
}

impl<'g> Scopes<'g> {
    /// `lost`: folders of build logic that make plugins which nothing names.
    fn new(g: &'g Gradle<'_>, files: &'g Files<'_>, lost: impl Iterator<Item = &'g str>) -> Self {
        // Without a plugin of its own a project has no code to compile.
        let makes = all_ups(g.projects.iter().filter_map(|p| {
            let s = g.scripts.get(p.script)?;
            let reach = files.reach.get(s.file.path.as_str());
            let makes = !s.facts.uses.is_empty() || reach.is_some_and(|r| !r.applies.is_empty());
            makes.then_some(p.dir.as_str())
        }));
        let there = all_ups(
            g.scripts
                .iter()
                .map(|s| dirname(&s.file.path))
                .chain(files.logic.iter().map(|l| l.dir.as_str())),
        );
        let read = all_ups(files.logic.iter().map(|l| l.dir.as_str()));
        // Where classes are read, a build without any has scripts at least.
        let scripts = all_ups(
            g.conventions
                .scripts()
                .filter_map(|c| g.scripts.get(c))
                .map(|s| s.file.path.as_str())
                .chain(files.settings_plugins.iter().map(|(path, _)| *path))
                .map(dirname),
        );
        let unread: BTreeSet<String> = g
            .included
            .iter()
            .filter(|i| {
                step(1);
                makes.contains(i.as_str())
                    && !read.contains(i.as_str())
                    && (logic_dir(i).is_none() || !scripts.contains(i.as_str()))
            })
            .cloned()
            .collect();
        let includes: Vec<(&str, Vec<String>)> = g
            .settings
            .keys()
            .map(|root| {
                let f = g.settings_facts(root).into_iter();
                let dirs = f.flat_map(|f| &f.include_builds);
                (root.as_str(), dirs.filter_map(|b| join(root, b)).collect())
            })
            .collect();
        // A settings plugin can include a build for any.
        let any = files
            .settings_plugins
            .iter()
            .any(|(_, f)| f.include_unread || !f.include_builds.is_empty());
        let hidden = includes
            .iter()
            .filter(|(root, dirs)| {
                step(dirs.len());
                let f = g.settings_facts(root);
                let all =
                    f.is_some_and(|f| !f.include_unread && f.include_builds.len() == dirs.len());
                any || !all
                    || dirs
                        .iter()
                        .any(|d| unread.contains(d) || !there.contains(d.as_str()))
            })
            .map(|(root, _)| *root)
            .collect();
        let mut scopes = Scopes {
            includes,
            unread,
            there,
            hidden,
        };
        let lost: Vec<&str> = lost.collect();
        let more = scopes.served(lost.into_iter());
        scopes.hidden.extend(more);
        scopes
    }

    /// The builds that have a source in one of `dirs`: below them, or in a
    /// build they include.
    fn served(&self, dirs: impl Iterator<Item = &'g str>) -> HashSet<&'g str> {
        let up = all_ups(dirs);
        let mut out: HashSet<&str> = self
            .includes
            .iter()
            .filter(|(root, dirs)| {
                step(dirs.len());
                up.contains(root) || dirs.iter().any(|d| up.contains(d.as_str()))
            })
            .map(|(root, _)| *root)
            .collect();
        // Without a settings script the root is the build.
        if up.contains("") {
            out.insert("");
        }
        out
    }
}

/// What [`Gradle::find_unread`] found.
#[derive(Default)]
struct Found {
    /// By project: the convention plugins whose rows are its rows, and those
    /// of them that it need not have.
    conventions: Vec<(Vec<usize>, HashSet<usize>)>,
    /// By script: the convention plugins it applies itself, with their ids.
    applied_scripts: Vec<Vec<(usize, String)>>,
    /// `(script, line, message)`.
    notes: Vec<(usize, Option<u32>, &'static str)>,
}
