//! The rule for Gradle scripts: what is understood, and that everything else
//! which can add a dependency is disclosed. This is the one place that says
//! it; [`super::unread`] carries the result to the scripts that use a file.
//!
//! A script is a program and is never run, so no list of the ways to add a
//! dependency can be whole. The rule therefore lists what is understood.
//!
//! **Read** (the scanner in [`super`] makes rows and gives the tokens as
//! [`Claims`]): in a `dependencies { ... }` block, at the start of a
//! statement, `name <notation>`, `name(<notation>)`, `"name"(<notation>)`,
//! `add("name", <notation>)` and `configurations["name"](<notation>)`, also
//! below `if`, `each`, `all` and the like; `mavenBom` of the Spring plugin
//! and `artifact` of the protobuf plugin. A notation that is not understood
//! has a row without a usable name, which is disclosed as such.
//!
//! **Adds nothing**, in a `dependencies` block: the calls in [`OPTIONS`] in
//! the closure of a declaration that was read, the blocks in [`DESCRIBES`],
//! the functions in [`HARMLESS`] (not one of the script with such a name,
//! nor one of an object that is given the project), those in [`OVER`] with a
//! closure that is written there, the members in [`READS`] of a dependency
//! handler, and reading a variable or a property for its value. This holds
//! in the head of an `if` and in the value of an assignment too.
//!
//! **Everything else is disclosed**, wherever it is written:
//!
//! 1. the dependency handler (`dependencies`, `getDependencies()`,
//!    `DependencyHandler`, a dependency factory) used in any other way;
//! 2. a call of, or a reference to, a configuration by a name that Gradle or
//!    this script gives it ([`is_configuration`]);
//! 3. in a `dependencies` block, any other call, an operator such as `<<`,
//!    a reference to a function, an assignment to a property of something
//!    else, and a statement that is only a name;
//! 4. a call by a computed name, `add` with two arguments, a configuration
//!    made of dependencies, a script that is evaluated, code in a string
//!    that does one of these;
//! 5. a declaration that was read, when its name is also a function of this
//!    script, or when the package it names hangs on a variable that has more
//!    than one value ([`changing`]);
//! 6. a script whose brackets or quotes do not pair, when it has
//!    dependencies: what is in which block is not known then;
//! 7. a block for a project that is not known, a test suite and a method of
//!    a configuration: see [`super::places`].
//!
//! In settings and in the sources of the build logic no block is read, so
//! there every `dependencies` block is disclosed.
//!
//! One pass over the tokens, and for each a bounded look around it.

use std::collections::{HashMap, HashSet};

pub(in crate::jvm) use super::places::Others;
use super::{BROKEN, Kind, NO_MATCH, Tok, Val, idents_of, places, split_notation, stmt_start};
use crate::work::step;

/// `[head, end)` of every declaration that has rows, in order.
pub(super) type Claims = Vec<(usize, usize)>;

/// What is known of a script beside its tokens.
#[derive(Clone, Copy)]
pub(in crate::jvm) enum Of<'f> {
    /// A build script, a convention script or one that is applied by path.
    Build {
        claims: &'f [(usize, usize)],
        vars: &'f HashMap<String, Val>,
        /// Its variables are not those that its rows are made with.
        convention: bool,
    },
    Settings,
    /// A source of the build logic.
    Source,
}

/// Members of a dependency handler, or of a set of dependencies, that add
/// none: they make a notation, read, or configure something else. A closure
/// after one is looked at like any other code.
const READS: &[&str] = &[
    "all",
    "any",
    "artifactTypes",
    "asMap",
    "attributesSchema",
    "collect",
    "components",
    "configureEach",
    "constraints",
    "contains",
    "createArtifactResolutionQuery",
    "dependency",
    "each",
    "enforcedPlatform",
    "ext",
    "extensions",
    "extra",
    "filter",
    "find",
    "findAll",
    "first",
    "forEach",
    "gradleApi",
    "gradleTestKit",
    "isEmpty",
    "iterator",
    "kotlin",
    "localGroovy",
    "map",
    "matching",
    "modules",
    "none",
    "platform",
    "project",
    "registerTransform",
    "remove",
    "removeAll",
    "removeIf",
    "size",
    "stream",
    "testFixtures",
    "toList",
    "toSet",
    "toString",
    "variantOf",
    "withType",
];

/// Blocks of a `dependencies` block that describe dependencies and add none.
const DESCRIBES: &[&str] = &[
    "artifactTypes",
    "attributesSchema",
    "components",
    "constraints",
    "dependencySet",
    "modules",
    "registerTransform",
];

/// Calls in the closure of a declaration, which say more of it.
const OPTIONS: &[&str] = &[
    "addArtifact",
    "artifact",
    "attribute",
    "attributes",
    "capabilities",
    "copy",
    "doNotEndorseStrictVersions",
    "endorseStrictVersions",
    "named",
    "prefer",
    "reject",
    "rejectAll",
    "requireCapabilities",
    "requireCapability",
    "requireFeature",
    "strictly",
    "version",
];

/// Words that are no call although a value follows them.
const KEYWORDS: &[&str] = &[
    "as",
    "assert",
    "boolean",
    "case",
    "catch",
    "class",
    "const",
    "def",
    "default",
    "do",
    "else",
    "extends",
    "final",
    "finally",
    "for",
    "fun",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "int",
    "is",
    "lateinit",
    "new",
    "object",
    "package",
    "private",
    "public",
    "return",
    "static",
    "switch",
    "throw",
    "throws",
    "try",
    "val",
    "var",
    "void",
    "when",
    "while",
];

