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
//! own** ([`strange`]): every plugin and every name. A plugin with a version
//! comes from outside only where no included build can be in its place: Gradle
//! ignores the version then, and refuses one for a plugin of `buildSrc`.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use super::given::target_of;
use super::rule::{HARMLESS, Of, View, is_configuration, is_keyword};
use super::unread::Files;
use super::{
    Facts, Gradle, Kind, ScriptKind, dirname, gradle_reach, idents_of, join, script_kind, under,
};
use crate::folders::{Folders, is_in};
use crate::work::step;
use gradle_reach::Named;

/// What a script says that matters when some of the build logic is away.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::jvm) struct Strange {
    /// It has a name that is not known to be Gradle's own, or its own.
    pub(in crate::jvm) names: bool,
    /// It names other projects.
    others: bool,
    /// It names folders of sources that are not those that are read.
    sources: bool,
}

/// Names that Gradle, its own plugins, Java, Kotlin and Groovy have, as far
/// as ordinary build scripts use them. With one that is missing here a script
/// is noted without need, so the list can be short; it has none that a build
/// is likely to give a helper of its own.
const GRADLES: &str = "
absolutePath abstract AbstractArchiveTask add addAll alias ALL all allowInsecureProtocol allprojects
annotationProcessorPath ant any api application apply archiveBaseName archiveClassifier
archiveExtension archiveFile archiveFileName archivesBaseName archivesName archiveVersion args
artifact artifactId artifacts artifactUrls asFile asPath Attribute attribute attributes base
because BIN Boolean boolean break build buildCache buildDir buildDirectory buildFile buildscript
by ByteArrayOutputStream capability catch Category checkstyle classes classesDirs classifier
classpath collect commandLine compileClasspath compileJava compilerArgs compileTestJava
components ConfigurableFileCollection configuration configurations configureEach constraints
constructor contains content continue Copy copy create credentials Date default DefaultTask
defaultTasks Delete delete dependencies dependencyResolutionManagement dependsOn description
destinationDir destinationDirectory developer developers dir directory DirectoryProperty
disallowChanges displayName distribution distributions distributionType distributionUrl doFirst
doLast DuplicatesStrategy duplicatesStrategy each eachFile ear enabled enableFeaturePreview
encoding environment err eventDate events every exceptionFormat EXCLUDE excludes
exclusiveContent Exec exec executable expand ext extendsFrom extensions extra FAIL
FAIL_ON_PROJECT_REPOS FAILED false File file FileCollection fileMode Files files fileTree filter
filterKeysOnly finalizedBy find findAll findByName first flatMap for forEach forRepository from
FULL getByName getByType gradle GradleException gradlePlugin gradlePluginPortal GradleVersion
gradleVersion groovy group groupId id idea implementationClass imports in inceptionYear INCLUDE
include includeBuild includeEmptyDirs includeFlat includeGroup includeModule includes Inject
Input InputFile InputFiles inputs instruction Int Integer interface Internal internal into
invoke io isAllowInsecureProtocol isCanBeConsumed isCanBeResolved isEnabled isPresent
isTransitive it jacoco JacocoReport jacocoTestReport Jar jar java JavaCompile Javadoc javadoc
javadocJar JavaExec JavaLanguageVersion javaLauncher JavaPlugin JavaPluginExtension
javaToolchains JavaVersion javax jvm jvmArgs key kotlin languageVersion last launcherFor layout
length let LibraryElements license licenses lifecycle line lines List list logger logging Long
main mainClass mainClassName manifest Map map matching maven mavenCentral mavenContent mavenJava
mavenLocal MavenPublication maxHeapSize maxParallelForks metadataSources metaInf minHeapSize
mkdirs module mustRunAfter name named net new nio null objects of onlyIf OperatingSystem option
options orElse org orNull out output OutputDirectory OutputFile outputFile outputs Override
override parallel parentFile PASSED password path PathSensitivity Pattern plugin
pluginManagement pluginManager plugins pmd pom PREFER_PROJECT PREFER_SETTINGS println private
processResources processTestResources Project project projectDir projectDirectory projects
Properties properties Property Provider provider providers publications publish publishing
readText register RegularFile RegularFileProperty releasesOnly reports repositories
RepositoriesMode repositoriesMode required resolutionStrategy resolve resources rootDir
rootProject run runtimeClasspath scm Set set settings settingsDir shouldRunAfter showCauses
showExceptions showStackTraces showStandardStreams sign signing SKIPPED snapshotsOnly source
sourceCompatibility sources sourceSets sourcesJar srcDir srcDirs startParameter strictly String
subprojects suites Sync System Tar targetCompatibility task TaskAction tasks Test test
testClasses testClassesDirs TestExceptionFormat testing TestLogEvent testLogging text this time
to toolchain toolVersion toPath toURI toVersion transitive true type URI uri url Usage useJUnit
useJUnitPlatform username useTestNG util value values vendor version VERSION_11 VERSION_17
VERSION_1_8 VERSION_21 VERSION_25 versionCatalogs versions war WARN with withId withJavadocJar
withSourcesJar withType workingDir Wrapper wrapper writeText xml Zip zip zipTree
";

