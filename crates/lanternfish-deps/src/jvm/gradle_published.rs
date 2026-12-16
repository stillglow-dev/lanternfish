//! Gradle published form (design `docs/design/agent-tools.md` §5.1): which
//! source-declared dependencies of a `java-library` / `java` project the
//! `maven-publish` publication of its `java` component keeps, and in which
//! scope. Static only: a build script is tokenized, never evaluated.
//!
//! What the Gradle documentation states (Java Library plugin, Maven
//! Publish, Gradle Module Metadata): `apiElements` holds `api` +
//! `compileOnlyApi`, `runtimeElements` holds `implementation` +
//! `runtimeOnly`; the POM puts `api` in `compile` scope and
//! `implementation` in `runtime` scope; `compileOnly` is in neither. How
//! `compileOnlyApi` maps to the POM is not documented, so it stays
//! `unchecked`.
//!
//! **Keep `confirmed` narrow.** A row gets a rule-based verdict only when
//! the whole publishing configuration of its project is in its own build
//! script and is one this module models ([`shape`] + the caller's plugin
//! check): no convention or script plugin, no cross-project block that does
//! more than set repositories or coordinates, only known plugins, a literal
//! `from(components["java"])` publication, no feature variants, no
//! publication rewriting (`withXml`, `afterEvaluate`, `extendsFrom`,
//! component variant edits). Everything else is `unchecked` with the
//! failing reason. Every input is a file of the row's own snapshot, so no
//! verdict has a basis (`Published::basis` is for other snapshots only).

use crate::model::{Published, PublishedHow, published_why as why};

use super::gradle::{Kind, NO_MATCH, Tok, lex, matching};

/// Plugins whose application does not change what the `java` component
/// publishes: core JVM, publishing, signing, IDE and code-quality plugins,
/// and the Kotlin JVM plugin (which applies `java`).
const KNOWN_PLUGINS: &[&str] = &[
    "java",
    "java-library",
    "java-base",
    "groovy",
    "base",
    "maven-publish",
    "signing",
    "idea",
    "eclipse",
    "jacoco",
    "checkstyle",
    "pmd",
    "codenarc",
    "jvm-test-suite",
    "kotlin",
    "org.jetbrains.kotlin.jvm",
];

/// Identifiers a cross-project block (`allprojects {}`, `subprojects {}`,
/// `configure(...) {}`, `project(":x") {}`) may use and still not touch
/// dependencies or publications: repositories and coordinates.
const HARMLESS_CROSS: &[&str] = &[
    "repositories",
    "mavenCentral",
    "mavenLocal",
    "google",
    "gradlePluginPortal",
    "jcenter",
    "maven",
    "url",
    "uri",
    "setUrl",
    "content",
    "includeGroup",
    "includeGroupByRegex",
    "includeModule",
    "excludeGroup",
    "credentials",
    "username",
    "password",
    "group",
    "version",
    "description",
    "project",
    "rootProject",
    "findProperty",
    "property",
    "System",
    "getenv",
    "it",
];

/// Constructs that rewrite or re-shape what is published, or defer
/// configuration: any one makes the project `unchecked`.
const REWRITES: &[&str] = &[
    "withXml",
    "afterEvaluate",
    "beforeEvaluate",
    "extendsFrom",
    "setExtendsFrom",
    "softwareComponentFactory",
    "pluginManager",
    // Build-lifecycle hooks (settings or project scripts) that configure
    // projects later.
    "beforeProject",
    "afterProject",
    "projectsLoaded",
    "projectsEvaluated",
];

/// Feature-variant constructs (`unmodelled_variant`).
const VARIANTS: &[&str] = &[
    "registerFeature",
    "withVariantsFromConfiguration",
    "addVariantsFromConfiguration",
    "usingSourceSet",
];

/// Blocks whose body runs conditionally or repeatedly: a declaration inside
/// one is not known to be in the published artifact.
const CONDITIONAL_BLOCKS: &[&str] = &[
    "if",
    "else",
    "when",
    "for",
    "while",
    "forEach",
    "each",
    "forEachIndexed",
    "withPlugin",
    "withId",
    "try",
    "catch",
];