/// Functions that can stand in a `dependencies` block and only make or read
/// a value.
const HARMLESS: &[&str] = &[
    "arrayOf",
    "because",
    "capitalize",
    "check",
    "compareTo",
    "contains",
    "containsKey",
    "current",
    "emptyList",
    "endsWith",
    "enforcedPlatform",
    "environmentVariable",
    "equals",
    "error",
    "exclude",
    "exists",
    "file",
    "fileTree",
    "files",
    "findBundle",
    "findLibrary",
    "findPlugin",
    "findProject",
    "findProperty",
    "findVersion",
    "format",
    "get",
    "getOrElse",
    "getOrNull",
    "getProperty",
    "getenv",
    "gradleApi",
    "gradleProperty",
    "gradleTestKit",
    "hasProperty",
    "isEmpty",
    "isNotEmpty",
    "kotlin",
    "listOf",
    "localGroovy",
    "mapOf",
    "matches",
    "mutableListOf",
    "platform",
    "print",
    "println",
    "project",
    "property",
    "replace",
    "require",
    "requireNotNull",
    "setOf",
    "size",
    "split",
    "startsWith",
    "substring",
    "systemProperty",
    "testFixtures",
    "toBoolean",
    "toInt",
    "toInteger",
    "toLowerCase",
    "toString",
    "toUpperCase",
    "trim",
    "uppercase",
    "lowercase",
    "variantOf",
    "zipTree",
];

/// Functions that run the closure they are given, and nothing else.
const OVER: &[&str] = &[
    "afterEvaluate",
    "all",
    "also",
    "any",
    "apply",
    "collect",
    "configureEach",
    "each",
    "eachWithIndex",
    "filter",
    "filterNot",
    "find",
    "findAll",
    "flatMap",
    "forEach",
    "forEachIndexed",
    "ifPresent",
    "let",
    "map",
    "none",
    "onEach",
    "orElseGet",
    "repeat",
    "run",
    "tap",
    "use",
    "with",
    "withId",
    "withPlugin",
    "withType",
];

/// Those of [`OVER`] whose closure gives a value.
const GIVES: &[&str] = &[
    "any",
    "collect",
    "filter",
    "filterNot",
    "find",
    "findAll",
    "flatMap",
    "let",
    "map",
    "none",
    "orElseGet",
];

/// Classes whose functions make or read a value.
const CLASSES: &[&str] = &[
    "Boolean",
    "File",
    "Integer",
    "JavaVersion",
    "Math",
    "OperatingSystem",
    "Os",
    "String",
    "System",
];

/// What a call in a `dependencies` block can hang on that has no
/// dependencies to add.
const ROOTS: &[&str] = &[
    "System",
    "artifactTypes",
    "attributesSchema",
    "components",
    "constraints",
    "ext",
    "extra",
    "logger",
    "modules",
    "providers",
];

/// Calls that name a package and do not add it.
const NAMES: &[&str] = &[
    "because",
    "belongsTo",
    "capability",
    "dependency",
    "exclude",
    "force",
    "group",
    "include",
    "ktlint",
    "module",
    "prefer",
    "relocate",
    "replacedBy",
    "require",
    "requireCapability",
    "strictly",
    "substitute",
    "using",
    "withCapability",
    "withModule",
];

/// Whether `s` is the name of a configuration that Gradle, or a plugin that
/// many builds have, makes: one of a fixed list, or that of a source set or
/// a variant (`testImplementation`, `commonMainApi`).
fn is_configuration(s: &str) -> bool {
    const WHOLE: &[&str] = &[
        "annotationProcessor",
        "api",
        "classpath",
        "compile",
        "compileOnly",
        "compileOnlyApi",
        "coreLibraryDesugaring",
        "developmentOnly",
        "implementation",
        "kapt",
        "ksp",
        "provided",
        "providedCompile",
        "providedRuntime",
        "runtime",
        "runtimeOnly",
        "testAndDevelopmentOnly",
        "testCompile",
        "testRuntime",
    ];
    const ENDS: &[&str] = &[
        "AnnotationProcessor",
        "Api",
        "CompileOnly",
        "CompileOnlyApi",
        "Implementation",
        "RuntimeOnly",
    ];
    WHOLE.contains(&s)
        || (s.starts_with(|c: char| c.is_ascii_lowercase())
            && s != "gradleApi"
            && ENDS.iter().any(|e| s.ends_with(e)))
        || ["kapt", "ksp"].iter().any(|p| {
            s.strip_prefix(p)
                .is_some_and(|r| r.starts_with(char::is_uppercase))
        })
}

/// What the brackets around a token say of it.
#[derive(Debug, Clone, Copy, Default)]
struct Around {
    /// In a `dependencies` block.
    deps: bool,
    /// In one of [`DESCRIBES`].
    quiet: bool,
    /// In the closure of a declaration that was read.
    options: bool,
    /// In the head of an `if` or a loop.
    head: bool,
    /// In a `configurations` block, with no block between.
    configurations: bool,
    /// In a `versionCatalogs` block.
    catalogs: bool,
    /// In the value of an assignment, and in no closure of it.
    value: bool,
    /// Among the arguments of a call.
    argument: bool,
    /// In the closure of one of [`GIVES`].
    over: bool,
}

pub(super) struct View<'t> {
    pub(super) toks: &'t [Tok],
    m: &'t [usize],
    kotlin: bool,
}

impl<'t> View<'t> {
    pub(super) fn p(&self, k: usize, c: char) -> bool {
        self.toks.get(k).is_some_and(|t| t.is_p(c))
    }

