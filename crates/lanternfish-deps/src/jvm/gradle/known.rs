//! Which names and signs of a script are Gradle's own, for a build of which
//! some logic is away. What is not may call something in there.
//!
//! In Groovy a name is enough: code that is away has a class of its own, and
//! is given the project. In Kotlin a function or a property for `Project` can
//! have any name, without an import: `license()`, `project("x", 1)` and
//! `project += "x"` are calls of the logic when it has them. What Gradle has
//! itself wins over these, so there a name counts only where Gradle has it
//! ([`INSIDE`], [`IN_BLOCKS`]) and in the form that it has ([`ANYWHERE`]).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use super::rule::{HARMLESS, Of, View, is_configuration, is_keyword};
use super::{Kind, Tok, gradle_reach, lex, matching};
use crate::folders::is_in;
use crate::work::step;

/// What a script says that matters when some of the build logic is away.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::jvm) struct Strange {
    /// It has a name that is not known to be Gradle's own, or its own.
    pub(in crate::jvm) names: bool,
    /// It names folders of sources that are not those that are read.
    pub(in crate::jvm) sources: bool,
}

/// Names that Gradle, its own plugins, Java, Kotlin and Groovy have beside
/// those in the lists below, as far as ordinary build scripts use them. With
/// one that is missing here a script is noted without need, so the list can be
/// short; it has none that a build is likely to give a helper of its own.
const GRADLES: &str = "
absolutePath abstract AbstractArchiveTask addAll ALL all annotationProcessorPath any api archiveFile
archivesBaseName archivesName asFile asPath Attribute BIN Boolean boolean break buildDirectory by
ByteArrayOutputStream capability catch Category classes classesDirs classifier collect
compileClasspath compilerArgs components ConfigurableFileCollection configuration constructor
contains continue Copy creating Date default DefaultTask Delete directory DirectoryProperty
disallowChanges distributionType distributionUrl DuplicatesStrategy err eventDate every EXCLUDE Exec
FAIL FAIL_ON_PROJECT_REPOS FAILED false File FileCollection fileMode Files filterKeysOnly find
findAll findByName first flatMap for FULL getByType getting GradleException GradleVersion
gradleVersion groovy imports in INCLUDE Inject Input InputFile InputFiles Int Integer interface
Internal internal invoke io isPresent it JacocoReport jacocoTestReport Jar JavaCompile Javadoc
javadocJar JavaExec JavaLanguageVersion JavaPlugin JavaPluginExtension JavaVersion javax jvm key
last launcherFor length let LibraryElements lifecycle line lines List list logging Long
mainClassName Map map mavenJava MavenPublication metaInf mkdirs module net new nio null of
OperatingSystem orElse org orNull out output OutputDirectory OutputFile outputFile Override override
parallel parentFile PASSED PathSensitivity Pattern plugin PREFER_PROJECT PREFER_SETTINGS private
Project projectDirectory projects Properties Property Provider publish readText registering
RegularFile RegularFileProperty RepositoriesMode resolve runtimeClasspath Set set setProjectDir
SKIPPED sources sourcesJar String Suppress Sync System Tar TaskAction Test testClasses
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

/// The blocks that have names which no other has, and these names.
const INSIDE: &[(&str, &str)] = &[
    ("plugins", "alias id version"),
    (
        "dependencyResolutionManagement pluginManagement",
        "repositoriesMode resolutionStrategy versionCatalogs",
    ),
    (
        "repositories",
        "exclusiveContent flatDir google gradlePluginPortal ivy maven mavenCentral mavenLocal",
    ),
    (
        "google ivy maven mavenCentral mavenLocal",
        "allowInsecureProtocol artifactUrls content credentials isAllowInsecureProtocol mavenContent metadataSources name url",
    ),
    (
        "content filter mavenContent",
        "includeGroup includeModule releasesOnly snapshotsOnly",
    ),
    ("exclusiveContent", "filter forRepository"),
    ("credentials", "password username"),
    ("publishing", "publications"),
    (
        "pom",
        "description developers inceptionYear licenses name scm url",
    ),
    ("developers", "developer"),
    ("licenses", "license"),
    ("developer license scm", "distribution id name url"),
    ("artifacts", "add"),
    ("dependencies", "add annotationProcessor constraints"),
    ("constraints", "add because"),
    ("gradlePlugin", "plugins"),
    ("signing", "required sign"),
    (
        "java",
        "registerFeature toolchain withJavadocJar withSourcesJar",
    ),
    ("java toolchain", "languageVersion vendor"),
    ("sourceSets", "main test"),
    (
        "tasks",
        "build compileJava compileTestJava jar javadoc processResources processTestResources test wrapper",
    ),
    ("testing", "suites"),
    ("versionCatalogs", "create"),
];

