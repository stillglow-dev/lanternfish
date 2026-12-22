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

use std::collections::HashSet;

use super::gradle::{Kind, NO_MATCH, Tok, lex, matching, split_commas};
use crate::work::step;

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
    /// Every word of it.
    pub(super) words: HashSet<String>,
}

/// How a script or a class names a plugin that it applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Named {
    Id(String),
    /// `libs.plugins.x`, `libs.findPlugin("x")`: the catalog, when it is
    /// named, and the alias.
    Alias(Option<String>, String),
    /// A variable, or any other expression.
    Computed,
}

/// The plugin that `expr` names. `None` for a class: the sources of the
/// build logic say what one does ([`super::gradle`] looks for its name).
pub(super) fn named(expr: &[Tok]) -> Option<Named> {
    let word = |k: usize| expr.get(k).filter(|t| t.kind == Kind::Ident);
    let p = |k: usize, c: char| expr.get(k).is_some_and(|t| t.is_p(c));
    match expr {
        [] => return None,
        [s] if s.kind == Kind::Str => {
            return Some(match s.interp && s.text.contains('$') {
                true => Named::Computed,
                false => Named::Id(s.text.clone()),
            });
        }
        [k, o, s, c] if k.is_id("kotlin") && o.is_p('(') && s.kind == Kind::Str && c.is_p(')') => {
            return Some(Named::Id(format!("org.jetbrains.kotlin.{}", s.text)));
        }
        _ => {}
    }
    // The catalog before `.plugins` or `.findPlugin`.
    let catalog = |k: usize| {
        (k == 2 && p(1, '.'))
            .then(|| word(0).map(|t| t.text.clone()))
            .flatten()
    };
    for k in 0..expr.len() {
        step(1);
        let Some(t) = word(k) else { continue };
        if t.text == "findPlugin" && p(k + 1, '(') {
            return Some(match expr.get(k + 2) {
                Some(s) if s.kind == Kind::Str && p(k + 3, ')') && !s.text.contains('$') => {
                    Named::Alias(catalog(k), s.text.clone())
                }
                _ => Named::Computed,
            });
        }
        if t.text == "plugins" && k > 0 && p(k + 1, '.') {
            let mut alias = Vec::new();
            let mut j = k + 2;
            while let Some(n) = word(j) {
                if p(j + 1, '(') || n.text == "pluginId" {
                    break;
                }
                alias.push(n.text.as_str());
                if !p(j + 1, '.') {
                    break;
                }
                j += 2;
            }
            if !alias.is_empty() {
                return Some(Named::Alias(catalog(k), alias.join(".")));
            }
        }
    }
    // `X`, `org.ex.X`, `X.class`, `X::class.java`.
    // `PLUGIN_ID` is a constant.
    let class = |t: &Tok| {
        t.text.starts_with(char::is_uppercase)
            && (t.text.len() == 1 || t.text.contains(char::is_lowercase))
    };
    let is_class = expr.iter().any(|t| t.is_id("class"))
        || (expr.iter().all(|t| t.kind == Kind::Ident || t.is_p('.'))
            && expr.last().is_some_and(class));
    (!is_class).then_some(Named::Computed)
}

/// The value that starts at `i`, up to a comma, the end of its line or the
/// end of what is around it.
fn value<'t>(toks: &'t [Tok], m: &[usize], i: usize) -> &'t [Tok] {
    let mut k = i;
    while let Some(t) = toks.get(k) {
        step(1);
        let last = k.checked_sub(1).and_then(|p| toks.get(p));
        if [',', ')', ']', '}', ';'].iter().any(|&c| t.is_p(c))
            || (k > i && last.is_some_and(|l| l.line < t.line && !l.is_p('.')) && !t.is_p('.'))
            || k - i >= MAX_ARGS
        {
            break;
        }
        k = match m.get(k) {
            Some(&c) if c != NO_MATCH && c > k => c + 1,
            _ => k + 1,
        };
    }
    toks.get(i..k.min(toks.len())).unwrap_or(&[])
}