    pub(super) fn id(&self, k: usize, s: &str) -> bool {
        self.toks.get(k).is_some_and(|t| t.is_id(s))
    }

    pub(super) fn back(&self, i: usize, n: usize) -> Option<&'t Tok> {
        i.checked_sub(n).and_then(|k| self.toks.get(k))
    }

    /// The bracket that matches the one at `k`.
    pub(super) fn pair(&self, k: usize) -> Option<usize> {
        self.m.get(k).copied().filter(|&c| c != NO_MATCH)
    }

    /// Whether the word at `i` is called with an argument: `x(...)`, and in
    /// Groovy `x y`.
    pub(super) fn called(&self, i: usize) -> bool {
        let (Some(t), Some(n)) = (self.toks.get(i), self.toks.get(i + 1)) else {
            return false;
        };
        if n.is_p('(') {
            return true;
        }
        if self.kotlin || n.line != t.line || (t.kind == Kind::Ident && is_keyword(&t.text)) {
            return false;
        }
        match n.kind {
            Kind::Str | Kind::Num => true,
            // `Type name = ...` declares a variable.
            Kind::Ident => {
                !["in", "as", "is", "instanceof", "to", "by", "else"]
                    .iter()
                    .any(|w| n.is_id(w))
                    && !(self.p(i + 2, '=') && !self.p(i + 3, '='))
            }
            // A `/string/`, and a line that goes on.
            Kind::Punct => n.is_p('/') || n.is_p('\\'),
        }
    }

    /// Whether the call at `i` has a closure that is written there as its
    /// last argument.
    fn has_closure(&self, i: usize) -> bool {
        if self.p(i + 1, '{') || (self.p(i + 1, '(') && self.p(i + 2, '{')) {
            return true;
        }
        self.p(i + 1, '(') && self.pair(i + 1).is_some_and(|c| self.p(c + 1, '{'))
    }

    /// What the call at `i` hangs on: the first word of `a.b(c).d`. `None`
    /// for a call by itself, and for a chain that is long.
    fn root(&self, i: usize) -> Option<&'t str> {
        let mut k = i;
        for _ in 0..16 {
            let dot = k.checked_sub(1).filter(|&d| self.p(d, '.'))?;
            let mut at = dot.checked_sub(1)?;
            if self.p(at, '?') || self.p(at, '!') {
                at = at.checked_sub(1)?;
            }
            if self.p(at, ')') || self.p(at, ']') {
                at = self.pair(at).filter(|&o| o < at)?.checked_sub(1)?;
            }
            let t = self.toks.get(at)?;
            if at == 0 || !self.p(at - 1, '.') {
                return Some(&t.text);
            }
            k = at;
        }
        None
    }

    /// Whether a statement begins at `i`, also after the variables of a
    /// closure and after `else`.
    pub(super) fn begins(&self, i: usize) -> bool {
        let arrow = i > 1 && self.p(i - 1, '>') && self.p(i - 2, '-');
        arrow || stmt_start(self.toks, i) || (i > 0 && self.id(i - 1, "else"))
    }

    /// Whether the word at `i` is the name of something that is defined
    /// there.
    pub(super) fn defined_here(&self, i: usize) -> bool {
        let Some(b) = self.back(i, 1) else {
            return false;
        };
        ["fun", "def", "val", "var", "class", "void", "task", "new"]
            .iter()
            .any(|w| b.is_id(w))
    }
}

pub(super) fn is_keyword(s: &str) -> bool {
    KEYWORDS.contains(&s)
}

/// The first line of the script that may add a dependency which has no row.
pub(in crate::jvm) fn first_unread(
    toks: &[Tok],
    m: &[usize],
    kotlin: bool,
    of: Of<'_>,
) -> Option<u32> {
    let v = View { toks, m, kotlin };
    let (claims, blocks) = match of {
        Of::Build { claims, .. } => (claims, false),
        _ => (&[][..], true),
    };
    if let Some(l) = broken(&v) {
        return Some(l);
    }
    let own = Own::of(&v);
    let place = places::first_unread(&v, &own, matches!(of, Of::Build { .. }));
    let code = unread_code(&v, &own, claims, blocks, of);
    place.into_iter().chain(code).min()
}

/// The other projects that what the script adds can be for.
pub(in crate::jvm) fn others(toks: &[Tok], m: &[usize], kotlin: bool, of: Of<'_>) -> Others {
    let Of::Build { claims, .. } = of else {
        return Others::default();
    };
    let v = View { toks, m, kotlin };
    let own = Own::of(&v);
    places::others(&v, claims, &own)
}