/// Names that what a block configures has: a task, a set of sources, a
/// publication or a configuration.
const IN_BLOCKS: &str = "
archiveBaseName archiveClassifier archiveExtension archiveFileName archiveVersion args artifact
artifactId attribute attributes because classpath commandLine configureEach content create
dependsOn destinationDir destinationDirectory dir dirs doFirst doLast duplicatesStrategy each
eachFile enabled encoding environment events exceptionFormat exclude excludes executable expand
extendsFrom filter finalizedBy forEach from getByName groupId id implementationClass inputs include
includeEmptyDirs includes instruction into isCanBeConsumed isCanBeResolved isEnabled isTransitive
java javaLauncher jvmArgs languageVersion main mainClass manifest matching maxHeapSize
maxParallelForks minHeapSize mustRunAfter named onlyIf option options outputs pom register reports
required resolutionStrategy resources shouldRunAfter showCauses showExceptions showStackTraces
showStandardStreams source sourceSets srcDir srcDirs strictly systemProperty targets test
testLogging toolVersion transitive url useJUnit useJUnitPlatform useTestNG value vendor withType
workingDir xml
";

/// Blocks that hold others, or run them for a project. They have none of the
/// names in [`IN_BLOCKS`] but those that find or make one.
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
    let inside = INSIDE.iter().flat_map(|(_, names)| names.split(' '));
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

/// The names of [`INSIDE`] in a block.
fn inside(block: &str) -> impl Iterator<Item = &'static str> {
    let of = move |(blocks, _): &&(&str, &str)| blocks.split(' ').any(|b| b == block);
    INSIDE.iter().filter(of).flat_map(|(_, n)| n.split(' '))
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
    Strange {
        names: names(v, claims, &own, 0),
        sources: sources(v),
    }
}

fn names(v: &View<'_>, claims: &[(usize, usize)], own: &HashSet<&str>, deep: usize) -> bool {
    let mut claim = claims.iter().copied().peekable();
    let mut end = 0usize;
    // The accessors of a catalog have any name: `libs.versions.x.get()`.
    let mut accessor = false;
    // By open brace, the block around it that has a name.
    let mut open: Vec<(Option<&str>, usize)> = Vec::new();
    let mut now: Option<&str> = None;
    // How many round brackets are open in it.
    let mut round = 0usize;
    for (i, t) in v.toks.iter().enumerate() {
        step(1);
        if t.is_p('{') {
            open.push((now, round));
            round = 0;
            let word = v.head(i).word.map(|w| v.toks[w].text.as_str());
            now = word.filter(|w| !is_keyword(w) && !RUNS.contains(w)).or(now);
        } else if t.is_p('}') {
            (now, round) = open.pop().unwrap_or_default();
        } else if t.is_p('(') {
            round += 1;
        } else if t.is_p(')') {
            round = round.saturating_sub(1);
        }
        if let Some(c) = claim.next_if(|c| c.0 <= i) {
            end = c.1;
        }
        // What a declaration has is a row, or a row without a usable name.
        if i < end {
            if v.kotlin && t.kind == Kind::Num {
                return true;
            }
            continue;
        }
        let word = t.text.as_str();
        let member = i > 0 && v.p(i - 1, '.');
        let called = v.called(i) || v.p(i + 1, '{');
        let bad = match t.kind {
            // `"common"(project)`.
            Kind::Str => v.p(i + 1, '(') || (t.interp && templates(v, word, own, deep)),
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
                    let known = is_gradles(word) && (!v.kotlin || has(v, i, now));
                    given_away(v, i) || !(known || own.contains(word))
                }
            }
        };
        if bad {
            return true;
        }
    }
    false
}

/// Whether the templates of the string `s` have something strange.
fn templates(v: &View<'_>, s: &str, own: &HashSet<&str>, deep: usize) -> bool {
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
                let Some(end) = end else { return true };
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
            return true;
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
        if names(&v, &[], own, deep + 1) {
            return true;
        }
    }
    false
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
    (handle || word == "this") && !used && !compared && !read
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

/// Whether Gradle has the name at `i` of a Kotlin script there, in the block
/// `now`, and in that form.
fn has(v: &View<'_>, i: usize, now: Option<&str>) -> bool {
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
            return forms.is_some_and(|f| fits(v, i, f));
        }
        // `tasks.license()`: nothing but its block has it.
        return !["developer", "developers", "license", "licenses", "scm"].contains(&word);
    }
    if class || is_keyword(word) || ["it", "this", "true", "false", "null"].contains(&word) {
        return true;
    }
    if now.is_some_and(|b| inside(b).any(|n| n == word)) {
        return true;
    }
    // `java`, `` `maven-publish` ``.
    if now == Some("plugins") && gradle_reach::is_core_plugin(word) {
        return true;
    }
    let holds = now.is_none_or(|b| HOLDERS.contains(&b));
    if BLOCKS.contains(word) && now.is_some() && (!holds || FINDS.contains(&word)) {
        return true;
    }
    match forms {
        Some(f) => fits(v, i, f),
        None if BLOCKS.contains(word) => false,
        // A package, and what is no more than a value or a function of it.
        None => {
            v.p(i + 1, '.')
                || HARMLESS.contains(&word)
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