/// The publishing-relevant shape of one build script.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Shape {
    /// A `from(components["java"])` / `from components.java` publication.
    pub(crate) from_java: bool,
    /// A `from(...)` of any other component, or a component not named by a
    /// literal (`shadow` if the shadow component).
    pub(crate) from_other: Option<String>,
    /// A cross-project block that does more than repositories/coordinates,
    /// or a cross-project call form whose body is not read.
    pub(crate) cross_project: bool,
    /// A publication-rewriting or deferred-configuration construct.
    pub(crate) rewrites: bool,
    /// A feature-variant construct.
    pub(crate) variants: bool,
    /// A plugin applied in a form whose id is not a literal
    /// (`apply<P>()`, `apply plugin: P`, `plugins.apply(...)`).
    pub(crate) opaque_plugin: bool,
    /// Inclusive line ranges of conditional or looping blocks.
    pub(crate) conditional_lines: Vec<(u32, u32)>,
}

impl Shape {
    /// Whether `line` is inside a conditional or looping block.
    pub(crate) fn conditional(&self, line: u32) -> bool {
        self.conditional_lines
            .iter()
            .any(|(a, b)| *a <= line && line <= *b)
    }
}

fn close_of(m: &[usize], i: usize) -> Option<usize> {
    m.get(i).copied().filter(|c| *c != NO_MATCH && *c > i)
}

/// The publishing-relevant shape of `src`.
pub(crate) fn shape(src: &str, kotlin: bool, max_nesting: usize) -> Shape {
    let toks = lex(src, kotlin, max_nesting);
    let m = matching(&toks);
    let mut s = Shape::default();
    let tok = |i: usize| toks.get(i);
    let line_of = |i: usize| tok(i).map_or(0, |t| t.line);
    for (i, t) in toks.iter().enumerate() {
        if t.kind != Kind::Ident {
            continue;
        }
        let name = t.text.as_str();
        let after_dot = i > 0 && tok(i - 1).is_some_and(|p| p.is_p('.'));
        if REWRITES.contains(&name) {
            s.rewrites = true;
        }
        if VARIANTS.contains(&name) {
            s.variants = true;
        }
        // The body `{ ... }` of a block starting at `i`: right after the
        // name, or after one parenthesized argument list.
        let body = || -> Option<(usize, usize)> {
            let mut k = i + 1;
            if tok(k).is_some_and(|x| x.is_p('(')) {
                k = close_of(&m, k)? + 1;
            }
            if tok(k).is_some_and(|x| x.is_p('{')) {
                return Some((k, close_of(&m, k)?));
            }
            None
        };
        if CONDITIONAL_BLOCKS.contains(&name) {
            if let Some((a, b)) = body() {
                s.conditional_lines.push((line_of(a), line_of(b)));
            }
        }
        // Cross-project configuration.
        let cross = match name {
            "allprojects" | "subprojects" => true,
            "configure" => tok(i + 1).is_some_and(|x| x.is_p('(')),
            "project" => {
                !after_dot
                    && tok(i + 1).is_some_and(|x| x.is_p('('))
                    && close_of(&m, i + 1)
                        .and_then(|c| tok(c + 1))
                        .is_some_and(|x| x.is_p('{'))
            }
            _ => false,
        };
        if cross {
            match body() {
                Some((a, b)) => {
                    let harmful = toks.get(a + 1..b).unwrap_or(&[]).iter().any(|x| {
                        x.kind == Kind::Ident && !HARMLESS_CROSS.contains(&x.text.as_str())
                    });
                    // `configure(...)` / `project(...)` arguments are
                    // read only for their target; the body decides.
                    if harmful {
                        s.cross_project = true;
                    }
                }
                None => s.cross_project = true,
            }
        }
        // Plugins applied by something other than a literal id.
        if name == "apply" && !after_dot {
            match tok(i + 1) {
                Some(x) if x.is_p('<') => s.opaque_plugin = true,
                Some(x) if x.is_p('(') => {
                    // `apply(plugin = X)` with X not a string.
                    if let Some(c) = close_of(&m, i + 1) {
                        let inner = toks.get(i + 2..c).unwrap_or(&[]);
                        if plugin_arg_opaque(inner) {
                            s.opaque_plugin = true;
                        }
                    }
                }
                Some(x) if x.kind == Kind::Ident => {
                    // Groovy `apply plugin: X` up to the end of the line.
                    let l = t.line;
                    let inner: Vec<Tok> = toks
                        .get(i + 1..)
                        .unwrap_or(&[])
                        .iter()
                        .take_while(|y| y.line == l)
                        .cloned()
                        .collect();
                    if plugin_arg_opaque(&inner) {
                        s.opaque_plugin = true;
                    }
                }
                _ => {}
            }
        }
        if name == "plugins"
            && tok(i + 1).is_some_and(|x| x.is_p('.'))
            && tok(i + 2).is_some_and(|x| x.is_id("apply"))
        {
            s.opaque_plugin = true;
        }
        // `from(components...)` publications.
        if name == "from" && !after_dot {
            let (lo, hi) = match tok(i + 1) {
                Some(x) if x.is_p('(') => match close_of(&m, i + 1) {
                    Some(c) => (i + 2, c),
                    None => continue,
                },
                Some(x) if x.is_id("components") => {
                    let l = t.line;
                    let n = toks
                        .get(i + 1..)
                        .unwrap_or(&[])
                        .iter()
                        .take_while(|y| y.line == l)
                        .count();
                    (i + 1, i + 1 + n)
                }
                _ => continue,
            };
            let inner = toks.get(lo..hi).unwrap_or(&[]);
            if !inner.first().is_some_and(|x| x.is_id("components")) {
                continue; // a task's `from(...)`, not a publication
            }
            match component_name(inner) {
                Some(c) if c == "java" => s.from_java = true,
                Some(c) => s.from_other = Some(c),
                None => s.from_other = Some("<computed>".into()),
            }
        }
    }
    s
}