/// The first line with code that may add a dependency, wherever it is.
fn unread_code(
    v: &View<'_>,
    own: &Own<'_>,
    claims: &[(usize, usize)],
    blocks: bool,
    of: Of<'_>,
) -> Option<u32> {
    let toks = v.toks;
    let changing = match of {
        Of::Build {
            vars, convention, ..
        } => changing(v, vars, convention),
        _ => HashSet::new(),
    };
    let mut claim = claims.iter().copied().peekable();
    let mut end = 0usize;
    let mut open: Vec<Around> = Vec::new();
    let mut now = Around::default();
    // The line of the last `import` or `package` that starts one.
    let mut imports = 0u32;
    let mut after_import = false;
    let mut line = 0u32;
    for (i, t) in toks.iter().enumerate() {
        step(1);
        if t.line != line {
            line = t.line;
            after_import = false;
            if t.is_id("import") || t.is_id("package") {
                imports = line;
            }
        }
        // `import a.B; f()`.
        after_import |= t.is_p(';');
        let head = claim.next_if(|c| c.0 <= i).inspect(|c| end = c.1);
        let is_head = head.is_some_and(|c| c.0 == i);
        let claimed = i < end;
        if let (Some((a, b)), Of::Build { .. }) = (head, of) {
            let name = toks.get(a).map_or("", |t| t.text.as_str());
            let args = toks.get(a..b).unwrap_or(&[]);
            if own.functions.contains(name) || hangs_on(args, &changing) {
                return Some(line);
            }
        }
        if now.value && stmt_start(toks, i) {
            now.value = false;
        }
        if t.kind == Kind::Punct {
            if t.is_p('{') || t.is_p('(') || t.is_p('[') {
                // `x[0]("g:a:1")`, `(x)("g:a:1")`.
                let of_value = t.is_p('(')
                    && v.back(i, 1)
                        .is_some_and(|b| (b.is_p(')') || b.is_p(']')) && b.line == t.line);
                if of_value && now.deps && !now.quiet && !now.head && !claimed {
                    let head = i.checked_sub(1).and_then(|c| v.pair(c)).is_some_and(|o| {
                        ["if", "for", "while", "when", "switch"]
                            .iter()
                            .any(|w| o > 0 && v.id(o - 1, w))
                    });
                    if !head {
                        return Some(line);
                    }
                }
                open.push(now);
                now = around(v, i, now, end);
            } else if t.is_p('}') || t.is_p(')') || t.is_p(']') {
                now = open.pop().unwrap_or_default();
            } else if t.is_p('=') && assigns(v, i) {
                now.value = true;
            }
            if now.deps && !now.quiet && !claimed && !understood(v, i, now, own) {
                return Some(line);
            }
            continue;
        }
        if imports == line && !after_import || t.kind == Kind::Num {
            continue;
        }
        let text = t.text.as_str();
        let called = v.called(i);
        let member = v.back(i, 1).is_some_and(|b| b.is_p('.'));
        if t.kind == Kind::Ident {
            if handler(v, i, blocks) {
                return Some(line);
            }
            // The catalog of the build, with entries by code.
            if now.catalogs && called && ["library", "bundle", "alias"].contains(&text) {
                return Some(line);
            }
        } else if member && (text == "dependencies" || called) {
            // `project."dependencies"`, `h."$name"("g:a:1")`.
            return Some(line);
        } else if t.interp && runs_code(text) {
            return Some(line);
        }
        if is_head {
            continue;
        }
        let named = !t.interp || !text.contains('$');
        if named && !now.quiet && (is_configuration(text) || own.configurations.contains(text)) {
            // `::implementation`, `this.&implementation`.
            let refers = v
                .back(i, 1)
                .is_some_and(|b| b.is_p('&') || (b.is_p(':') && v.p(i.wrapping_sub(2), ':')));
            if t.kind == Kind::Ident && refers {
                return Some(line);
            }
            if called && !v.defined_here(i) && takes_notation(v, i, now.deps) {
                return Some(line);
            }
        }
        if called && adds_by_code(v, i, now.quiet || now.catalogs, member) {
            return Some(line);
        }
        let in_block = now.deps && !now.quiet;
        if in_block && (t.interp && calls_unknown(text, own) || (!claimed && bare(v, i, now))) {
            return Some(line);
        }
        if now.deps
            && !now.quiet
            && !claimed
            && (called || v.p(i + 1, '{'))
            && !harmless(v, i, now, own)
        {
            return Some(line);
        }
    }
    None
}

/// Whether a template of the string `s` calls something that may add a
/// dependency.
fn runs_code(s: &str) -> bool {
    s.split("${").skip(1).any(|t| {
        step(t.len());
        let t = t.split('}').next().unwrap_or(t);
        t.contains(['(', '{', '\'', '"'])
            && idents_of(t).any(|w| is_handler(w) || is_configuration(w))
    })
}

/// Whether `s` names a dependency handler or what makes a dependency.
pub(super) fn is_handler(s: &str) -> bool {
    [
        "dependencies",
        "getDependencies",
        "defaultDependencies",
        "withDependencies",
        "dependencyFactory",
        "getDependencyFactory",
        "dependencyCollector",
        "DependencyFactory",
        "detachedConfiguration",
    ]
    .contains(&s)
        || s.starts_with("DependencyHandler")
}

/// The first bracket or quote that has no match, in a script that has
/// dependencies.
fn broken(v: &View<'_>) -> Option<u32> {
    let has = v.toks.iter().any(|t| {
        step(1);
        t.kind == Kind::Ident && (t.text.contains("ependenc") || is_configuration(&t.text))
    });
    let bracket = |t: &Tok| ['(', ')', '[', ']', '{', '}'].iter().any(|&c| t.is_p(c));
    // A letter that is written `\u0061` outside of a string.
    let escape = |i: usize| {
        v.p(i, '\\')
            && v.toks
                .get(i + 1)
                .is_some_and(|n| n.kind == Kind::Ident && n.text.starts_with('u'))
    };
    let mut all = v.toks.iter().zip(v.m).enumerate();
    let odd =
        all.find(|(i, (t, m))| t.is_p(BROKEN) || (**m == NO_MATCH && bracket(t)) || escape(*i));
    odd.filter(|(i, _)| has || escape(*i))
        .map(|(_, (t, _))| t.line)
}