static KNOWN: LazyLock<HashSet<&str>> = LazyLock::new(|| GRADLES.split_whitespace().collect());

fn is_gradles(word: &str) -> bool {
    KNOWN.contains(word)
        || HARMLESS.contains(&word)
        || is_keyword(word)
        || is_configuration(word)
        || gradle_reach::is_core_plugin(word)
}

/// Look for what is not Gradle's own in the names of a script.
pub(in crate::jvm) fn strange(v: &View<'_>, of: Of<'_>) -> Strange {
    let (claims, vars) = match of {
        Of::Build { claims, vars, .. } => (claims, Some(vars)),
        _ => (&[][..], None),
    };
    // What the script defines: variables, functions, tasks and parameters.
    let mut own: HashSet<&str> = vars
        .into_iter()
        .flatten()
        .map(|(k, _)| k.as_str())
        .collect();
    for (i, t) in v.toks.iter().enumerate() {
        step(1);
        let typed = t.kind == Kind::Ident && v.back(i, 1).is_some_and(|b| b.kind == Kind::Ident);
        let parameter = v.p(i + 1, '-') && v.p(i + 2, '>');
        if parameter || v.defined_here(i) || (typed && (v.p(i + 1, '=') || v.id(i + 1, "in"))) {
            own.insert(&t.text);
        }
    }
    let known = |w: &str| own.contains(w) || is_gradles(w);
    let mut out = Strange::default();
    let mut claim = claims.iter().copied().peekable();
    let mut end = 0usize;
    // The accessors of a catalog have any name: `libs.versions.x.get()`.
    let mut accessor = false;
    // By open block, whether it is for tests.
    let mut open: Vec<bool> = Vec::new();
    for (i, t) in v.toks.iter().enumerate() {
        step(1);
        if t.is_p('{') {
            let tests = i > 0 && v.id(i - 1, "test");
            open.push(tests || open.last() == Some(&true));
        } else if t.is_p('}') {
            open.pop();
        }
        if let Some(c) = claim.next_if(|c| c.0 <= i) {
            end = c.1;
        }
        // What a declaration has is a row, or a row without a usable name.
        if i < end {
            continue;
        }
        if t.kind == Kind::Str {
            // `"common"(project)`.
            out.names |= v.p(i + 1, '(');
            out.names |= t.interp && {
                let code = t.text.split('$').skip(1);
                let code = code.map(|c| match c.strip_prefix('{') {
                    // One with a closure of its own goes on behind that.
                    Some(c) => c.split_once('}').map_or(c, |(x, _)| match x.contains('{') {
                        true => c,
                        false => x,
                    }),
                    None => c.split(|c: char| !c.is_alphanumeric()).next().unwrap_or(""),
                });
                code.flat_map(idents_of).any(|w| !known(w))
            };
            continue;
        }
        if t.kind != Kind::Ident {
            continue;
        }
        let word = t.text.as_str();
        let member = i > 0 && v.p(i - 1, '.');
        accessor = word == "libs" && !member || accessor && member;
        // `group: 'x'`, `f(name = x)`.
        let label = v.p(i + 1, ':') && !v.p(i + 2, ':')
            || v.p(i + 1, '=') && i > 0 && (v.p(i - 1, '(') || v.p(i - 1, ','));
        out.names |= !accessor && !label && !known(word);
        out.others |= match word {
            "allprojects" | "subprojects" | "childProjects" | "parent" | "configure" => true,
            "rootProject" | "getRootProject" => true,
            "project" => v.p(i + 1, '(') || v.called(i),
            _ => false,
        };
        let sets = ["srcDir", "srcDirs", "setSrcDirs"].contains(&word);
        out.sources |= sets && open.last() != Some(&true) && moves(v, i);
    }
    out
}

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