/// Every plugin that code applies: `apply plugin: x`, `apply(plugin = x)`,
/// `apply(mapOf("plugin" to x))`, `apply { plugin(x) }`,
/// `pluginManager.apply(x)`, `plugins.apply(x)`, and `apply(x)` in a block
/// over one of the last two. With the place of the `apply` and its line; the
/// `plugins` block is not among them.
pub(super) fn plugins(toks: &[Tok], m: &[usize]) -> Vec<(usize, u32, Named)> {
    let p = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    let holds = |t: &Tok| {
        ["pluginManager", "plugins", "getPluginManager", "getPlugins"]
            .iter()
            .any(|w| t.is_id(w))
    };
    // Whether what ends before `k` is the plugin manager.
    let manager = |k: usize| -> bool {
        let Some(k) = k.checked_sub(1) else {
            return false;
        };
        match m.get(k) {
            Some(&o) if p(k, ')') && o != NO_MATCH && o + 1 == k => o
                .checked_sub(1)
                .and_then(|c| toks.get(c))
                .is_some_and(holds),
            _ => toks.get(k).is_some_and(holds),
        }
    };
    let mut out = Vec::new();
    // For every open block, whether it is over the plugin manager.
    let mut over: Vec<bool> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        step(1);
        if t.is_p('{') {
            // `with(pluginManager) {`, `pluginManager.run {`, `pluginManager {`.
            let with = i.checked_sub(1).filter(|&c| p(c, ')')).is_some_and(|c| {
                m.get(c).is_some_and(|&o| {
                    o != NO_MATCH
                        && manager(c)
                        && o.checked_sub(1)
                            .and_then(|k| toks.get(k))
                            .is_some_and(|k| k.is_id("with"))
                })
            });
            let run = i >= 2
                && ["run", "apply", "let", "also"]
                    .iter()
                    .any(|w| toks.get(i - 1).is_some_and(|t| t.is_id(w)))
                && p(i - 2, '.')
                && manager(i - 2);
            over.push(with || run || toks.get(i.wrapping_sub(1)).is_some_and(holds));
            continue;
        }
        if t.is_p('}') {
            over.pop();
            continue;
        }
        if !t.is_id("apply") {
            continue;
        }
        let before = i.checked_sub(1).and_then(|k| toks.get(k));
        // `fun apply(target: Project)`, `void apply(Project project)`.
        if before.is_some_and(|b| ["fun", "void", "def"].iter().any(|w| b.is_id(w))) {
            continue;
        }
        let called = before.is_some_and(|b| b.is_p('.'));
        let of_manager = called && manager(i - 1);
        let Some(next) = toks.get(i + 1) else { break };
        let (args, start) = if next.is_p('(') || next.is_p('{') {
            let Some(c) = m.get(i + 1).copied().filter(|&c| c != NO_MATCH && c > i) else {
                continue;
            };
            let end = c.min(i + 2 + MAX_ARGS);
            (toks.get(i + 2..end).unwrap_or(&[]), i + 2)
        } else if next.line == t.line && next.kind != Kind::Punct {
            (super::gradle::command(toks, m, i + 1, MAX_ARGS), i + 1)
        } else {
            continue;
        };
        if of_manager {
            if !next.is_p('{') {
                if let Some(n) = named(value(toks, m, start)) {
                    out.push((i, t.line, n));
                }
            }
            continue;
        }
        let mut found = false;
        let mut k = 0usize;
        while let Some(a) = args.get(k) {
            step(1);
            let at = start + k;
            k += 1;
            // The next one has its own turn.
            if a.is_id("apply") {
                break;
            }
            if a.text != "plugin" || a.kind == Kind::Punct || p(at.wrapping_sub(1), '.') {
                continue;
            }
            let Some(sep) = toks.get(at + 1) else { break };
            let from = match sep {
                s if s.is_p(':') || s.is_p('=') || s.is_p('(') || s.is_id("to") => at + 2,
                s if s.line == a.line && s.kind != Kind::Punct => at + 1,
                _ => continue,
            };
            let v = value(toks, m, from);
            found = true;
            if let Some(n) = named(v) {
                out.push((i, a.line, n));
            }
            k = (from - start + v.len()).max(k);
        }
        if found || !next.is_p('(') {
            continue;
        }
        // `apply("x")`, and in a block over the plugin manager any value.
        let v = value(toks, m, start);
        match named(v) {
            Some(Named::Computed) | None if !over.last().copied().unwrap_or(false) => {}
            Some(n) if v.len() == args.len() && !v.iter().any(|t| t.is_id("false")) => {
                out.push((i, t.line, n));
            }
            _ => {}
        }
    }
    out
}