/// What is known inside the bracket at `i`.
fn around(v: &View<'_>, i: usize, out: Around, claim_end: usize) -> Around {
    let mut now = Around {
        value: out.value && !v.p(i, '{'),
        configurations: false,
        ..out
    };
    // The word before it, also before its arguments.
    let mut at = i.checked_sub(1);
    if v.p(i, '{')
        && let Some(o) = at.filter(|&k| v.p(k, ')')).and_then(|k| v.pair(k))
    {
        at = o.checked_sub(1);
    }
    let word = at
        .and_then(|k| v.toks.get(k))
        .filter(|t| t.kind == Kind::Ident)
        .map_or("", |t| t.text.as_str());
    if v.p(i, '(') {
        now.head = ["if", "for", "while", "when", "switch", "catch"].contains(&word);
        now.argument = true;
        return now;
    }
    if !v.p(i, '{') {
        return now;
    }
    now.head = false;
    now.argument = false;
    now.over = GIVES.contains(&word);
    if word == "dependencies" {
        return Around {
            deps: true,
            ..Around::default()
        };
    }
    now.configurations = word == "configurations";
    now.catalogs |= word == "versionCatalogs";
    if out.deps {
        // `implementation("x") { ... }`, `implementation 'x', { ... }`.
        let options = claim_end > 0 && (i == claim_end || (i == claim_end + 1 && v.p(i - 1, ',')));
        now.quiet |= DESCRIBES.contains(&word);
        now.options |= options;
    }
    now
}

/// Whether the `=` at `i` gives a value, and does not compare.
fn assigns(v: &View<'_>, i: usize) -> bool {
    !v.p(i + 1, '=')
        && !v
            .back(i, 1)
            .is_some_and(|b| ['=', '!', '<', '>'].iter().any(|&c| b.is_p(c)))
}

/// Whether the word at `i` is a dependency handler, or makes a dependency,
/// in a way that may add one. With `blocks`, `dependencies { ... }` is one of
/// them: the scanner reads that block in build scripts only.
fn handler(v: &View<'_>, i: usize, blocks: bool) -> bool {
    let Some(t) = v.toks.get(i) else { return false };
    let p = |k, c| v.p(k, c);
    let after = match t.text.as_str() {
        "dependencies" => i + 1,
        "getDependencies" if p(i + 1, '(') && p(i + 2, ')') => i + 3,
        "getDependencies"
        | "defaultDependencies"
        | "withDependencies"
        | "dependencyFactory"
        | "getDependencyFactory"
        | "dependencyCollector" => i + 1,
        s if s.starts_with("DependencyHandler") || s == "DependencyFactory" => return true,
        _ => return false,
    };
    if t.text == "dependencies" && p(after, '{') {
        return blocks;
    }
    let read = p(after, '.')
        && v.toks
            .get(after + 1)
            .is_some_and(|m| READS.contains(&m.text.as_str()));
    // `dependencies.add("x", sourceSets.main.output)`: files of the project
    // itself.
    let files = p(after, '.')
        && v.id(after + 1, "add")
        && p(after + 2, '(')
        && v.toks.get(after + 3).is_some_and(|c| c.kind == Kind::Str)
        && p(after + 4, ',')
        && v.id(after + 5, "sourceSets");
    !read && !files
}

/// Whether the call of a configuration at `i` takes a notation. In a
/// `dependencies` block it does; elsewhere some of the names are those of
/// other functions.
fn takes_notation(v: &View<'_>, i: usize, deps: bool) -> bool {
    // `explicitApi()`.
    if v.p(i + 1, '(') && v.p(i + 2, ')') {
        return false;
    }
    if deps {
        return true;
    }
    let member = v.back(i, 1).is_some_and(|b| b.is_p('.'));
    // `Pattern.compile(...)`.
    let of_class = member
        && v.back(i, 2)
            .is_some_and(|c| c.kind == Kind::Ident && c.text.starts_with(char::is_uppercase));
    let text = v.toks.get(i).map_or("", |t| t.text.as_str());
    if of_class {
        return false;
    }
    if !["classpath", "compile", "provided", "runtime"].contains(&text) {
        return true;
    }
    // `classpath(sourceSets.main.runtimeClasspath)` of a task.
    let arg = i + 1 + usize::from(v.p(i + 1, '('));
    v.toks
        .get(arg)
        .is_some_and(|a| a.text.contains(':') || a.text.contains('$') || a.is_id("it"))
}

/// Whether the word at `i` adds a dependency, or runs code, by a call that
/// the names of configurations do not show.
fn adds_by_code(v: &View<'_>, i: usize, quiet: bool, member: bool) -> bool {
    let Some(t) = v.toks.get(i) else { return false };
    let arg = i + 1 + usize::from(v.p(i + 1, '('));
    match t.text.as_str() {
        "detachedConfiguration" => !v.p(arg, ')'),
        "evaluate" => !member && !v.p(arg, ')'),
        "invokeMethod" | "mavenBom" => !v.p(arg, ')'),
        "property" | "getProperty" | "findProperty" | "getByName" => {
            let own = v.root(i).is_some_and(|r| r == "tasks");
            !own && v
                .toks
                .get(arg)
                .is_some_and(|a| a.kind == Kind::Str && a.text == "dependencies")
        }
        // `h.add(name, "g:a:1")`; `artifacts.add("archives", jar)` and
        // `extensions.add(...)` do not.
        "add" | "addProvider" => {
            let of = match member {
                true => v.back(i, 2).map_or("", |b| b.text.as_str()),
                false => "",
            };
            !["artifacts", "extensions", "args", "compilerArgs"].contains(&of) && two(v, i)
        }
        // A function of the build that takes a package.
        s => {
            t.kind == Kind::Ident
                && !quiet
                && !NAMES.contains(&s)
                && !HARMLESS.contains(&s)
                && !is_keyword(s)
                && v.toks
                    .get(arg)
                    .is_some_and(|a| a.kind == Kind::Str && is_package(&a.text))
                && !v.p(arg + 1, ':')
        }
    }
}