/// Whether the folders that are named at `i` are others than `src/main`, or
/// may be: what is not a string on the same line is not known.
fn moves(v: &View<'_>, i: usize) -> bool {
    let line = v.toks.get(i).map_or(0, |t| t.line);
    let rest = v.toks.iter().skip(i + 1).take(MAX_FOLDERS);
    let mut read = false;
    for t in rest.take_while(|t| t.line == line && !t.is_p('}')) {
        match t.kind {
            Kind::Str if is_in("src/main", &t.text) || is_in("src/test", &t.text) => read = true,
            Kind::Str | Kind::Ident => return true,
            _ => {}
        }
    }
    !read
}

/// Most tokens looked at after a `srcDirs`. With more they are not known.
const MAX_FOLDERS: usize = 64;

/// How much of a script is not Gradle's own.
#[derive(Clone, Copy)]
struct Uses {
    /// A plugin or a name.
    any: bool,
    /// The same, less the plugins with a version.
    more: bool,
    /// It names other projects.
    others: bool,
}

/// The projects that the settings `f` in `root` name, with the line.
pub(super) fn projects_of<'f>(
    f: &'f Facts,
    root: &'f str,
) -> impl Iterator<Item = (Option<String>, u32)> + 'f {
    let mut moved: HashMap<&str, &str> = HashMap::new();
    for (path, dir) in &f.project_dirs {
        step(1);
        moved.entry(path).or_insert(dir);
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
    /// Its projects or sources can be anywhere below it.
    below: bool,
    /// They can be anywhere.
    anywhere: bool,
    /// It can include builds that are not known.
    open: bool,
    /// Something in it is a link or a submodule that can be a folder.
    has: bool,
    /// Itself, without what it uses, is not whole.
    away: bool,
    /// A script of it has something that is not Gradle's own.
    strange: bool,
}