/// `plugin: X` / `plugin = X` with X not a string literal.
fn plugin_arg_opaque(inner: &[Tok]) -> bool {
    let mut k = 0;
    while k < inner.len() {
        if inner.get(k).is_some_and(|x| x.is_id("plugin"))
            && inner.get(k + 1).is_some_and(|x| x.is_p(':') || x.is_p('='))
        {
            return !inner.get(k + 2).is_some_and(|x| x.kind == Kind::Str);
        }
        k += 1;
    }
    false
}

/// The component a `components...` expression names: `components["x"]`,
/// `components.x`, `components.getByName("x")`, `components.named("x")`.
fn component_name(inner: &[Tok]) -> Option<String> {
    match inner {
        [_, o, s, c] if o.is_p('[') && c.is_p(']') && s.kind == Kind::Str => Some(s.text.clone()),
        [_, d, n] if d.is_p('.') && n.kind == Kind::Ident => Some(n.text.clone()),
        [_, d, f, o, s, c, rest @ ..]
            if d.is_p('.')
                && (f.is_id("getByName") || f.is_id("named"))
                && o.is_p('(')
                && s.kind == Kind::Str
                && c.is_p(')')
                && (rest.is_empty()
                    || matches!(rest, [d2, g, o2, c2]
                        if d2.is_p('.') && g.is_id("get") && o2.is_p('(') && c2.is_p(')'))) =>
        {
            Some(s.text.clone())
        }
        _ => None,
    }
}

/// Which `java` plugin flavour the project applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JavaKind {
    /// `java-library`: `api` and `compileOnlyApi` exist.
    Library,
    /// `java` (or a plugin that applies it) without `java-library`.
    Java,
}

/// The project-level precondition (§5.1): `Ok` with the plugin flavour
/// when every rule-based verdict may be given, else the `unchecked` reason
/// for all its rows. `None`: no rule applies (no `maven-publish` and no
/// other publishing plugin): the rows keep `not_computed`.
pub(crate) fn precondition(
    ids: &[String],
    conventions: bool,
    script_plugin: bool,
    root_cross: bool,
    own: &Shape,
) -> Option<Result<JavaKind, &'static str>> {
    let has = |id: &str| ids.iter().any(|x| x == id);
    let any = |f: &dyn Fn(&str) -> bool| ids.iter().any(|x| f(x));
    if conventions || script_plugin || root_cross || own.cross_project {
        return Some(Err(why::CONVENTION_PLUGIN));
    }
    if any(&|x| {
        x.starts_with("org.jetbrains.kotlin.multiplatform")
            || x == "kotlin-multiplatform"
            || x.starts_with("com.android.")
            || x == "java-test-fixtures"
    }) || own.variants
    {
        return Some(Err(why::UNMODELLED_VARIANT));
    }
    if any(&|x| x.contains("shadow")) || own.from_other.as_deref() == Some("shadow") {
        return Some(Err(why::GRADLE_SHADOW_COMPONENT));
    }
    let publishes = has("maven-publish") || any(&|x| x.contains("publish"));
    if !publishes {
        return None;
    }
    if own.opaque_plugin
        || own.rewrites
        || !ids.iter().all(|x| KNOWN_PLUGINS.contains(&x.as_str()))
        || !has("maven-publish")
        || !own.from_java
        || own.from_other.is_some()
    {
        return Some(Err(why::COMPUTED_CONFIG));
    }
    if has("java-library") {
        Some(Ok(JavaKind::Library))
    } else if has("java") || has("groovy") || has("kotlin") || has("org.jetbrains.kotlin.jvm") {
        Some(Ok(JavaKind::Java))
    } else {
        Some(Err(why::COMPUTED_CONFIG))
    }
}