/// Whether the call at `i` has a second argument; the first one is short.
fn two(v: &View<'_>, i: usize) -> bool {
    let mut k = i + 1 + usize::from(v.p(i + 1, '('));
    for _ in 0..16 {
        step(1);
        match v.toks.get(k) {
            // Files of the project itself.
            Some(t) if t.is_p(',') => return !v.id(k + 1, "sourceSets") && !v.p(k + 1, ')'),
            Some(t) if t.is_p(')') || t.is_p('}') => return false,
            Some(_) => k = v.pair(k).filter(|&c| c > k).unwrap_or(k) + 1,
            None => return false,
        }
    }
    true
}

/// Whether `s` reads as `group:artifact` or `group:artifact:version`, with a
/// group of more than one word.
fn is_package(s: &str) -> bool {
    let mut parts = s.split(':');
    let word = |p: &str| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_alphanumeric() || "._-${}".contains(c))
    };
    let (Some(g), Some(a)) = (parts.next(), parts.next()) else {
        return false;
    };
    word(g)
        && g.contains('.')
        && g.starts_with(char::is_alphabetic)
        && word(a)
        && a.starts_with(|c: char| c.is_alphabetic() || c == '$')
        && parts.count() <= 2
}

/// Whether the sign at `i` of a `dependencies` block is one of an ordinary
/// expression. An operator, a reference to a function and an assignment to a
/// property of something else run code that is not known.
fn understood(v: &View<'_>, i: usize, now: Around, own: &Own<'_>) -> bool {
    let twice = |c| v.p(i, c) && v.p(i + 1, c);
    if twice('<') {
        return false;
    }
    let class = |k: usize| {
        v.back(k, 1)
            .is_some_and(|b| b.kind == Kind::Ident && b.text.starts_with(char::is_uppercase))
    };
    if twice(':') {
        return v.id(i + 2, "class") || class(i);
    }
    if v.p(i, '&') && i > 0 && v.p(i - 1, '.') {
        return class(i - 1);
    }
    if !v.p(i, '=') || !assigns(v, i) {
        return true;
    }
    let mut at = i;
    if ['+', '-', '*', '?'].iter().any(|&c| i > 0 && v.p(i - 1, c)) {
        at -= 1;
    }
    // `ext["x"] = `.
    if at > 0 && v.p(at - 1, ']') {
        let of = v.pair(at - 1).and_then(|o| v.back(o, 1));
        return of.is_some_and(|t| {
            t.is_id("ext") || t.is_id("extra") || own.variables.contains(&*t.text)
        });
    }
    // `def (a, b) = `.
    if at > 0 && v.p(at - 1, ')') {
        return v.pair(at - 1).is_some_and(|o| v.defined_here(o));
    }
    let Some(name) = v.back(at, 1) else {
        return false;
    };
    if at > 1 && v.p(at - 2, '.') {
        return ["ext", "extra"].iter().any(|w| v.id(at.wrapping_sub(3), w));
    }
    // `f(version = x)` names an argument.
    now.argument || now.options || now.head || own.variables.contains(name.text.as_str())
}

/// Whether a statement of a `dependencies` block is only the name at `i`: a
/// property, which can run code.
fn bare(v: &View<'_>, i: usize, now: Around) -> bool {
    let toks = v.toks;
    let Some(t) = toks.get(i) else { return false };
    if t.kind != Kind::Ident || is_keyword(&t.text) || !v.begins(i) {
        return false;
    }
    if ["break", "continue", "true", "false", "null"].contains(&t.text.as_str()) {
        return false;
    }
    let mut k = i;
    while v.p(k + 1, '.') && k < i + 16 && toks.get(k + 2).is_some_and(|n| n.kind == Kind::Ident) {
        step(1);
        k += 2;
    }
    let ends = toks
        .get(k + 1)
        .is_none_or(|n| n.is_p('}') || n.is_p(';') || (n.line > t.line && !n.is_p('.')));
    // The value of a closure: `map { it.name }`.
    ends && !(now.over && (k > i || t.is_id("it")))
}

/// Whether a template of the string `s` calls a function that is not known.
/// One of the script itself is looked at where it is written, so it only must
/// not get a package.
fn calls_unknown(s: &str, own: &Own<'_>) -> bool {
    s.split("${").skip(1).any(|t| {
        step(t.len());
        let t = t.split('}').next().unwrap_or(t);
        let package = t.contains(':');
        let mut parts = t.split('(').peekable();
        while let Some(p) = parts.next() {
            if parts.peek().is_none() {
                break;
            }
            let name = idents_of(p).last().unwrap_or("");
            let ends = p.trim_end().ends_with(name);
            let known = match own.functions.contains(name) {
                true => !package,
                false => HARMLESS.contains(&name),
            };
            if ends && !name.is_empty() && !known {
                return true;
            }
        }
        false
    })
}

