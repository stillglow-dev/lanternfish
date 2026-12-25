//! Which names and signs of a script are Gradle's own, for a build of which
//! some logic is away. What is not may call something in there.
//!
//! In Groovy code that is away is called by the name of its class, or it is
//! given the project. A function or a property of any other name is there only
//! when a plugin sets it, in the extra properties or as an extension: a plugin
//! that is not read is noted for itself, and one that is a script says that it
//! sets some ([`SETS`]). In Kotlin a function or a property for `Project` can
//! have any name, without an import: `license()`, `project("x", 1)` and
//! `project += "x"` are calls of the logic when it has them. A member of what a
//! block is for wins over these, so there a name counts only where Gradle has
//! it ([`INSIDE`], [`IN_BLOCKS`]) and in the form that it has ([`ANYWHERE`]).
//!
//! What Gradle has as a function beside its classes does not win: `java { }`,
//! `kotlin("x")`, `println()` and `listOf()` call the logic's own function of
//! that name when it has one without a package. Nearly every script uses these,
//! so they count as Gradle's. A name in a block whose type is not known and one
//! behind a dot are taken for a member too. The operator guide says that such
//! calls are not disclosed.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use super::layout::is_plain;
use super::rule::{HARMLESS, Of, View, is_configuration, is_keyword};
use super::{Kind, Tok, gradle_reach, lex, matching};
use crate::folders::is_in;
use crate::work::step;

/// What a script says that matters when some of the build logic is away.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::jvm) struct Strange {
    /// It has a name that is not known to be Gradle's own, or its own.
    pub(in crate::jvm) names: bool,
    /// Such a name can be code of the build logic by itself.
    pub(in crate::jvm) calls: bool,
    /// It names folders of sources that are not those that are read.
    pub(in crate::jvm) sources: bool,
    /// It can have sources beside `src/main` and those of a test: it makes a
    /// set of them, or says so in a way that is not read.
    pub(in crate::jvm) sets: bool,
}

/// With one of these words a plugin can give its projects functions of any
/// name.
pub(super) const SETS: &[&str] = &["convention", "ext", "extensions", "extra", "metaClass"];

/// Names that Gradle, its own plugins, Java, Kotlin and Groovy have beside
/// those in the lists below, as far as ordinary build scripts use them. With
/// one that is missing here a script is noted without need, so the list can be
/// short; it has none that a build is likely to give a helper of its own.
const GRADLES: &str = "
absolutePath abstract AbstractArchiveTask addAll ALL all annotationProcessorPath any api archiveFile
archivesName asFile asPath Attribute BIN Boolean boolean break buildDirectory by
ByteArrayOutputStream capability catch Category classes classesDirs classifier collect
compileClasspath compilerArgs components ConfigurableFileCollection configuration constructor
contains continue Copy creating Date default DefaultTask Delete directory Directory DirectoryProperty
disallowChanges distributionType distributionUrl DuplicatesStrategy err every EXCLUDE Exec
FAIL FAIL_ON_PROJECT_REPOS FAILED false File FileCollection Files find
findAll findByName first flatMap for FULL getByType getting GradleException GradleVersion
gradleVersion groovy imports in INCLUDE Inject Input InputFile InputFiles Int Integer interface
Internal internal invoke io isPresent it JacocoReport jacocoTestReport Jar JavaCompile Javadoc
javadocJar JavaExec JavaLanguageVersion JavaPlugin JavaPluginExtension JavaVersion javax jvm JvmVendorSpec key
last launcherFor length let LibraryElements lifecycle line lines List list logging Long
mainClassName Map map mavenJava MavenPublication metaInf mkdirs module net new nio null of
OperatingSystem orElse org orNull out output OutputDirectory OutputFile outputFile Override override
parallel parentFile PASSED PathSensitivity Pattern plugin PREFER_PROJECT PREFER_SETTINGS private
Project projectDirectory projects Properties Property Provider publish readText registering
RegularFile RegularFileProperty RepositoriesMode resolve runtimeClasspath Set set setProjectDir
SKIPPED sources sourcesJar String Suppress Sync System takeIf Tar TaskAction Test testClasses
testClassesDirs TestExceptionFormat TestLogEvent text this time to toPath toURI toVersion true type
URI Usage util values VERSION_11 VERSION_17 VERSION_1_8 VERSION_21 VERSION_25 versions WARN with
withId Wrapper writeText Zip zip
";