/// The verdict of one declared row in configuration `config` at `line`,
/// given its project's precondition. `None`: no rule (source-set-prefixed
/// or custom configurations, platform rows): left to
/// [`crate::published::annotate`] (`not_computed`).
pub(crate) fn row_verdict(
    pre: &Result<JavaKind, &'static str>,
    own: &Shape,
    config: &str,
    line: u32,
) -> Option<Published> {
    let kind = match pre {
        Ok(k) => *k,
        Err(w) => return Some(Published::unchecked(w, Vec::new())),
    };
    if own.conditional(line) {
        return Some(Published::unchecked(why::COMPUTED_CONFIG, Vec::new()));
    }
    let library = kind == JavaKind::Library;
    Some(match config {
        "api" if library => Published::confirmed(Vec::new()),
        "implementation" => Published::differs(
            PublishedHow::Rescoped,
            why::GRADLE_IMPLEMENTATION_RUNTIME,
            Vec::new(),
        ),
        "runtimeOnly" => Published::confirmed(Vec::new()),
        "compileOnly" => {
            Published::differs(PublishedHow::Dropped, why::GRADLE_COMPILE_ONLY, Vec::new())
        }
        "compileOnlyApi" if library => {
            Published::unchecked(why::CONSUMER_TOOL_DEPENDENT, Vec::new())
        }
        // `api` / `compileOnlyApi` without `java-library` do not exist.
        "api" | "compileOnlyApi" => Published::unchecked(why::COMPUTED_CONFIG, Vec::new()),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PublishedForm;

    fn sh(src: &str) -> Shape {
        shape(src, src.contains("(\""), 64)
    }

    #[test]
    fn publication_components() {
        assert!(sh("publishing { publications { create<MavenPublication>(\"m\") { from(components[\"java\"]) } } }").from_java);
        assert!(sh("publishing {\n publications {\n  maven(MavenPublication) {\n   from components.java\n  }\n }\n}\n").from_java);
        let s = sh(
            "publishing { publications { create<MavenPublication>(\"m\") { from(components[\"shadow\"]) } } }",
        );
        assert_eq!(
            (s.from_java, s.from_other.as_deref()),
            (false, Some("shadow"))
        );
        let s = sh(
            "val c = \"java\"\npublishing { publications { create<MavenPublication>(\"m\") { from(components[c]) } } }",
        );
        assert_eq!(s.from_other.as_deref(), Some("<computed>"));
        // A task's `from(...)` is not a publication.
        let s = sh("tasks.jar { from(sourceSets.main.get().output) }");
        assert_eq!(s, Shape::default());
    }

    #[test]
    fn cross_project_blocks() {
        assert!(
            !sh("allprojects {\n repositories { mavenCentral() }\n group = \"org.ex\"\n}\n")
                .cross_project
        );
        assert!(sh("subprojects {\n apply(plugin = \"java-library\")\n}\n").cross_project);
        assert!(sh("subprojects.forEach { it.group = \"x\" }\n").cross_project);
        assert!(
            sh("project(\":a\") {\n dependencies { implementation(\"x:y:1\") }\n}\n").cross_project
        );
        // `project(":a")` as a dependency notation is not a block.
        assert!(!sh("dependencies { api(project(\":a\")) }\n").cross_project);
    }

    #[test]
    fn rewrites_variants_conditionals_and_opaque_plugins() {
        assert!(sh("publishing { publications { create<MavenPublication>(\"m\") { pom { withXml { } } } } }").rewrites);
        assert!(
            sh("java { registerFeature(\"x\") { usingSourceSet(sourceSets[\"main\"]) } }").variants
        );
        assert!(sh("apply<MyPlugin>()\n").opaque_plugin);
        assert!(sh("apply plugin: MyPlugin\n").opaque_plugin);
        assert!(!sh("apply plugin: 'java-library'\n").opaque_plugin);
        let s = sh("dependencies {\n  api(\"a:b:1\")\n  if (x) {\n    api(\"c:d:1\")\n  }\n}\n");
        assert!(!s.conditional(2));
        assert!(s.conditional(4));
    }

    #[test]
    fn row_rules() {
        let lib = Ok(JavaKind::Library);
        let java = Ok(JavaKind::Java);
        let own = Shape::default();
        let v = |pre: &Result<JavaKind, &'static str>, c: &str| {
            row_verdict(pre, &own, c, 1).map(|p| (p.form, p.how, p.why))
        };
        assert_eq!(v(&lib, "api"), Some((PublishedForm::Confirmed, None, None)));
        assert_eq!(
            v(&lib, "implementation"),
            Some((
                PublishedForm::Differs,
                Some(PublishedHow::Rescoped),
                Some(why::GRADLE_IMPLEMENTATION_RUNTIME.into())
            ))
        );
        assert_eq!(
            v(&lib, "runtimeOnly"),
            Some((PublishedForm::Confirmed, None, None))
        );
        assert_eq!(
            v(&lib, "compileOnly"),
            Some((
                PublishedForm::Differs,
                Some(PublishedHow::Dropped),
                Some(why::GRADLE_COMPILE_ONLY.into())
            ))
        );
        assert_eq!(
            v(&lib, "compileOnlyApi").map(|x| x.2),
            Some(Some(why::CONSUMER_TOOL_DEPENDENT.into()))
        );
        // Near-misses: `api` without java-library, source-set prefixed.
        assert_eq!(
            v(&java, "api").map(|x| x.2),
            Some(Some(why::COMPUTED_CONFIG.into()))
        );
        assert_eq!(v(&lib, "fooImplementation"), None);
        assert_eq!(v(&lib, "testImplementation"), None);
        let failed: Result<JavaKind, &'static str> = Err(why::CONVENTION_PLUGIN);
        assert_eq!(
            v(&failed, "api").map(|x| (x.0, x.2)),
            Some((
                PublishedForm::Unchecked,
                Some(why::CONVENTION_PLUGIN.into())
            ))
        );
    }

    #[test]
    fn precondition_rules() {
        let ids = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let pubd = Shape {
            from_java: true,
            ..Shape::default()
        };
        let ok = ids(&["java-library", "maven-publish"]);
        assert_eq!(
            precondition(&ok, false, false, false, &pubd),
            Some(Ok(JavaKind::Library))
        );
        assert_eq!(
            precondition(&ok, true, false, false, &pubd),
            Some(Err(why::CONVENTION_PLUGIN))
        );
        assert_eq!(
            precondition(&ok, false, false, true, &pubd),
            Some(Err(why::CONVENTION_PLUGIN))
        );
        assert_eq!(
            precondition(
                &ids(&["java-library", "maven-publish", "org.example.custom"]),
                false,
                false,
                false,
                &pubd
            ),
            Some(Err(why::COMPUTED_CONFIG))
        );
        assert_eq!(
            precondition(&ok, false, false, false, &Shape::default()),
            Some(Err(why::COMPUTED_CONFIG))
        );
        assert_eq!(
            precondition(
                &ids(&[
                    "java-library",
                    "maven-publish",
                    "com.github.johnrengelman.shadow"
                ]),
                false,
                false,
                false,
                &pubd
            ),
            Some(Err(why::GRADLE_SHADOW_COMPONENT))
        );
        assert_eq!(
            precondition(
                &ids(&["org.jetbrains.kotlin.multiplatform", "maven-publish"]),
                false,
                false,
                false,
                &pubd
            ),
            Some(Err(why::UNMODELLED_VARIANT))
        );
        // No publishing plugin: no rule.
        assert_eq!(
            precondition(&ids(&["java-library"]), false, false, false, &pubd),
            None
        );
        assert_eq!(
            precondition(
                &ids(&["org.jetbrains.kotlin.jvm", "maven-publish"]),
                false,
                false,
                false,
                &pubd
            ),
            Some(Ok(JavaKind::Java))
        );
    }
}