/// Whether the call at `i` of a `dependencies` block is one that adds
/// nothing.
fn harmless(v: &View<'_>, i: usize, now: Around, own: &Own<'_>) -> bool {
    let Some(t) = v.toks.get(i) else { return true };
    if t.kind == Kind::Str {
        // `"$configuration" "g:a:1"`.
        return !v.called(i);
    }
    let s = t.text.as_str();
    if is_keyword(s) || v.defined_here(i) && !v.p(i + 1, '{') {
        // An object can be given the handler.
        return !(v.back(i, 1).is_some_and(|b| b.is_id("new")) && gives_handler(v, i));
    }
    // A function of the script can have any name.
    let bare = !v.back(i, 1).is_some_and(|b| b.is_p('.'));
    if bare && own.functions.contains(s) {
        return false;
    }
    // `exclude(dependency("x"))` of a fat jar.
    let filters = s == "dependency"
        && i > 1
        && v.p(i - 1, '(')
        && ["exclude", "include"].iter().any(|w| v.id(i - 2, w));
    if (now.options && OPTIONS.contains(&s)) || DESCRIBES.contains(&s) || s == "entry" || filters {
        return true;
    }
    let root = v.root(i);
    if HARMLESS.contains(&s) {
        // `Left.get(this)`.
        return (bare || !given_whole(v, i))
            && root.is_none_or(|r| {
                !r.starts_with(char::is_uppercase) || CLASSES.contains(&r) || r.contains(':')
            });
    }
    if OVER.contains(&s) && v.has_closure(i) {
        return true;
    }
    // `apply plugin: x` and `apply from: x` have rules of their own.
    if s == "apply" && (v.id(i + 1, "plugin") || v.id(i + 1, "from")) {
        return true;
    }
    if let Some(r) = root {
        // `ext.more(this)` calls a closure that is kept there.
        let kept = ["ext", "extra"].contains(&r);
        return ROOTS.contains(&r) && (!kept || ["get", "has", "set"].contains(&s));
    }
    false
}

/// Whether the call at `i` is given the project or its handler.
fn gives_handler(v: &View<'_>, i: usize) -> bool {
    let close = v.pair(i + 1).unwrap_or(i);
    let args = v
        .toks
        .get(i + 1..close.min(i + 34).max(i + 1))
        .unwrap_or(&[]);
    close > i + 33
        || args.windows(2).any(|w| {
            let given = ["this", "delegate", "owner", "project", "it"]
                .iter()
                .any(|h| w[1].is_id(h));
            step(1);
            given && !w[0].is_p('.')
        })
}

/// Whether the project or its handler is itself an argument of the call at
/// `i`, and not something that is read of it.
fn given_whole(v: &View<'_>, i: usize) -> bool {
    let open = i + 1;
    let close = v.pair(open).filter(|_| v.p(open, '('));
    let args = open..close.unwrap_or(open).min(open + 32);
    args.into_iter().any(|k| {
        step(1);
        let whole = |w: &&str| v.id(k + 1, w);
        ["delegate", "owner", "project", "this"].iter().any(whole)
            && (v.p(k, '(') || v.p(k, ','))
            && (v.p(k + 2, ')') || v.p(k + 2, ','))
    })
}

/// Names that the script itself gives.
pub(super) struct Own<'t> {
    /// Configurations: `configurations { x }`, `configurations.create("x")`,
    /// `val x by configurations.creating`.
    configurations: HashSet<&'t str>,
    /// Functions, and variables that hold a closure.
    pub(super) functions: HashSet<&'t str>,
    /// Variables: `def x =`, `val x`, `String x =`.
    pub(super) variables: HashSet<&'t str>,
}

impl<'t> Own<'t> {
    fn of(v: &View<'t>) -> Self {
        let mut own = Own {
            configurations: HashSet::new(),
            functions: HashSet::new(),
            variables: HashSet::new(),
        };
        let mut open: Vec<bool> = Vec::new();
        let mut inside = false;
        for (i, t) in v.toks.iter().enumerate() {
            step(1);
            if t.is_p('{') {
                open.push(inside);
                inside = i > 0 && v.id(i - 1, "configurations");
                // `x = { ... }`.
                let name = i.checked_sub(2).and_then(|k| v.toks.get(k));
                if i > 1 && v.p(i - 1, '=') && !v.p(i - 2, '=') {
                    own.functions.extend(name.map(|n| n.text.as_str()));
                }
                continue;
            }
            if t.is_p('}') {
                inside = open.pop().unwrap_or(false);
                continue;
            }
            if t.kind != Kind::Ident {
                continue;
            }
            let next = v.toks.get(i + 1);
            // `def x = `, `val x: T`, `String x = `.
            let typed = v.back(i, 1).is_some_and(|b| {
                b.kind == Kind::Ident
                    && b.line == t.line
                    && !["return", "else", "in"].iter().any(|w| b.is_id(w))
            });
            if typed && (v.p(i + 1, '=') || v.p(i + 1, ':') || v.p(i + 1, ';')) {
                own.variables.insert(&t.text);
            }
            if t.is_id("fun") || t.is_id("def") || t.is_id("void") {
                // The word before the parameters: `fun Project.name(`.
                let mut k = i + 1;
                while v.p(k + 1, '.') && k < i + 16 {
                    k += 2;
                }
                if v.p(k + 1, '(') {
                    own.functions.extend(v.toks.get(k).map(|n| n.text.as_str()));
                }
                continue;
            }
            let of = i > 1 && v.p(i - 1, '.') && v.id(i - 2, "configurations");
            let makes = [
                "create",
                "register",
                "maybeCreate",
                "dependencyScope",
                "resolvable",
            ];
            if (inside || of) && makes.contains(&t.text.as_str()) && v.p(i + 1, '(') {
                let name = v.toks.get(i + 2).filter(|n| n.kind == Kind::Str);
                own.configurations.extend(name.map(|n| n.text.as_str()));
            } else if t.is_id("by") && v.id(i + 1, "configurations") {
                own.configurations
                    .extend(v.back(i, 1).map(|n| n.text.as_str()));
            } else if inside && t.is_id("by") {
                own.configurations
                    .extend(v.back(i, 1).map(|n| n.text.as_str()));
            } else if inside
                && !v.kotlin
                && stmt_start(v.toks, i)
                && !["all", "configureEach", "each", "create", "register"]
                    .contains(&t.text.as_str())
                && next
                    .is_none_or(|n| n.line != t.line || n.is_p('{') || n.is_p('}') || n.is_p(';'))
            {
                own.configurations.insert(&t.text);
            }
        }
        own
    }
}

