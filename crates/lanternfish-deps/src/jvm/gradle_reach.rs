//! What a Gradle script can add that its rows do not show.
//!
//! The scanner in [`super::gradle`] reads `dependencies { ... }` blocks and
//! plugins. A script can add a dependency in other ways: it applies another
//! script, calls `dependencies.add(...)`, calls a helper of its own or of
//! the build logic, or applies a plugin written as a class. None of these is
//! evaluated. The rule here is general instead: a use of the dependency
//! handler that the scanner does not read counts as one that may add a
//! dependency, and so does a script that is applied and cannot be looked
//! at. [`super::gradle::extract`] then notes the build script that has it.

use super::gradle::{Kind, NO_MATCH, Tok, lex, matching, split_commas};

/// Where an applied script is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Target {
    /// A path below the folder of the script or of the build.
    Near(String),
    /// A path below the root of the build.
    Root(String),
    /// A path in a variable, a URL, or anything else.
    Unknown,
}

/// What one script can add beside its rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Reach {
    /// The first line of code that may add a dependency.
    pub(super) adds: Option<u32>,
    /// `apply from:`, with the line.
    pub(super) applies: Vec<(u32, Target)>,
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
    "create",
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
    "size",
    "stream",
    "testFixtures",
    "toList",
    "toSet",
    "toString",
    "variantOf",
    "withType",
];

/// Whether the token at `i` is on an `import` or `package` line.
fn imported(toks: &[Tok], i: usize) -> bool {
    let Some(t) = toks.get(i) else { return false };
    let first = toks
        .get(..i)
        .unwrap_or(&[])
        .iter()
        .rev()
        .take_while(|p| p.line == t.line)
        .last()
        .unwrap_or(t);
    first.is_id("import") || first.is_id("package")
}

/// The first line that uses a dependency handler in a way that may add a
/// dependency. With `blocks`, `dependencies { ... }` is one of them: the
/// scanner reads that block in build scripts only.
fn adds(toks: &[Tok], blocks: bool) -> Option<u32> {
    let p = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    let found = toks.iter().enumerate().find(|(i, t)| {
        if t.kind != Kind::Ident {
            return false;
        }
        let after = match t.text.as_str() {
            "dependencies" => i + 1,
            "getDependencies" if p(i + 1, '(') && p(i + 2, ')') => i + 3,
            "getDependencies" | "defaultDependencies" | "withDependencies" => i + 1,
            s if s.starts_with("DependencyHandler") => return !imported(toks, *i),
            _ => return false,
        };
        if imported(toks, *i) {
            return false;
        }
        if t.text == "dependencies" && p(after, '{') {
            return blocks;
        }
        !(p(after, '.')
            && toks
                .get(after + 1)
                .is_some_and(|m| READS.contains(&m.text.as_str())))
    });
    found.map(|(_, t)| t.line)
}

/// The script an `apply from:` names, from the expression after `from`.
fn target(expr: &[Tok]) -> Target {
    let (text, root) = match expr {
        [s] if s.kind == Kind::Str => (&s.text, false),
        [chain @ .., open, s, close]
            if s.kind == Kind::Str && open.is_p('(') && close.is_p(')') =>
        {
            let names: Vec<&str> = chain
                .iter()
                .filter(|t| !t.is_p('.'))
                .map(|t| t.text.as_str())
                .collect();
            match names.as_slice() {
                ["file" | "uri"] | ["project", "file" | "uri"] => (&s.text, false),
                ["rootProject", "file" | "uri"] | ["project", "rootProject", "file" | "uri"] => {
                    (&s.text, true)
                }
                _ => return Target::Unknown,
            }
        }
        _ => return Target::Unknown,
    };
    let strip = |names: &[&str]| -> Option<String> {
        names.iter().find_map(|n| {
            let rest = text
                .strip_prefix(&format!("${{{n}}}"))
                .or_else(|| text.strip_prefix(&format!("${n}")))?;
            rest.strip_prefix('/').map(str::to_string)
        })
    };
    let (path, root) = if let Some(p) = strip(&[
        "rootDir",
        "project.rootDir",
        "rootProject.projectDir",
        "rootProject.rootDir",
        "project.rootProject.projectDir",
    ]) {
        (p, true)
    } else if let Some(p) = strip(&["projectDir", "project.projectDir"]) {
        (p, false)
    } else {
        (text.clone(), root)
    };
    if path.contains(['$', ':']) || path.starts_with('/') {
        Target::Unknown
    } else if root {
        Target::Root(path)
    } else {
        Target::Near(path)
    }
}

/// Most tokens looked at in the arguments of one `apply`.
const MAX_ARGS: usize = 512;