/// What a Kotlin script has of these at every place, with the form: `x` is
/// a value, `x{` takes a closure and nothing else, and `x:13` one to three
/// arguments, of which the first is no closure. `*` is any number of them, and
/// `+` too, with numbers among them.
const ANYWHERE: &str = "
afterEvaluate{ allprojects{ ant apply:12 apply{ application{ arrayOf:0+ artifacts{ base{ buildCache{ buildDir
buildFile buildscript{ check:12 checkstyle{ childProjects configurations{ configure:12 configure{
copy{ copySpec{ defaultTasks:1* delete:1* dependencies{ dependencyLocking{
dependencyResolutionManagement{ description displayName distributions{ ear{ eclipse{ emptyList:00
enableFeaturePreview:11 enforcedPlatform:12 error:11 evaluationDependsOn:11 exec{ ext extensions extra extra:12
file:12 files:0+ fileTree:12 findProject:11 findProperty:11 gradle gradleApi:00 gradlePlugin{
gradleTestKit:00 group hasProperty:11 idea{ include:1* includeBuild:12 includeFlat:1* jacoco{ java{
javaPlatform{ javaToolchains{ jvmToolchain:1+ kotlin:12 kotlin{ layout listOf:0+ localGroovy:00
logger mapOf:0+ mutableListOf:0+ name objects parent path platform:12 pluginManagement{ pluginManager
plugins{ pmd{ print:1+ println:0+ project project:12 projectDir properties property:11 provider{ providers
publishing{ reporting{ repositories{ require:12 requireNotNull:12 rootDir rootProject run{ setOf:0+
settings settingsDir signing{ sourceCompatibility sourceSets{ startParameter subprojects{ sync{
targetCompatibility task:13 tasks{ testFixtures:12 testing{ uri:11 version war{ zipTree:11
";

/// Those of [`ANYWHERE`] that only settings have.
const IN_SETTINGS: &[&str] = &[
    "buildCache",
    "dependencyResolutionManagement",
    "enableFeaturePreview",
    "include",
    "includeBuild",
    "includeFlat",
    "pluginManagement",
    "settings",
    "settingsDir",
    "startParameter",
];

/// Those that only `dependencies` has, and what is in it.
const IN_DEPS: &[&str] = &[
    "enforcedPlatform",
    "gradleApi",
    "gradleTestKit",
    "localGroovy",
    "platform",
    "testFixtures",
];

/// The blocks that have names which no other has, and these names. Each pair
/// was compared with the classes of Gradle 7.6.4, 8.14.3 and 9.2.1: what the
/// block is for has a member of that name there. (7.6 lacks
/// `includeGroupAndSubgroups` and its opposite.) `java` is the extension and
/// the folders of a set of sources.
const INSIDE: &[(&str, &str)] = &[
    ("plugins", "alias id"),
    (
        "dependencyResolutionManagement",
        "defaultLibrariesExtensionName defaultProjectsExtensionName repositoriesMode rulesMode versionCatalogs",
    ),
    ("pluginManagement", "resolutionStrategy"),
    ("eachPlugin", "requested useModule useVersion"),
    ("buildCache", "local remote"),
    (
        "forRepository repositories",
        "flatDir google gradlePluginPortal ivy maven mavenCentral mavenLocal",
    ),
    (
        "google maven mavenCentral mavenLocal",
        "allowInsecureProtocol artifactUrls content credentials isAllowInsecureProtocol mavenContent metadataSources name setUrl url",
    ),
    (
        "ivy",
        "allowInsecureProtocol content credentials isAllowInsecureProtocol metadataSources name patternLayout setUrl url",
    ),
    (
        "content filter mavenContent",
        "includeGroup includeGroupAndSubgroups includeGroupByRegex includeModule includeModuleByRegex includeVersion includeVersionByRegex",
    ),
    (
        "content mavenContent",
        "excludeGroup excludeGroupAndSubgroups excludeGroupByRegex excludeModule excludeModuleByRegex excludeVersion excludeVersionByRegex onlyForConfigurations notForConfigurations",
    ),
    ("mavenContent", "releasesOnly snapshotsOnly"),
    ("repositories", "exclusiveContent"),
    ("exclusiveContent", "filter forRepository"),
    ("credentials", "password username"),
    ("publishing", "publications"),
    (
        "pom",
        "ciManagement contributors description developers distributionManagement inceptionYear issueManagement licenses mailingLists name organization packaging properties scm url withXml",
    ),
    ("developers", "developer"),
    ("licenses", "license"),
    ("developer", "email id name url"),
    ("license", "distribution name url"),
    ("scm", "connection developerConnection url"),
    ("artifacts", "add"),
    ("dependencies", "add constraints create"),
    ("constraints", "add"),
    ("gradlePlugin", "plugins"),
    (
        "signing",
        "isRequired required sign useGpgCmd useInMemoryPgpKeys",
    ),
    (
        "java",
        "consistentResolution disableAutoTargetJvm manifest modularity registerFeature toolchain withJavadocJar withSourcesJar",
    ),
    (
        "java",
        "destinationDirectory exclude excludes filter include includes matching source srcDir srcDirs",
    ),
    (
        "application",
        "applicationDefaultJvmArgs applicationDistribution applicationName executableDir mainClass mainModule",
    ),
    ("base", "archivesName distsDirectory libsDirectory"),
    ("options", "release"),
    ("resolutionStrategy", "force"),
    ("toolchain", "languageVersion vendor"),
    ("testing", "suites"),
    ("versionCatalogs", "create"),
    // The root project has it.
    ("tasks", "wrapper"),
    ("wrapper", "distributionType distributionUrl gradleVersion"),
];

/// The same of what a plugin makes, so that only a script which has a plugin,
/// or is given one, can have them.
const MADE: &[(&str, &str)] = &[
    ("dependencies", "annotationProcessor"),
    ("sourceSets", "main test"),
    (
        "tasks",
        "build compileJava compileTestJava jar javadoc processResources processTestResources test",
    ),
];

/// Blocks of [`INSIDE`] that have nothing else of [`IN_BLOCKS`].
const WHOLE: &[&str] = &[
    "application",
    "artifacts",
    "base",
    "buildCache",
    "constraints",
    "content",
    "credentials",
    "dependencyResolutionManagement",
    "developer",
    "developers",
    "exclusiveContent",
    "forRepository",
    "google",
    "gradlePlugin",
    "ivy",
    "java",
    "license",
    "licenses",
    "maven",
    "mavenCentral",
    "mavenContent",
    "mavenLocal",
    "pluginManagement",
    "pom",
    "scm",
    "signing",
    "testing",
    "toolchain",
    "versionCatalogs",
];

/// Names that what a block configures has: a task, a set of sources, a
/// publication or a configuration.
const IN_BLOCKS: &str = "
archiveBaseName archiveClassifier archiveExtension archiveFileName archiveVersion args artifact
artifactId attribute attributes because classpath commandLine configureEach content create
dependsOn destinationDir destinationDirectory dir dirs doFirst doLast duplicatesStrategy each
eachFile enabled encoding environment events exceptionFormat exclude excludes executable expand
extendsFrom filter finalizedBy forEach from getByName groupId id implementationClass inputs include
includeEmptyDirs includes into isCanBeConsumed isCanBeResolved isEnabled isTransitive
java javaLauncher jvmArgs languageVersion main mainClass manifest matching maxHeapSize
maxParallelForks minHeapSize mustRunAfter named onlyIf option options outputs pom register reports
required resolutionStrategy resources shouldRunAfter showCauses showExceptions showStackTraces
showStandardStreams source sourceSets srcDir srcDirs strictly systemProperty targets test
testLogging toolVersion transitive url useJUnit useJUnitPlatform useTestNG value vendor withType
workingDir xml
";

/// Blocks that hold others, or run them for a project. They have none of the
/// names in [`IN_BLOCKS`], but for those of [`FINDS`] that the ones in
/// [`CONTAINERS`] have.
const HOLDERS: &[&str] = &[
    "afterEvaluate",
    "allprojects",
    "configurations",
    "dependencies",
    "plugins",
    "publications",
    "publishing",
    "repositories",
    "sourceSets",
    "subprojects",
    "suites",
    "tasks",
];
const FINDS: &[&str] = &[
    "configureEach",
    "create",
    "forEach",
    "creating",
    "getByName",
    "getting",
    "matching",
    "named",
    "register",
    "registering",
    "withType",
];

/// The blocks of containers, and what they lack of [`FINDS`].
const CONTAINERS: &[(&str, &[&str])] = &[
    ("configurations", &[]),
    // Of `gradlePlugin`.
    ("plugins", &[]),
    ("publications", &[]),
    (
        "repositories",
        &["create", "creating", "register", "registering"],
    ),
    ("sourceSets", &[]),
    ("suites", &[]),
    ("tasks", &[]),
];

/// What [`HARMLESS`] has that a value of any kind has.
const OF_ANY: &[&str] = &["equals", "toString"];

/// Functions that run a closure as the code around them.
const RUNS: &[&str] = &["also", "each", "forEach", "let", "repeat", "run"];

/// Lists that ordinary Kotlin scripts add to with `+=`.
const LISTS: &[&str] = &[
    "allCompilerArgs",
    "args",
    "compilerArgs",
    "excludes",
    "freeCompilerArgs",
    "includes",
    "jvmArgs",
];

/// What gives the project away: with it, code of any name can add to it. The
/// dependencies have a rule of their own.
const HANDLES: &[&str] = &["configurations", "project", "rootProject"];

/// Most templates in templates that are looked at.
const MAX_TEMPLATES: usize = 2;

/// By name, the forms that it has at every place.
static FORMS: LazyLock<HashMap<&str, Vec<&str>>> = LazyLock::new(|| {
    let mut out: HashMap<&str, Vec<&str>> = HashMap::new();
    for w in ANYWHERE.split_whitespace() {
        let end = w.find(['{', ':']).unwrap_or(w.len());
        out.entry(&w[..end]).or_default().push(&w[end..]);
    }
    out
});
static BLOCKS: LazyLock<HashSet<&str>> = LazyLock::new(|| IN_BLOCKS.split_whitespace().collect());
static KNOWN: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    let inside = INSIDE.iter().chain(MADE);
    let inside = inside.flat_map(|(_, names)| names.split(' '));
    let more = FORMS.keys().chain(BLOCKS.iter()).copied().chain(inside);
    GRADLES.split_whitespace().chain(more).collect()
});

fn is_gradles(word: &str) -> bool {
    KNOWN.contains(word)
        || HARMLESS.contains(&word)
        || is_keyword(word)
        || is_configuration(word)
        || gradle_reach::is_core_plugin(word)
}

/// Whether `names`, [`INSIDE`] or [`MADE`], has `word` in a block.
fn inside(names: &[(&str, &str)], block: &str, word: &str) -> bool {
    let has = |list: &str, w: &str| list.split(' ').any(|x| x == w);
    names.iter().any(|(b, n)| has(b, block) && has(n, word))
}

/// Where a word of a script is.
#[derive(Debug, Clone, Copy, Default)]
struct At<'t> {
    /// The nearest block that has a name.
    block: Option<&'t str>,
    /// One around it is `dependencies`.
    in_deps: bool,
    /// The closure around it is given other projects, as `it` or by this name.
    each: Option<&'t str>,
}

/// What is known of a whole script.
#[derive(Clone, Copy)]
struct Script {
    settings: bool,
    /// It applies some plugin, or another script does so for it.
    plugged: bool,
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
    let script = Script {
        settings: matches!(of, Of::Settings),
        plugged: v
            .toks
            .iter()
            .any(|t| t.is_id("plugins") || t.is_id("apply")),
    };
    let found = names(v, claims, &own, script, 0);
    Strange {
        sources: sources(v),
        sets: makes_sets(v),
        ..found
    }
}

fn names(
    v: &View<'_>,
    claims: &[(usize, usize)],
    own: &HashSet<&str>,
    script: Script,
    deep: usize,
) -> Strange {
    const CALLS: Strange = Strange {
        names: true,
        calls: true,
        sources: false,
        sets: false,
    };
    let mut found = Strange::default();
    // The line of an `import`.
    let mut import = None;
    let mut claim = claims.iter().copied().peekable();
    let mut end = 0usize;
    // The accessors of a catalog have any name: `libs.versions.x.get()`.
    let mut accessor = false;
    // By open brace, what is around it.
    let mut open: Vec<(At<'_>, usize)> = Vec::new();
    let mut now = At::default();
    // How many round brackets are open in it.
    let mut round = 0usize;
    for (i, t) in v.toks.iter().enumerate() {
        step(1);
        if t.is_p('{') {
            open.push((now, round));
            round = 0;
            let head = v.head(i);
            let word = head.word.map(|w| v.toks[w].text.as_str());
            let named = word.filter(|w| !is_keyword(w) && !RUNS.contains(w));
            now = At {
                block: named.or(now.block),
                in_deps: now.in_deps || named == Some("dependencies"),
                each: over_projects(v, head.start, i).or(now.each.filter(|&e| {
                    // Another closure has an `it` of its own.
                    e != "it" || word.is_none_or(|w| is_keyword(w) || w == "afterEvaluate")
                })),
            };
        } else if t.is_p('}') {
            (now, round) = open.pop().unwrap_or_default();
        } else if t.is_p('(') {
            round += 1;
        } else if t.is_p(')') {
            round = round.saturating_sub(1);
        }
        if let Some(c) = claim.next_if(|c| c.0 <= i) {
            end = c.1;
            if v.kotlin && i == c.0 && is_function(v, i, own) {
                return CALLS;
            }
        }
        // What a declaration has is a row, or a row without a usable name.
        if i < end {
            if v.kotlin && t.kind == Kind::Num {
                return CALLS;
            }
            continue;
        }
        let word = t.text.as_str();
        let member = i > 0 && v.p(i - 1, '.');
        let called = v.called(i) || v.p(i + 1, '{');
        if t.is_id("import") {
            import = Some(t.line);
        }
        // In Groovy: a class, also a known name, as one of the logic can have it.
        let mut calls = v.kotlin || import == Some(t.line) || word.starts_with(char::is_uppercase);
        let bad = match t.kind {
            // `"common"(project)`.
            Kind::Str => {
                let inner = match t.interp {
                    true => templates(v, word, own, script, deep),
                    false => Strange::default(),
                };
                calls = v.kotlin || inner.calls;
                v.p(i + 1, '(') || inner.names
            }
            Kind::Num => false,
            Kind::Punct => v.kotlin && sign(v, i, own, round > 0),
            Kind::Ident => {
                accessor = word == "libs" && !member || accessor && member;
                // `group: 'x'`, `f(name = x)`.
                let label = v.p(i + 1, ':') && !v.p(i + 2, ':')
                    || v.p(i + 1, '=') && i > 0 && (v.p(i - 1, '(') || v.p(i - 1, ','));
                let annotation = i > 0 && v.p(i - 1, '@');
                if label || annotation {
                    false
                } else if accessor {
                    // `alias libs.plugins.x apply false`.
                    let called = called && !v.id(i + 1, "apply");
                    called && !is_gradles(word)
                } else {
                    let known = is_gradles(word) && (!v.kotlin || has(v, i, now, script));
                    let given = given_away(v, i) || hands_on(v, i, now);
                    calls |= given;
                    given || !(known || own.contains(word))
                }
            }
        };
        if bad && calls {
            return CALLS;
        }
        found.names |= bad;
    }
    found
}

/// Whether what looks like a declaration, `format("x")` in `dependencies`, is
/// a call of something that is no configuration: by its name, or as `x` names
/// no package.
fn is_function(v: &View<'_>, i: usize, own: &HashSet<&str>) -> bool {
    let Some(t) = v.toks.get(i).filter(|t| t.kind == Kind::Ident) else {
        return false;
    };
    let word = t.text.as_str();
    if is_configuration(word) || own.contains(word) || inside(INSIDE, "dependencies", word) {
        return false;
    }
    let name = v
        .toks
        .get(i + 2)
        .filter(|_| v.p(i + 1, '(') && v.p(i + 3, ')'));
    let no_package = name.is_some_and(|s| is_plain(s) && !s.text.contains(':'));
    no_package || HARMLESS.contains(&word) || BLOCKS.contains(word)
}

/// What the templates of the string `s` have that is strange.
fn templates(v: &View<'_>, s: &str, own: &HashSet<&str>, script: Script, deep: usize) -> Strange {
    const UNKNOWN: Strange = Strange {
        names: true,
        calls: true,
        sources: false,
        sets: false,
    };
    let mut found = Strange::default();
    let mut rest = s;
    while let Some((_, after)) = rest.split_once('$') {
        step(1);
        let code = match after.strip_prefix('{') {
            Some(code) => {
                let mut open = 1usize;
                let end = code.find(|c| {
                    open += usize::from(c == '{');
                    open -= usize::from(c == '}');
                    open == 0
                });
                // Without an end it is not known.
                let Some(end) = end else { return UNKNOWN };
                rest = &code[end..];
                &code[..end]
            }
            None => {
                let end = after.find(|c: char| !c.is_alphanumeric() && c != '_');
                let (code, more) = after.split_at(end.unwrap_or(after.len()));
                rest = more;
                code
            }
        };
        // `"$project"` is its name.
        if code.is_empty() || HANDLES.contains(&code) {
            continue;
        }
        if deep == MAX_TEMPLATES {
            return UNKNOWN;
        }
        step(code.len());
        let toks = lex(code, v.kotlin, MAX_NESTING);
        let m = matching(&toks);
        let kotlin = v.kotlin;
        let v = View {
            toks: &toks,
            m: &m,
            kotlin,
        };
        let inner = names(&v, &[], own, script, deep + 1);
        if inner.calls {
            return inner;
        }
        found.names |= inner.names;
    }
    found
}

/// Most brackets in brackets of a template that are looked at.
const MAX_NESTING: usize = 16;

/// Whether the project, or what adds to it, is handed on at `i`:
/// `Category.add(project)`.
fn given_away(v: &View<'_>, i: usize) -> bool {
    let word = v.toks[i].text.as_str();
    let member = i > 0 && v.p(i - 1, '.');
    let handle = HANDLES.contains(&word) && !(member && !word.ends_with("roject"));
    // `configurations["x"]` is Gradle's, `project["x"]` is not.
    let used = ['.', '(', '{', '?', '!', '=', ':', '@', '-']
        .iter()
        .any(|&c| v.p(i + 1, c))
        || (v.p(i + 1, '[') && word == "configurations");
    // `x == project`, `val name: String by project`.
    let compared = i > 1 && v.p(i - 1, '=') && (v.p(i - 2, '=') || v.p(i - 2, '!'));
    let read = v.kotlin && i > 0 && v.id(i - 1, "by");
    (handle || word == "this") && !used && !compared && !read && !configures(v, i)
}

/// Whether the project at `i` is what Gradle's own `configure(rootProject)` is
/// for.
fn configures(v: &View<'_>, i: usize) -> bool {
    let Some(f) = i.checked_sub(2).filter(|_| v.p(i - 1, '(')) else {
        return false;
    };
    let of = f.checked_sub(2).filter(|_| v.p(f - 1, '.'));
    let own = f == 0
        || !v.p(f - 1, '.')
        || of.is_some_and(|o| {
            ["project", "rootProject", "this"]
                .iter()
                .any(|w| v.id(o, w))
        });
    v.id(f, "configure") && own && v.p(i + 1, ')')
}

/// The name that the closure at `open` has for what it is given, when the
/// statement from `start` on is over projects: `subprojects { p -> }`.
fn over_projects<'t>(v: &View<'t>, start: usize, open: usize) -> Option<&'t str> {
    let head = v.toks.get(start.max(open.saturating_sub(MAX_HEAD))..open)?;
    // `configure(rootProject) {`.
    let one = |k: usize| v.id(k, "rootProject") && configures(v, k);
    let over = head.iter().any(|t| {
        step(1);
        PROJECTS.iter().any(|w| t.is_id(w))
    });
    let over = over || open.checked_sub(2).is_some_and(one);
    let named = v.p(open + 2, '-') && v.p(open + 3, '>');
    let name = v.toks.get(open + 1).filter(|_| named);
    over.then(|| name.map_or("it", |t| t.text.as_str()))
}

/// What gives a closure other projects.
const PROJECTS: &[&str] = &[
    "allprojects",
    "childProjects",
    "getAllprojects",
    "getSubprojects",
    "subprojects",
];

/// Most tokens before a closure that are looked at.
const MAX_HEAD: usize = 32;

/// Whether the project that a closure is given is handed on at `i` to a
/// function of a class: `subprojects { Files.add(it) }`.
fn hands_on(v: &View<'_>, i: usize, now: At<'_>) -> bool {
    let Some(name) = now.each else { return false };
    let word = &v.toks[i];
    let of = i
        .checked_sub(1)
        .filter(|_| word.is_id(name) || word.is_id("delegate"));
    let Some(before) = of else { return false };
    // Not a value of it.
    if ['.', '(', '{', '[', '?', '-']
        .iter()
        .any(|&c| v.p(i + 1, c))
    {
        return false;
    }
    // `Files.add(it)`, `Files.add(x, it)` and in Groovy `Files.add it`.
    let called = match v.p(before, '(') || v.p(before, ',') {
        true => opened(v, before).and_then(|o| o.checked_sub(1)),
        false => Some(before),
    };
    let Some(f) = called.filter(|&f| v.toks[f].kind == Kind::Ident && f > 1) else {
        return false;
    };
    let class = &v.toks[f - 2];
    v.p(f - 1, '.')
        && class.kind == Kind::Ident
        && class.text.starts_with(char::is_uppercase)
        && !["Objects", "String"].contains(&class.text.as_str())
}

/// The round bracket that is open at `k`, when it is near.
fn opened(v: &View<'_>, mut k: usize) -> Option<usize> {
    for _ in 0..MAX_HEAD {
        step(1);
        if v.p(k, '(') {
            return Some(k);
        }
        if [')', ']', '}'].iter().any(|&c| v.p(k, c)) {
            k = v.pair(k).filter(|&o| o < k)?;
        }
        k = k.checked_sub(1)?;
    }
    None
}

/// How the word at `i` is called: the place of the bracket, behind `<T>`.
fn call(v: &View<'_>, i: usize) -> Option<usize> {
    let opens = |k: usize| (v.p(k, '(') || v.p(k, '{')).then_some(k);
    if !v.p(i + 1, '<') {
        return opens(i + 1);
    }
    let mut deep = 0usize;
    for k in i + 1..i + MAX_TYPES {
        step(1);
        deep += usize::from(v.p(k, '<'));
        deep -= usize::from(v.p(k, '>'));
        if deep == 0 {
            return opens(k + 1);
        }
    }
    None
}

/// Most tokens of the types of a call that are looked at.
const MAX_TYPES: usize = 32;

/// Whether Gradle has the name at `i` of a Kotlin script there and in that
/// form.
fn has(v: &View<'_>, i: usize, now: At<'_>, script: Script) -> bool {
    let word = v.toks[i].text.as_str();
    let forms = FORMS.get(word);
    let class = word.starts_with(char::is_uppercase);
    if i > 0 && v.p(i - 1, '.') {
        let Some(of) = v.back(i, 2) else { return true };
        // `"g:a:1".add()`.
        if of.kind == Kind::Str {
            return HARMLESS.contains(&word) || STRINGS.contains(&word);
        }
        if ["project", "rootProject", "this"]
            .iter()
            .any(|p| of.is_id(p))
        {
            // `project.include("x")`: a name of settings or `dependencies`.
            let elsewhere = IN_SETTINGS.contains(&word) || IN_DEPS.contains(&word);
            return !elsewhere && forms.is_some_and(|f| fits(v, i, f));
        }
        // `tasks.license()`: nothing but its block has it.
        return !["developer", "developers", "license", "licenses", "scm"].contains(&word);
    }
    if class || is_keyword(word) || ["it", "this", "true", "false", "null"].contains(&word) {
        return true;
    }
    if let Some(block) = now.block {
        if inside(INSIDE, block, word) || (script.plugged && inside(MADE, block, word)) {
            return true;
        }
        // `java`, `` `maven-publish` ``, `id("x") version "1"`.
        if block == "plugins" && (gradle_reach::is_core_plugin(word) || word == "version") {
            return true;
        }
        let holds = HOLDERS.contains(&block) || WHOLE.contains(&block);
        let finds = || {
            let mut of = CONTAINERS.iter().filter(|(b, _)| *b == block);
            of.any(|(_, lacks)| FINDS.contains(&word) && !lacks.contains(&word))
        };
        if BLOCKS.contains(word) && (!holds || finds()) {
            return true;
        }
    }
    // Something of another kind of script, or of another block.
    if (IN_SETTINGS.contains(&word) && !script.settings)
        || (IN_DEPS.contains(&word) && !now.in_deps)
    {
        return false;
    }
    match forms {
        Some(f) => fits(v, i, f),
        None if BLOCKS.contains(word) => false,
        // A package, and what is no more than a value. `format("x")` is a
        // function of strings, and none by itself.
        None => {
            v.p(i + 1, '.')
                || (HARMLESS.contains(&word) && (call(v, i).is_none() || OF_ANY.contains(&word)))
                || is_configuration(word)
                || INFIX.contains(&word)
        }
    }
}

/// Functions of strings.
const STRINGS: &[&str] = &[
    "format",
    "length",
    "let",
    "plus",
    "replace",
    "takeIf",
    "toRegex",
    "trimIndent",
];

/// Words between two values.
const INFIX: &[&str] = &["and", "by", "or", "to", "until"];

/// Whether the word at `i` is used in one of these forms.
fn fits(v: &View<'_>, i: usize, forms: &[&str]) -> bool {
    let Some(o) = call(v, i) else {
        // `project`, `tasks.x`: a value, which all but the functions are.
        return forms.iter().any(|f| !f.starts_with(':')) || v.p(i + 1, '.') || v.p(i + 1, ':');
    };
    if v.p(o, '{') {
        return forms.contains(&"{");
    }
    let Some(c) = v.pair(o) else { return false };
    let number = v.toks.get(o + 1).is_some_and(|t| t.kind == Kind::Num);
    let mut args = usize::from(c > o + 1);
    let mut k = o + 1;
    while k < c {
        step(1);
        if ['(', '[', '{'].iter().any(|&b| v.p(k, b)) {
            k = v.pair(k).unwrap_or(c);
        }
        args += usize::from(v.p(k, ',') && k + 1 < c);
        k += 1;
    }
    args += usize::from(v.p(c + 1, '{'));
    // `project("x", 1)`.
    let last = c.checked_sub(1).and_then(|k| v.toks.get(k));
    let number = number || (args > 1 && last.is_some_and(|t| t.kind == Kind::Num));
    forms.iter().any(|f| match f.as_bytes() {
        [b':', least, most] => {
            let digit = |b: &u8| usize::from(b.saturating_sub(b'0'));
            let few = args <= digit(most) || b"*+".contains(most);
            args >= digit(least) && few && (!number || *most == b'+')
        }
        _ => false,
    })
}

/// Whether the sign at `i` of a Kotlin script can be a function of the build
/// logic: `project += "x"`, `+"x"`, `tasks["x"] = y`. `round`: it is between
/// round brackets, where a value goes on in the next line.
fn sign(v: &View<'_>, i: usize, own: &HashSet<&str>, round: bool) -> bool {
    let left = |k: usize| -> Option<&Tok> {
        let end = v.toks.get(k)?;
        let closed = end.is_p(')') || end.is_p(']');
        let at = if closed {
            v.pair(k)?.checked_sub(1)?
        } else {
            k
        };
        v.toks.get(at)
    };
    let text = |t: Option<&Tok>| t.map_or(String::new(), |t| t.text.clone());
    if v.p(i, ']') && v.p(i + 1, '=') && !v.p(i + 2, '=') {
        let of = text(left(i));
        return FORMS.contains_key(of.as_str()) && !["ext", "extra"].contains(&of.as_str());
    }
    let sign = ['+', '-', '*', '/', '%'].iter().any(|&c| v.p(i, c));
    if !sign || v.p(i + 1, '>') {
        return false;
    }
    let before = i.checked_sub(1);
    let of = text(before.and_then(left));
    if v.p(i + 1, '=') {
        return !LISTS.contains(&of.as_str()) && !own.contains(of.as_str());
    }
    let twice = |k: usize| v.toks[i].kind == Kind::Punct && v.toks.get(k) == Some(&v.toks[i]);
    if twice(i + 1) || before.is_some_and(twice) {
        return false;
    }
    if !v.ends_value(i) {
        return !round && v.toks.get(i + 1).is_none_or(|t| t.kind != Kind::Num);
    }
    // Of a list or a string Gradle and Kotlin have it.
    let forms = FORMS.get(of.as_str());
    let member = i > 1 && v.p(i - 2, '.');
    let known = forms.is_some_and(|f| f.contains(&":0*") || f.contains(&":0+"));
    !member && forms.is_some() && !known && !["description", "name", "path"].contains(&of.as_str())
}

/// Whether a script names other folders of sources than those that are read.
/// The sources of a test are no part of what a build makes.
fn sources(v: &View<'_>) -> bool {
    let test =
        |t: &Tok| t.kind != Kind::Punct && (t.text.starts_with("test") || t.text.contains("Test"));
    // By open brace, whether it is for a test.
    let mut open: Vec<bool> = Vec::new();
    for (i, t) in v.toks.iter().enumerate() {
        step(1);
        if t.is_p('{') {
            let head = v.head(i);
            let of = v.toks.get(head.start..i).unwrap_or(&[]);
            let of = of.get(..of.len().min(MAX_FOLDERS)).unwrap_or(&[]);
            let main = head.word.is_some_and(|w| v.id(w, "main"));
            open.push(!main && (of.iter().any(test) || open.last() == Some(&true)));
        } else if t.is_p('}') {
            open.pop();
        }
        if !["srcDir", "srcDirs", "setSrcDirs"]
            .iter()
            .any(|w| t.is_id(w))
        {
            continue;
        }
        // `srcDirs.first()` reads them.
        let set = v.called(i)
            || (v.p(i + 1, '=') && !v.p(i + 2, '='))
            || (v.p(i + 1, '+') && v.p(i + 2, '='));
        let from = v.chain_start(i).max(i.saturating_sub(MAX_FOLDERS));
        let of = v.toks.get(from..i).unwrap_or(&[]);
        let of_test = open.last() == Some(&true) || of.iter().any(test);
        if set && !of_test && moves(v, i) {
            return true;
        }
    }
    false
}

/// Whether the set of sources `name` is that of the logic, or of a test.
fn is_usual_set(name: &str) -> bool {
    name == "main" || name.starts_with("test") || name.contains("Test")
}

/// Whether a script can make a set of sources beside `main` and those of a
/// test. To read one of these, `sourceSets.test.runtimeClasspath`, makes none.
fn makes_sets(v: &View<'_>) -> bool {
    let all = v.toks.iter().enumerate();
    all.filter(|(_, t)| t.is_id("sourceSets")).any(|(i, _)| {
        step(1);
        let k = i + 1;
        if v.p(k, '{') {
            let end = v.pair(k).unwrap_or(v.toks.len());
            return !has_usual_sets(v, k + 1, end);
        }
        if v.p(k, '[') {
            let name = v.toks.get(k + 1).filter(|_| v.p(k + 2, ']'));
            return !name.is_some_and(|t| is_plain(t) && is_usual_set(&t.text));
        }
        // `checkstyle { sourceSets = [sourceSets.main] }`.
        let given = v.p(k, '=') && !v.p(k + 1, '=');
        !given && !(v.p(k, '.') && is_usual(v, k + 1))
    })
}

/// Whether each statement between `k` and `end`, in `sourceSets { }`, is
/// about a set that is a usual one.
fn has_usual_sets(v: &View<'_>, mut k: usize, end: usize) -> bool {
    while k < end {
        step(1);
        if v.p(k, ';') {
            k += 1;
            continue;
        }
        if !is_usual(v, k) {
            return false;
        }
        // The rest of the statement: to its block, or to the end of the line.
        let line = v.toks.get(k).map(|t| t.line);
        while k < end && v.toks.get(k).map(|t| t.line) == line && !v.p(k, ';') {
            step(1);
            let block = v.p(k, '{');
            if block || v.p(k, '(') || v.p(k, '[') {
                k = v.pair(k).filter(|&c| c > k).unwrap_or(end);
            }
            k += 1;
            if block {
                break;
            }
        }
    }
    true
}

/// Whether what starts at `k`, behind `sourceSets.` or in its block, is about
/// a set that is a usual one.
fn is_usual(v: &View<'_>, k: usize) -> bool {
    const MAKES: &[&str] = &["create", "maybeCreate", "register"];
    const FINDS: &[&str] = &["findByName", "getAt", "getByName", "named"];
    const BY: &[&str] = &["creating", "existing", "getting", "registering"];
    const EACH: &[&str] = &["all", "configureEach", "each", "forEach"];
    let Some(t) = v.toks.get(k) else { return false };
    let is = |all: &[&str]| t.kind == Kind::Ident && all.contains(&t.text.as_str());
    // `val x by creating`, `val x by sourceSets.creating`.
    if v.id(k, "val") && v.id(k + 2, "by") {
        return v.toks.get(k + 1).is_some_and(|t| is_usual_set(&t.text));
    }
    if is(BY) {
        let name = k.checked_sub(4).filter(|&n| v.id(n + 1, "by"));
        return name.is_some_and(|n| is_usual_set(&v.toks[n].text));
    }
    if is(MAKES) || is(FINDS) {
        // `named("main")`, `create 'x'`, `create<T>("x")`.
        let from = call(v, k).unwrap_or(k) + 1;
        let whole = !v.p(from + 1, '+') && !v.p(from + 1, '.');
        let name = v.toks.get(from).filter(|_| whole);
        return name.is_some_and(|t| is_plain(t) && is_usual_set(&t.text));
    }
    if is(EACH) {
        let end = call(v, k).and_then(|o| v.pair(o));
        let of = end.and_then(|end| v.toks.get(k..end));
        return of.is_some_and(|of| {
            step(of.len());
            let mut makes = MAKES.iter().chain(BY);
            !makes.any(|w| of.iter().any(|t| t.is_id(w)))
        });
    }
    (t.kind == Kind::Ident || is_plain(t)) && is_usual_set(&t.text)
}

/// Whether the folders that are named at `i` are others than `src/main`, or
/// may be: what is not a string on the same line is not known.
fn moves(v: &View<'_>, i: usize) -> bool {
    if names_none(v, i) {
        return false;
    }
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

/// Whether the list that is given at `i` is an empty one and nothing else:
/// `srcDirs = []`, `setSrcDirs(emptyList())`. A set of sources has none then.
fn names_none(v: &View<'_>, i: usize) -> bool {
    let (from, given) = match (v.p(i + 1, '='), v.p(i + 1, '(')) {
        (true, _) => (i + 2, false),
        (_, true) => (i + 2, true),
        _ => return false,
    };
    const EMPTY: &[&str] = &["emptyList", "emptySet", "files", "listOf", "setOf"];
    let end = if v.p(from, '[') && v.p(from + 1, ']') {
        from + 2
    } else if EMPTY.iter().any(|w| v.id(from, w)) && v.p(from + 1, '(') && v.p(from + 2, ')') {
        from + 3
    } else {
        return false;
    };
    let end = match given {
        true if v.p(end, ')') => end + 1,
        true => return false,
        false => end,
    };
    // More than that can follow: `[] + x`.
    let last = v.toks.get(end - 1).map(|t| t.line);
    let next = v.toks.get(end);
    next.is_none_or(|n| n.is_p('}') || n.is_p(';') || Some(n.line) != last && !n.is_p('.'))
}

/// Most tokens looked at after a `srcDirs`. With more they are not known.
const MAX_FOLDERS: usize = 64;