/// The names whose value a row must not be made with: a parameter, the
/// variable of a loop, and a variable that gets more than one value or one
/// that the scanner did not see.
fn changing<'t>(
    v: &View<'t>,
    vars: &'t HashMap<String, Val>,
    convention: bool,
) -> HashSet<&'t str> {
    let mut out: HashSet<&str> = HashSet::from(["it"]);
    if convention {
        out.extend(vars.keys().filter_map(|k| k.split('.').next()));
    }
    // By name: the one literal that it is given.
    let mut given: HashMap<&str, Option<&str>> = HashMap::new();
    for (i, t) in v.toks.iter().enumerate() {
        step(1);
        if t.is_p('{') {
            // `{ a, b -> ...`. The next bracket ends the look.
            let part = |t: &&Tok| {
                t.kind == Kind::Ident || [',', ':', '.', '?', '(', ')'].iter().any(|&c| t.is_p(c))
            };
            let names = v.toks.get(i + 1..).unwrap_or(&[]).iter().take_while(part);
            let n = names.clone().count();
            step(n);
            if v.p(i + 1 + n, '-') && v.p(i + 2 + n, '>') {
                out.extend(names.filter(|t| t.kind == Kind::Ident).map(|t| &*t.text));
            }
            continue;
        }
        // `for (x in ...)`, `def f(x)`, `def (x, y) = ...`, `T f(x) {`.
        let params = t.is_p('(')
            && v.back(i, 1).is_some_and(|b| {
                ["for", "def", "val", "var", "catch"]
                    .iter()
                    .any(|w| b.is_id(w))
                    || (b.kind == Kind::Ident
                        && v.back(i, 2).is_some_and(|b| b.kind == Kind::Ident)
                        && v.pair(i)
                            .is_some_and(|c| v.p(c + 1, '{') || v.p(c + 1, '=')))
            });
        if params {
            let names = v.toks.get(i + 1..).unwrap_or(&[]).iter();
            let mut deep = 0usize;
            let within = |t: &&Tok| {
                deep += usize::from(t.is_p('('));
                deep < 3 && !t.is_p(')') && !t.is_p('{') && !t.is_id("in")
            };
            for n in names.take_while(within) {
                step(1);
                if n.kind == Kind::Ident {
                    out.insert(&n.text);
                }
            }
            continue;
        }
        if !(t.is_p('=') && assigns(v, i)) {
            continue;
        }
        // `x = `, `ext.x = `, `ext["x"] = `, `x += `, `x.y = `.
        let mut at = i.checked_sub(1);
        let adds = at.is_some_and(|k| ['+', '-', '*'].iter().any(|&c| v.p(k, c)));
        if adds {
            at = i.checked_sub(2);
        }
        let index = at.filter(|&k| v.p(k, ']')).and_then(|k| v.pair(k));
        if index.is_some() {
            at = at.and_then(|k| k.checked_sub(1));
        }
        let Some(name) = at.and_then(|k| v.toks.get(k)) else {
            continue;
        };
        let of = match index {
            Some(o) => o.checked_sub(1),
            None => at
                .filter(|&k| k > 1 && v.p(k - 1, '.'))
                .and_then(|k| k.checked_sub(2)),
        };
        let of = of
            .and_then(|k| v.toks.get(k))
            .map(|t| t.text.as_str())
            .filter(|s| !["ext", "extra", "project", "rootProject", "this"].contains(s));
        out.extend(of);
        let value = v.toks.get(i + 1).filter(|x| {
            x.kind == Kind::Str
                && v.toks
                    .get(i + 2)
                    .is_none_or(|n| n.line > x.line || n.is_p(';') || n.is_p('}'))
        });
        let value = value.map(|x| x.text.as_str());
        let seen = given.insert(&name.text, value);
        let other = seen.is_some_and(|s| s.is_none() || s != value);
        if adds || other || of.is_some() || !vars.contains_key(&name.text) {
            out.insert(&name.text);
        }
    }
    out
}

/// Whether the package that the declaration `args` names hangs on one of
/// `names`.
fn hangs_on(args: &[Tok], names: &HashSet<&str>) -> bool {
    let of = |k: usize| -> Option<&str> {
        let sep = args.get(k.checked_sub(1)?)?;
        (sep.is_p(':') || sep.is_p('='))
            .then(|| args.get(k.checked_sub(2)?).map(|t| t.text.as_str()))?
    };
    args.iter().enumerate().any(|(k, t)| {
        step(1);
        match t.kind {
            // `group: g, name: n`.
            Kind::Ident => {
                matches!(of(k), Some("group" | "name")) && names.contains(t.text.as_str())
            }
            Kind::Str if t.interp && t.text.contains('$') && of(k) != Some("version") => {
                let parts = split_notation(&t.text);
                parts
                    .iter()
                    .take(2)
                    .any(|p| templates(p).any(|e| idents_of(e).any(|w| names.contains(w))))
            }
            _ => false,
        }
    })
}

/// The expressions of the templates in `s`: `a` of `$a`, `a.b` of `${a.b}`.
fn templates(s: &str) -> impl Iterator<Item = &str> {
    s.split('$')
        .skip(1)
        .map(|part| match part.strip_prefix('{') {
            Some(p) => p.split_once('}').map_or(p, |(e, _)| e),
            None => part
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                .unwrap_or(""),
        })
}