/// The plugins that a `gradlePlugin` block registers: how the id is named,
/// and the simple name of the class, when it is a literal.
pub(super) fn registered(toks: &[Tok], m: &[usize]) -> Vec<(Named, Option<String>)> {
    let mut out = Vec::new();
    // `(id, class)` of every open block.
    type Frame = (Option<Named>, Option<Option<String>>);
    let mut open: Vec<Frame> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        step(1);
        if t.is_p('{') {
            open.push((None, None));
        } else if t.is_p('}') {
            if let Some((id, Some(class))) = open.pop() {
                out.push((id.unwrap_or(Named::Computed), class));
            }
        }
        let class = t.is_id("implementationClass");
        if !(class || t.is_id("id")) {
            continue;
        }
        let Some(next) = toks.get(i + 1) else { break };
        let from = if next.is_p('=') || next.is_p('(') {
            i + 2
        } else if next.is_p('.') && toks.get(i + 2).is_some_and(|s| s.is_id("set")) {
            i + 4
        } else if next.kind == Kind::Str {
            i + 1
        } else {
            continue;
        };
        let v = value(toks, m, from);
        let Some(top) = open.last_mut() else { continue };
        if class {
            top.1 = Some(match v {
                [s] if s.kind == Kind::Str && !s.text.contains('$') => {
                    s.text.rsplit(['.', '$']).next().map(str::to_string)
                }
                _ => None,
            });
        } else {
            top.0 = Some(named(v).unwrap_or(Named::Computed));
        }
    }
    out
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

/// The first line that uses a dependency handler in a way that may add a
/// dependency. With `blocks`, `dependencies { ... }` is one of them: the
/// scanner reads that block in build scripts only.
fn adds(toks: &[Tok], blocks: bool) -> Option<u32> {
    let p = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    // The line of the last `import` or `package` that starts one.
    let mut imports = 0u32;
    let mut line = 0u32;
    for (i, t) in toks.iter().enumerate() {
        step(1);
        if t.line != line {
            line = t.line;
            if t.is_id("import") || t.is_id("package") {
                imports = line;
            }
        }
        if t.kind != Kind::Ident || imports == line {
            continue;
        }
        let after = match t.text.as_str() {
            "dependencies" => i + 1,
            "getDependencies" if p(i + 1, '(') && p(i + 2, ')') => i + 3,
            "getDependencies" | "defaultDependencies" | "withDependencies" => i + 1,
            s if s.starts_with("DependencyHandler") => return Some(line),
            _ => continue,
        };
        if t.text == "dependencies" && p(after, '{') {
            if blocks {
                return Some(line);
            }
            continue;
        }
        let read = p(after, '.')
            && toks
                .get(after + 1)
                .is_some_and(|m| READS.contains(&m.text.as_str()));
        // `dependencies.add("x", sourceSets.main.output)`: files of the
        // project itself.
        let files = p(after, '.')
            && toks.get(after + 1).is_some_and(|m| m.is_id("add"))
            && p(after + 2, '(')
            && toks.get(after + 3).is_some_and(|c| c.kind == Kind::Str)
            && p(after + 4, ',')
            && toks.get(after + 5).is_some_and(|c| c.is_id("sourceSets"));
        if !read && !files {
            return Some(line);
        }
    }
    None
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
            Some(super::gradle::command(toks, m, i + 1, MAX_ARGS + 1))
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

/// Most tokens of a `create` block of `versionCatalogs` that are looked at.
const MAX_CATALOG: usize = 64;

/// The catalogs that a settings script names, with their file:
/// `create("x") { from(files("a.versions.toml")) }`.
pub(super) fn catalogs(toks: &[Tok], m: &[usize]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        step(1);
        if !t.is_id("create") {
            continue;
        }
        let [Some(o), Some(name), Some(c), Some(b)] = [1, 2, 3, 4].map(|k| toks.get(i + k)) else {
            break;
        };
        if !(o.is_p('(') && name.kind == Kind::Str && c.is_p(')') && b.is_p('{')) {
            continue;
        }
        let end = m.get(i + 4).copied().unwrap_or(NO_MATCH);
        let end = end.min(i + 5 + MAX_CATALOG).min(toks.len());
        let body = toks.get(i + 5..end).unwrap_or(&[]);
        let file = body.windows(6).find_map(|w| match w {
            [f, a, files, b, s, c]
                if f.is_id("from")
                    && a.is_p('(')
                    && files.is_id("files")
                    && b.is_p('(')
                    && s.kind == Kind::Str
                    && c.is_p(')') =>
            {
                Some(s.text.clone())
            }
            _ => None,
        });
        out.extend(file.map(|f| (name.text.clone(), f)));
    }
    out
}