impl Said {
    fn add(&mut self, o: Said) {
        self.below |= o.below;
        self.anywhere |= o.anywhere;
        self.open |= o.open;
        self.has |= o.has;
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
    script_kind(path).is_some() || path.ends_with(".gradle") || path.ends_with(".gradle.kts")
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
fn in_src(dir: &str) -> bool {
    dir.split('/').any(|p| p == "buildSrc")
}

/// Whether `path` can be a folder of a build at all: the settings of agents
/// and editors and a text are none.
fn plausible(path: &str) -> bool {
    !path.ends_with(".md") && !path.split('/').any(|p| p.starts_with('.'))
}

/// The scripts that logic which is not whole can add to: by number, those of
/// projects and of settings. `applies`: by script, those it applies.
pub(super) fn noted(
    g: &Gradle<'_>,
    files: &Files<'_>,
    at: &HashMap<&str, usize>,
    applies: &[Vec<usize>],
    away: &[&str],
) -> HashSet<usize> {
    let sources = files.reach.values().any(|r| r.strange.sources);
    if away.is_empty() && !sources {
        return HashSet::new();
    }
    let uses = uses(g, files, applies);
    let mut paths = Paths::new(g, away);
    let all = std::mem::take(&mut paths.all);
    let mut builds = Builds::new(g, &paths, all, away);
    builds.read(g, files, at, &uses);
    builds.compare(away);
    let (included, own) = spread(&builds.all);
    let included = builds.with_members(included);
    let own = builds.with_members(own);

    let strange = |b: usize, s: usize| (included[b] && uses[s].any) || (own[b] && uses[s].more);
    let settings = g.settings.iter().filter(|(root, s)| {
        let b = builds.root(root);
        uses[**s].any && b.is_some_and(|b| included[b])
    });
    let mut out: HashSet<usize> = settings.map(|(_, &s)| s).collect();
    // The builds with a script that is noted and names other projects. A
    // note at the root script counts for all below it.
    let mut others = vec![false; builds.all.len()];
    let mut far = others.clone();
    for p in &g.projects {
        for b in builds.at(&p.dir).filter(|&b| strange(b, p.script)) {
            out.insert(p.script);
            if uses[p.script].others {
                others[b] = true;
                far[b] |= paths.roots.get(b) != Some(&p.dir);
            }
        }
    }
    for &(folder, b) in &builds.members {
        far[b] |= far[folder];
    }
    let mut hit = far;
    for (&(folder, b), (dir, _)) in builds.members.iter().zip(&paths.projects) {
        step(dir.len());
        hit[folder] |= hit[b] || (others[b] && !under(dir, &paths.roots[b]));
    }
    let hit = |p: &&super::Project| builds.at(&p.dir).any(|b| hit[b]);
    out.extend(g.projects.iter().filter(hit).map(|p| p.script));
    out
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
            others: reach.is_some_and(|r| r.strange.others),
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
    let carry = |has: fn(&Uses) -> bool| {
        let mut out: Vec<bool> = own.iter().map(has).collect();
        let mut open: Vec<usize> = (0..out.len()).filter(|&s| out[s]).collect();
        while let Some(s) = open.pop() {
            for &by in &used_by[s] {
                step(1);
                if !std::mem::replace(&mut out[by], true) {
                    open.push(by);
                }
            }
        }
        out
    };
    let (any, more, others) = (carry(|u| u.any), carry(|u| u.more), carry(|u| u.others));
    let all = any.into_iter().zip(more).zip(others);
    all.map(|((any, more), others)| Uses { any, more, others })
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
            let moved = f.project_dirs.iter().filter_map(|(_, dir)| join(root, dir));
            p.projects.extend(moved.map(|dir| (dir, b)));
            p.all[b].said = Said {
                below: f.names_unread,
                anywhere: f.places_unread,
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
                    self.all[b].said.anywhere = true;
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
                below: lost || (makes && reach.words.contains("sourceSets")),
                // Sources of the logic that are not read, even when they are
                // there.
                away: makes && reach.strange.sources,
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
                has: plausible(path),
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
            s.away |= s.open || (s.anywhere && any) || (s.below && s.has);
        }
    }
}

/// The builds that have an included build which is not whole, or one beside
/// it, and those whose `buildSrc` is not.
fn spread(all: &[Place]) -> (Vec<bool>, Vec<bool>) {
    let mut users: Vec<Vec<usize>> = vec![Vec::new(); all.len()];
    for (b, of) in all.iter().enumerate() {
        // The sources of a build do not see its `buildSrc`; its scripts do.
        let src = of.src.filter(|_| of.said.strange);
        for i in of.includes.iter().copied().chain(src) {
            step(1);
            users[i].push(b);
        }
    }
    let mut away: Vec<bool> = all.iter().map(|b| b.said.away).collect();
    let mut open: Vec<usize> = (0..all.len()).filter(|&b| away[b]).collect();
    while let Some(b) = open.pop() {
        for &u in &users[b] {
            step(1);
            if !std::mem::replace(&mut away[u], true) {
                open.push(u);
            }
        }
    }
    // An included build sees those that are included beside it, and so does
    // `buildSrc`.
    let lost = |b: &Place| b.includes.iter().filter(|&&i| away[i]).count();
    let lost: Vec<usize> = all
        .iter()
        .map(|b| lost(b) + 2 * usize::from(b.said.open))
        .collect();
    let mut included: Vec<bool> = lost.iter().map(|n| *n > 0).collect();
    let mut from_above = vec![false; all.len()];
    let mut open: Vec<usize> = (0..all.len()).filter(|&b| included[b]).collect();
    while let Some(b) = open.pop() {
        for i in all[b].includes.iter().copied().chain(all[b].src) {
            step(1);
            let itself = away[i] && all[b].src != Some(i);
            let beside = from_above[b] || lost[b] > usize::from(itself);
            if beside && !std::mem::replace(&mut from_above[i], true) {
                included[i] = true;
                open.push(i);
            }
        }
    }
    let own = all.iter().map(|b| b.src.is_some_and(|s| away[s]));
    (included, own.collect())
}