/// Every `apply from: x`, `apply(from = x)`, `apply(mapOf("from" to x))` and
/// `apply { from(x) }`.
fn applies(toks: &[Tok], m: &[usize]) -> Vec<(u32, Target)> {
    let mut out = Vec::new();
    for (i, t) in toks.iter().enumerate().filter(|(_, t)| t.is_id("apply")) {
        let Some(next) = toks.get(i + 1) else { break };
        let close = |k: usize| m.get(k).copied().filter(|&c| c != NO_MATCH && c > k);
        let args = if next.is_p('(') || next.is_p('{') {
            // `spec.apply { from(...) }` is Kotlin's own `apply`.
            let of = i.checked_sub(2).and_then(|k| toks.get(k));
            let scoped = i > 0
                && toks.get(i - 1).is_some_and(|p| p.is_p('.'))
                && !of.is_some_and(|o| {
                    o.is_id("project") || o.is_id("rootProject") || o.is_id("it") || o.is_id("this")
                });
            if next.is_p('{') && scoped {
                continue;
            }
            close(i + 1).and_then(|c| toks.get(i + 2..c))
        } else if next.line == t.line && next.kind != Kind::Punct {
            Some(super::gradle::command(toks, m, i + 1))
        } else {
            None
        };
        let args = args.unwrap_or(&[]);
        let long = args.len() > MAX_ARGS;
        let args = args.get(..args.len().min(MAX_ARGS)).unwrap_or(&[]);
        let Some(f) = args
            .iter()
            .position(|a| a.text == "from" && a.kind != Kind::Punct)
        else {
            // Too long to look at in full: it can hold one.
            if long {
                out.push((t.line, Target::Unknown));
            }
            continue;
        };
        let rest = args.get(f + 1..).unwrap_or(&[]);
        let expr = match rest {
            [sep, x @ ..] if sep.is_p(':') || sep.is_p('=') || sep.is_id("to") => {
                split_commas(x).into_iter().next().unwrap_or_default()
            }
            [open, x @ .., _] if open.is_p('(') => x.to_vec(),
            x => x.to_vec(),
        };
        // The closing bracket of `mapOf(...)` or `[...]` around it.
        let mut depth = 0usize;
        let end = expr.iter().position(|t| {
            if t.is_p('(') || t.is_p('[') {
                depth += 1;
            } else if t.is_p(')') || t.is_p(']') {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            false
        });
        let expr = expr.get(..end.unwrap_or(expr.len())).unwrap_or(&[]);
        out.push((t.line, target(expr)));
    }
    out
}

/// What the script `src` can add beside its rows. `settings`: a settings
/// script, whose `dependencies` blocks are not read.
pub(super) fn of_script(src: &str, kotlin: bool, settings: bool, max_nesting: usize) -> Reach {
    let toks = lex(src, kotlin, max_nesting);
    Reach {
        adds: adds(&toks, settings),
        applies: applies(&toks, &matching(&toks)),
    }
}

/// Whether a class or a helper function of the build logic (Kotlin, Java or
/// Groovy) may add a dependency.
pub(super) fn of_source(src: &str, kotlin: bool, max_nesting: usize) -> bool {
    adds(&lex(src, kotlin, max_nesting), true).is_some()
}

/// The names by which a script can use a source file of the build logic: its
/// classes and objects, and the functions outside of them.
pub(super) fn defines(src: &str, kotlin: bool, max_nesting: usize) -> Vec<String> {
    let toks = lex(src, kotlin, max_nesting);
    let mut out = Vec::new();
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate() {
        if t.is_p('{') {
            depth += 1;
        } else if t.is_p('}') {
            depth = depth.saturating_sub(1);
        }
        let name = if ["class", "object", "interface"].iter().any(|w| t.is_id(w)) {
            toks.get(i + 1)
        } else if t.is_id("fun") && depth == 0 {
            // The last word before the parameters: `fun Project.name(`.
            toks.get(i + 1..)
                .unwrap_or(&[])
                .windows(2)
                .take(64)
                .find(|w| w.get(1).is_some_and(|n| n.is_p('(')))
                .and_then(|w| w.first())
        } else {
            None
        };
        out.extend(
            name.filter(|n| n.kind == Kind::Ident)
                .map(|n| n.text.clone()),
        );
    }
    out
}

/// Whether a script has one of `names` as a word.
pub(super) fn mentions(
    src: &str,
    kotlin: bool,
    max_nesting: usize,
    names: &std::collections::HashSet<String>,
) -> bool {
    !names.is_empty()
        && lex(src, kotlin, max_nesting)
            .iter()
            .any(|t| t.kind == Kind::Ident && names.contains(&t.text))
}

/// A plugin id that Gradle itself brings.
pub(super) fn is_core_plugin(id: &str) -> bool {
    const CORE: &[&str] = &[
        "antlr",
        "application",
        "assembler",
        "assembler-lang",
        "base",
        "build-announcements",
        "build-dashboard",
        "build-init",
        "c",
        "c-lang",
        "checkstyle",
        "codenarc",
        "cpp",
        "cpp-application",
        "cpp-lang",
        "cpp-library",
        "cpp-unit-test",
        "cunit",
        "distribution",
        "ear",
        "eclipse",
        "eclipse-wtp",
        "google-test",
        "groovy",
        "groovy-base",
        "groovy-gradle-plugin",
        "help-tasks",
        "idea",
        "ivy-publish",
        "jacoco",
        "jacoco-report-aggregation",
        "java",
        "java-base",
        "java-gradle-plugin",
        "java-library",
        "java-library-distribution",
        "java-platform",
        "java-test-fixtures",
        "jvm-ecosystem",
        "jvm-test-suite",
        "jvm-toolchains",
        "kotlin-dsl",
        "kotlin-dsl-base",
        "kotlin-dsl-precompiled-script-plugins",
        "maven",
        "maven-publish",
        "pmd",
        "project-report",
        "project-reports",
        "publishing",
        "reporting-base",
        "scala",
        "scala-base",
        "signing",
        "swift-application",
        "swift-library",
        "test-report-aggregation",
        "test-suite-base",
        "version-catalog",
        "visual-studio",
        "war",
        "windows-resources",
        "wrapper",
        "xcode",
        "xctest",
    ];
    let id = id.strip_prefix("org.gradle.").unwrap_or(id);
    // Kotlin writes the ones with a dash between backticks.
    CORE.contains(&id.trim_matches('`'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(src: &str, kotlin: bool) -> Reach {
        of_script(src, kotlin, false, 64)
    }

    #[test]
    fn every_form_of_apply_from_is_found() {
        use Target::*;
        for (src, kotlin, want) in [
            ("apply from: 'a.gradle'", false, Near("a.gradle".into())),
            ("apply(from: 'a.gradle')", false, Near("a.gradle".into())),
            ("apply([from: 'a.gradle'])", false, Near("a.gradle".into())),
            (
                "project.apply from: '../a.gradle'",
                false,
                Near("../a.gradle".into()),
            ),
            (
                "apply from: \"$rootDir/g/a.gradle\"",
                false,
                Root("g/a.gradle".into()),
            ),
            (
                "apply from: \"${rootDir}/a.gradle\"",
                false,
                Root("a.gradle".into()),
            ),
            (
                "apply from: rootProject.file('a.gradle')",
                false,
                Root("a.gradle".into()),
            ),
            (
                "apply from: file('a.gradle'), to: x",
                false,
                Near("a.gradle".into()),
            ),
            ("apply { from 'a.gradle' }", false, Near("a.gradle".into())),
            ("apply from: \"$dir/a.gradle\"", false, Unknown),
            ("apply from: more", false, Unknown),
            ("apply from: 'https://h.invalid/a.gradle'", false, Unknown),
            (
                "apply(from = \"a.gradle.kts\")",
                true,
                Near("a.gradle.kts".into()),
            ),
            (
                "apply(mapOf(\"from\" to \"a.gradle\"))",
                true,
                Near("a.gradle".into()),
            ),
            (
                "apply { from(\"a.gradle\") }",
                true,
                Near("a.gradle".into()),
            ),
            (
                "apply(from = rootProject.file(\"a.gradle\"))",
                true,
                Root("a.gradle".into()),
            ),
        ] {
            assert_eq!(script(src, kotlin).applies, [(1, want)], "{src}");
        }
        for src in [
            "apply plugin: 'java'",
            "copySpec.apply { from(\"src\") }",
            "apply(plugin = \"x\")",
        ] {
            assert_eq!(script(src, true).applies, [], "{src}");
        }
    }

    #[test]
    fn adding_is_told_from_reading() {
        for src in [
            "project.dependencies.add('implementation', x)",
            "configurations.api.dependencies.addAll(x)",
            "configurations.api.dependencies << x",
            "configurations { a { defaultDependencies { add(x) } } }",
            "getDependencies().add('api', x)",
            "with(project.dependencies) { add('api', x) }",
            "fun DependencyHandler.common() { implementation(x) }",
        ] {
            assert_eq!(script(src, true).adds, Some(1), "{src}");
        }
        for src in [
            "dependencies { implementation 'g:a:1' }",
            "project(':a').dependencies { api 'g:a:1' }",
            "def x = project.dependencies.platform('g:a:1')",
            "configurations.api.dependencies.each { println it }",
            "import org.gradle.api.artifacts.dsl.DependencyHandler",
            "import org.gradle.kotlin.dsl.dependencies",
            "tasks.named('dependencies')",
        ] {
            assert_eq!(script(src, true).adds, None, "{src}");
        }
        let block = "dependencies { classpath 'g:a:1' }";
        assert_eq!(of_script(block, false, true, 64).adds, Some(1));
        assert!(of_source(block, true, 64));
    }

    #[test]
    fn the_names_of_a_source_are_found() {
        let kotlin = "class P : Plugin<Project> { override fun apply(t: Project) {} }\nfun Project.addCommon() {}\n";
        assert_eq!(defines(kotlin, true, 64), ["P", "addCommon"]);
        let groovy = "class C { static void common(h) { return make(h) } }";
        assert_eq!(defines(groovy, false, 64), ["C"]);
    }
}