/// What the script `src` can add beside its rows. `settings`: a settings
/// script, whose `dependencies` blocks are not read.
pub(super) fn of_script(src: &str, kotlin: bool, settings: bool, max_nesting: usize) -> Reach {
    let toks = lex(src, kotlin, max_nesting);
    let m = matching(&toks);
    Reach {
        adds: adds(&toks, settings),
        applies: applies(&toks, &m),
        words: words(&toks),
    }
}

fn words(toks: &[Tok]) -> HashSet<String> {
    let idents = toks.iter().filter(|t| t.kind == Kind::Ident);
    idents.map(|t| t.text.clone()).collect()
}

/// A class or a helper of the build logic (Kotlin, Java or Groovy).
#[derive(Debug, Clone, Default)]
pub(super) struct Source {
    /// Whether its code may add a dependency.
    pub(super) adds: bool,
    /// Whether it applies a script.
    pub(super) applies: bool,
    /// The names by which it can be used: its classes and objects, and the
    /// functions outside of them.
    pub(super) defines: Vec<String>,
    /// How many of `defines`, from the first, are classes.
    pub(super) classes: usize,
    pub(super) plugins: Vec<Named>,
    pub(super) words: HashSet<String>,
}

pub(super) fn of_source(src: &str, kotlin: bool, max_nesting: usize) -> Source {
    let toks = lex(src, kotlin, max_nesting);
    let m = matching(&toks);
    let (mut defines, functions) = defines(&toks);
    let classes = defines.len();
    defines.extend(functions);
    let plugins = plugins(&toks, &m).into_iter().map(|(_, _, n)| n);
    Source {
        adds: adds(&toks, true).is_some(),
        applies: !applies(&toks, &m).is_empty(),
        defines,
        classes,
        plugins: plugins.collect(),
        words: words(&toks),
    }
}

/// The classes and objects of a source file, and its functions outside of
/// them.
fn defines(toks: &[Tok]) -> (Vec<String>, Vec<String>) {
    let mut classes = Vec::new();
    let mut functions = Vec::new();
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate() {
        if t.is_p('{') {
            depth += 1;
        } else if t.is_p('}') {
            depth = depth.saturating_sub(1);
        }
        let class = ["class", "object", "interface"].iter().any(|w| t.is_id(w));
        let name = if class {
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
        if let Some(n) = name.filter(|n| n.kind == Kind::Ident) {
            match class {
                true => classes.push(n.text.clone()),
                false => functions.push(n.text.clone()),
            }
        }
    }
    (classes, functions)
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
            "outdated.dependencies.removeIf { it.name == \"x\" }",
            "dependencies.add(\"java14Implementation\", sourceSets.getByName(\"main\").output)",
            "import org.gradle.api.artifacts.dsl.DependencyHandler",
            "import org.gradle.kotlin.dsl.dependencies",
            "tasks.named('dependencies')",
        ] {
            assert_eq!(script(src, true).adds, None, "{src}");
        }
        let block = "dependencies { classpath 'g:a:1' }";
        assert_eq!(of_script(block, false, true, 64).adds, Some(1));
        assert!(of_source(block, true, 64).adds);
    }

    #[test]
    fn the_names_of_a_source_are_found() {
        let kotlin = "class P : Plugin<Project> { override fun apply(t: Project) {} }\nfun Project.addCommon() {}\n";
        assert_eq!(of_source(kotlin, true, 64).defines, ["P", "addCommon"]);
        let groovy = "class C { static void common(h) { return make(h) } }";
        assert_eq!(of_source(groovy, false, 64).defines, ["C"]);
    }

    /// What a file has is one line after the other here: twice the line is
    /// about twice the work.
    #[test]
    fn the_work_on_one_long_line_grows_with_it() {
        use crate::work::steps_of;
        for part in [
            "import a.dependencies ",
            "apply a ",
            "apply plugin: x, ",
            "apply { ",
            "plugins.apply(a.b) ",
            "plugin(x) apply(",
            "id = a implementationClass = b { ",
            "x.dependencies.each ",
        ] {
            let steps = |n: usize| {
                let src = part.repeat(n);
                let of = steps_of(|| {
                    let reach = script(&src, true);
                    let source = of_source(&src, true, 64);
                    let toks = lex(&src, true, 64);
                    let m = matching(&toks);
                    let ids = registered(&toks, &m);
                    assert!(reach.applies.len() + source.plugins.len() + ids.len() <= 8 * n);
                });
                (of, lex(&src, true, 64).len() as u64)
            };
            let ((one, toks), (two, _)) = (steps(2000), steps(4000));
            assert!(two < one * 5 / 2, "{part}: {one} {two}");
            // Each `apply` looks at a bounded number of tokens after it.
            assert!(
                one < toks * 6 * MAX_ARGS as u64,
                "{part}: {one} over {toks}"
            );
        }
    }

    #[test]
    fn an_apply_is_read_up_to_a_length() {
        let pad = |n: usize| "x, ".repeat(n / 2);
        // The script is named after more tokens than are looked at.
        for src in [
            format!("apply({}from: 'a.gradle')", pad(MAX_ARGS + 2)),
            format!("apply {}from: 'a.gradle'", pad(MAX_ARGS + 2)),
        ] {
            assert_eq!(script(&src, false).applies, [(1, Target::Unknown)]);
        }
        let near = format!("apply({}from: 'a.gradle')", pad(MAX_ARGS - 20));
        let near = script(&near, false).applies;
        assert_eq!(near, [(1, Target::Near("a.gradle".into()))]);
        // And one with nothing of the kind, however long it is.
        assert_eq!(script("apply(x, y)", false).applies, []);
    }

    /// A script whose place is not one of the known forms is not guessed.
    #[test]
    fn the_target_of_an_unknown_call_is_unknown() {
        use Target::*;
        for (expr, want) in [
            ("other('a.gradle')", Unknown),
            ("project.other('a.gradle')", Unknown),
            ("gradle.rootProject.file('a.gradle')", Unknown),
            ("project.file('a.gradle')", Near("a.gradle".into())),
            ("uri('a.gradle')", Near("a.gradle".into())),
            (
                "project.rootProject.file('a.gradle')",
                Root("a.gradle".into()),
            ),
            ("\"${projectDir}/a.gradle\"", Near("a.gradle".into())),
            (
                "\"$rootProject.projectDir/a.gradle\"",
                Root("a.gradle".into()),
            ),
            (
                "\"${rootProject.projectDir}/a.gradle\"",
                Root("a.gradle".into()),
            ),
            ("'/etc/a.gradle'", Unknown),
            ("\"${rootDir}a.gradle\"", Unknown),
            ("'a.gradle' + x", Unknown),
        ] {
            let src = format!("apply from: {expr}");
            assert_eq!(script(&src, false).applies, [(1, want)], "{src}");
        }
    }

    #[test]
    fn every_form_of_a_plugin_is_found() {
        let id = |s: &str| Named::Id(s.into());
        let alias = |c: Option<&str>, s: &str| Named::Alias(c.map(Into::into), s.into());
        for (src, want) in [
            ("apply plugin: 'a.b'", vec![id("a.b")]),
            ("apply(plugin = \"a.b\")", vec![id("a.b")]),
            ("apply(mapOf(\"plugin\" to \"a.b\"))", vec![id("a.b")]),
            ("apply([plugin: 'a.b'])", vec![id("a.b")]),
            (
                "apply {\n plugin 'a'\n plugin(\"b\")\n}",
                vec![id("a"), id("b")],
            ),
            ("project(':x').apply plugin: 'a'", vec![id("a")]),
            ("pluginManager.apply(\"a\")", vec![id("a")]),
            ("plugins.apply 'a'", vec![id("a")]),
            ("target.getPluginManager().apply(\"a\")", vec![id("a")]),
            ("with(pluginManager) { apply(\"a\") }", vec![id("a")]),
            (
                "with(target.plugins) { apply(NAME) }",
                vec![Named::Computed],
            ),
            ("pluginManager.run { apply(NAME) }", vec![Named::Computed]),
            (
                "pluginManager.apply(kotlin(\"jvm\"))",
                vec![id("org.jetbrains.kotlin.jvm")],
            ),
            (
                "apply(plugin = libs.plugins.a.b.get().pluginId)",
                vec![alias(Some("libs"), "a.b")],
            ),
            (
                "apply(plugin = the<LibrariesForLibs>().plugins.a.asProvider().get().pluginId)",
                vec![alias(None, "a")],
            ),
            (
                "pluginManager.apply(libs.findPlugin(\"a-b\").get().get().pluginId)",
                vec![alias(Some("libs"), "a-b")],
            ),
            (
                "pluginManager.apply(libs.findPlugin(x).get())",
                vec![Named::Computed],
            ),
            ("apply plugin: \"a.$b\"", vec![Named::Computed]),
            ("apply plugin: name", vec![Named::Computed]),
            // A class: its name is a word of the script.
            ("apply plugin: org.ex.MyPlugin", vec![]),
            ("apply<MyPlugin>()", vec![]),
            ("plugins.apply(MyPlugin::class.java)", vec![]),
            // No plugin.
            ("apply from: 'a.gradle'", vec![]),
            ("override fun apply(target: Project) {}", vec![]),
            ("public void apply(Project project) {}", vec![]),
            ("copy.apply(action)", vec![]),
            ("id(\"x\").apply(false)", vec![]),
        ] {
            let toks = lex(src, true, 64);
            let found = plugins(&toks, &matching(&toks));
            let found: Vec<Named> = found.into_iter().map(|(_, _, n)| n).collect();
            assert_eq!(found, want, "{src}");
        }
    }

    #[test]
    fn a_registered_plugin_has_its_id_and_class() {
        let src = "gradlePlugin { plugins {\n create('a') { id = 'x.a'; implementationClass = 'org.ex.A' }\n register(\"b\") { id.set(\"x.b\"); implementationClass.set(\"B\") }\n register(\"c\") { id = libs.plugins.c.get().pluginId\n implementationClass = NAME }\n register(\"d\") { implementationClass = \"D\" }\n} }\n";
        let toks = lex(src, true, 64);
        let class = |s: &str| Some(s.to_string());
        assert_eq!(
            registered(&toks, &matching(&toks)),
            [
                (Named::Id("x.a".into()), class("A")),
                (Named::Id("x.b".into()), class("B")),
                (Named::Alias(Some("libs".into()), "c".into()), None),
                (Named::Computed, class("D")),
            ]
        );
    }
}
