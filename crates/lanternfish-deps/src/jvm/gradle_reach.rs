//! What a Gradle script can add that its rows do not show.
//!
//! The scanner in [`super::gradle`] reads `dependencies { ... }` blocks and
//! plugins. A script can add a dependency in other ways: it applies another
//! script, calls `dependencies.add(...)`, calls a helper of its own or of
//! the build logic, or applies a plugin written as a class. None of these is
//! evaluated: the rule in [`super::gradle::rule`] says which code may add a
//! dependency, and a script that is applied and cannot be looked at counts
//! as one that does. [`super::gradle::extract`] then notes the build script
//! that has it.

use std::collections::HashSet;

pub(super) use super::gradle::rule::Others;
use super::gradle::{Kind, NO_MATCH, Tok, lex, matching, rule, split_commas};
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
    /// The other projects that this can be for.
    pub(super) others: Others,
    /// `apply from:`, with the line.
    pub(super) applies: Vec<(u32, Target)>,
    /// Every word of it.
    pub(super) words: HashSet<String>,
    /// What matters when some of the build logic is away.
    pub(super) strange: super::gradle::known::Strange,
}

/// How a script or a class names a plugin that it applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Named {
    Id(String),
    /// `libs.plugins.x`, `libs.findPlugin("x")`: the catalog, when it is
    /// named, and the alias.
    Alias(Option<String>, String),
    /// A class, by its simple name: the sources of the build logic say what
    /// one does.
    Class(String),
    /// A variable, or any other expression.
    Computed,
}

/// The plugin that `expr` names. `None` for no expression.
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
    let name = expr.iter().rev().find(|t| class(t));
    Some(match name.filter(|_| is_class) {
        Some(n) => Named::Class(n.text.clone()),
        None => Named::Computed,
    })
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

/// The class in the `<X>()` that starts at `i`.
fn typed(toks: &[Tok], i: usize) -> Option<Named> {
    let p = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    if !p(i, '<') {
        return None;
    }
    let all = toks.get(i + 1..)?.iter().take(MAX_ARGS);
    let len = all.take_while(|t| t.kind == Kind::Ident || t.is_p('.'));
    let end = i + 1 + len.count();
    let ends = p(end, '>') && p(end + 1, '(') && p(end + 2, ')');
    let last = toks.get(end - 1).filter(|t| ends && t.kind == Kind::Ident);
    last.map(|t| Named::Class(t.text.clone()))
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
        // `apply<X>()` of Kotlin.
        if let Some(class) = typed(toks, i + 1) {
            out.push((i, t.line, class));
            continue;
        }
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
            if a.text != "plugin" || a.kind == Kind::Punct {
                // `type: X` names a class in another way.
                let of = a.is_id("type") && ['(', ':', '='].iter().any(|&c| p(at + 1, c));
                let v = if of { value(toks, m, at + 2) } else { &[] };
                if let Some(n) = named(v) {
                    found = true;
                    out.push((i, a.line, n));
                }
                continue;
            }
            // `plugin<X>()`.
            if let Some(class) = typed(toks, at + 1) {
                found = true;
                out.push((i, a.line, class));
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
            Some(Named::Computed | Named::Class(_)) | None
                if !over.last().copied().unwrap_or(false) => {}
            Some(n) if v.len() == args.len() && !v.iter().any(|t| t.is_id("false")) => {
                out.push((i, t.line, n));
            }
            _ => {}
        }
    }
    out
}

/// The plugins that a `gradlePlugin` block registers: how the id is named,
/// and the simple name of the class, when it is a literal. A block that gives
/// an id and no class can be a later change of one: its class is not known.
pub(super) fn registered(toks: &[Tok], m: &[usize]) -> Vec<(Named, Option<String>)> {
    let all = registrations(toks, m).into_iter();
    all.map(|(_, id, class)| (id, class)).collect()
}

/// The same, each with the first bracket of its block.
pub(super) fn registrations(toks: &[Tok], m: &[usize]) -> Vec<(usize, Named, Option<String>)> {
    let mut out = Vec::new();
    // `(id, class)` of every open block.
    type Frame = (Option<Named>, Option<Option<String>>, usize);
    let mut open: Vec<Frame> = Vec::new();
    // How many blocks are open from the one of a person on.
    let mut people = 0usize;
    for (i, t) in toks.iter().enumerate() {
        step(1);
        if t.is_p('{') {
            // `developer { id = ... }` of a POM is a person.
            let person = i.checked_sub(1).and_then(|k| toks.get(k));
            people += usize::from(people > 0 || person.is_some_and(|p| p.is_id("developer")));
            open.push((None, None, i));
        } else if t.is_p('}') {
            let of_person = people > 0;
            people = people.saturating_sub(1);
            match open.pop() {
                _ if of_person => {}
                Some((id, Some(class), at)) => {
                    out.push((at, id.unwrap_or(Named::Computed), class));
                }
                Some((Some(id), None, at)) => out.push((at, id, None)),
                _ => {}
            }
        }
        let class = t.is_id("implementationClass");
        if !(class || t.is_id("id")) {
            continue;
        }
        // `val id = x` is a variable.
        let before = i.checked_sub(1).and_then(|k| toks.get(k));
        if before.is_some_and(|b| b.kind == Kind::Ident && b.line == t.line && !b.is_id("else")) {
            continue;
        }
        let Some(next) = toks.get(i + 1) else { break };
        // Nor is `id == x` a value of it.
        if next.is_p('=') && toks.get(i + 2).is_some_and(|t| t.is_p('=')) {
            continue;
        }
        let from = if next.is_p('=') || (class && next.is_p('(')) {
            i + 2
        } else if next.is_p('.') && toks.get(i + 2).is_some_and(|s| s.is_id("set")) {
            i + 4
        } else if class && next.kind == Kind::Str {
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
            top.0 = Some(match named(v) {
                Some(Named::Class(_)) | None => Named::Computed,
                Some(n) => n,
            });
        }
    }
    out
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
///
/// `kotlin`: `x.apply { ... }` is a function of the language there, unless `x`
/// is a project.
fn applies(toks: &[Tok], m: &[usize], kotlin: bool) -> Vec<(u32, Target)> {
    let all = applied_scripts(toks, m, kotlin).into_iter();
    all.map(|(_, line, target)| (line, target)).collect()
}

/// The same with the place of the word `apply` of each.
pub(super) fn applied_scripts(
    toks: &[Tok],
    m: &[usize],
    kotlin: bool,
) -> Vec<(usize, u32, Target)> {
    let mut out = Vec::new();
    for (i, t) in toks.iter().enumerate().filter(|(_, t)| t.is_id("apply")) {
        let Some(next) = toks.get(i + 1) else { break };
        let close = |k: usize| m.get(k).copied().filter(|&c| c != NO_MATCH && c > k);
        let args = if next.is_p('(') || next.is_p('{') {
            // `spec.apply { from(...) }` is Kotlin's own `apply`.
            let of = i.checked_sub(2).and_then(|k| toks.get(k));
            let project = |o: &Tok| {
                let w = o.text.to_lowercase();
                w.contains("project") || ["it", "p", "parent", "target", "this"].contains(&&*w)
            };
            let scoped = kotlin
                && i > 0
                && toks.get(i - 1).is_some_and(|p| p.is_p('.'))
                && !of.is_some_and(project);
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
        if next.is_p('{') {
            // `apply { from(x); from(y) }`, and not what a block in it applies.
            let mut k = 0usize;
            while let Some(a) = args.get(k) {
                step(1);
                if a.is_p('{') || a.is_p('(') {
                    // What is in it is left out at once.
                    k = close(i + 2 + k).map_or(args.len(), |c| c - i - 1);
                    continue;
                }
                let called = k.checked_sub(1).and_then(|k| args.get(k));
                let own = !called.is_some_and(|c| c.is_p('.'));
                if own && a.is_id("from") && args.get(k + 1).is_some() {
                    let open = args[k + 1].is_p('(').then_some(i + 3 + k);
                    let expr = match open {
                        Some(o) => close(o).and_then(|c| toks.get(o + 1..c)),
                        None => Some(super::gradle::command(toks, m, i + 3 + k, MAX_ARGS)),
                    };
                    out.push((i, t.line, expr.map_or(Target::Unknown, target)));
                }
                k += 1;
            }
            continue;
        }
        let long = args.len() > MAX_ARGS;
        let args = args.get(..args.len().min(MAX_ARGS)).unwrap_or(&[]);
        let Some(f) = args
            .iter()
            .position(|a| a.text == "from" && a.kind != Kind::Punct)
        else {
            // Too long to look at in full: it can hold one.
            if long {
                out.push((i, t.line, Target::Unknown));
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
        out.push((i, t.line, target(expr)));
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

/// A table of a version catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Table {
    Versions,
    Libraries,
    Plugins,
    Bundles,
}

/// What code changes of the catalogs that a build has.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct CatalogChanges {
    /// Any entry of any catalog.
    all: bool,
    /// Any entry of these catalogs.
    whole: HashSet<String>,
    /// Entries, by the catalog (`None`: any), the table and the alias.
    entries: HashSet<(Option<String>, Table, String)>,
}

impl CatalogChanges {
    pub(super) fn is_empty(&self) -> bool {
        *self == CatalogChanges::default()
    }

    pub(super) fn any() -> Self {
        CatalogChanges {
            all: true,
            ..CatalogChanges::default()
        }
    }

    pub(super) fn extend(&mut self, more: CatalogChanges) {
        self.all |= more.all;
        self.whole.extend(more.whole);
        self.entries.extend(more.entries);
    }

    /// Whether the entry `alias` can be another one than the file has.
    pub(super) fn has(&self, catalog: &str, table: Table, alias: &str) -> bool {
        self.all
            || self.whole.contains(catalog)
            || [None, Some(catalog.to_string())]
                .into_iter()
                .any(|c| self.entries.contains(&(c, table, alias.to_string())))
    }

    fn whole(&mut self, catalog: &Option<String>) {
        match catalog {
            Some(c) => {
                self.whole.insert(c.clone());
            }
            None => self.all = true,
        }
    }
}

/// What the `versionCatalogs` of a settings script change. One `from` with
/// the file is read ([`catalogs`]), and a call that names its entry changes
/// that one. Anything else can change them all.
pub(super) fn catalog_changes(toks: &[Tok], m: &[usize], kotlin: bool) -> CatalogChanges {
    #[derive(Clone)]
    enum In {
        Other,
        Catalogs,
        /// The block of one, by its name, and whether it always runs.
        One(Option<String>, bool),
    }
    let v = rule::View { toks, m, kotlin };
    let mut out = CatalogChanges::default();
    let mut open: Vec<In> = Vec::new();
    let mut now = In::Other;
    let mut from: HashSet<Option<String>> = HashSet::new();
    // The parameters of every closure.
    let params: HashSet<&str> = toks
        .iter()
        .enumerate()
        .filter(|(i, t)| {
            step(1);
            t.kind == Kind::Ident && v.p(i + 1, '-') && v.p(i + 2, '>')
        })
        .map(|(_, t)| t.text.as_str())
        .collect();
    let plain = |k: usize| {
        let s = toks.get(k).filter(|s| s.kind == Kind::Str);
        s.filter(|s| !(s.interp && s.text.contains('$')))
            .map(|s| s.text.clone())
    };
    for (i, t) in toks.iter().enumerate() {
        step(1);
        if t.is_p('{') {
            open.push(now.clone());
            let Some(w) = v.head(i).word else {
                if let In::One(_, always) = &mut now {
                    *always = false;
                }
                continue;
            };
            let word = toks.get(w).map_or("", |t| t.text.as_str());
            now = match now {
                _ if word == "versionCatalogs" => In::Catalogs,
                In::Catalogs if super::gradle::is_control(word) => {
                    // One that need not be made.
                    out.all = true;
                    In::Catalogs
                }
                In::Catalogs => {
                    let makes = ["create", "getByName", "maybeCreate", "named", "register"];
                    let name = match makes.contains(&word) {
                        true => plain(w + 1 + usize::from(v.p(w + 1, '('))),
                        false => (w + 1 == i && !["all", "configureEach"].contains(&word))
                            .then(|| word.to_string()),
                    };
                    In::One(name, true)
                }
                In::One(name, _) => In::One(name, false),
                In::Other => In::Other,
            };
            continue;
        }
        if t.is_p('}') {
            now = open.pop().unwrap_or(In::Other);
            continue;
        }
        if t.kind != Kind::Ident {
            continue;
        }
        let word = t.text.as_str();
        // `def b = it`: what is done with it is not looked for.
        let handed = ["delegate", "it", "owner", "this"].contains(&word) && !v.p(i + 1, '.');
        match &now {
            In::One(name, _) if handed || params.contains(word) && !v.p(i + 1, '.') => {
                if !v.p(i + 1, '-') {
                    out.whole(name);
                }
                continue;
            }
            In::Catalogs if handed => out.all = true,
            _ => {}
        }
        if ["getVersionCatalogs", "versionCatalogs"].contains(&word) {
            out.all |= !v.p(i + 1, '{');
            continue;
        }
        let called = v.called(i) || v.p(i + 1, '{');
        let In::One(name, always) = &now else {
            // `versionCatalogs { addTo(it) }`.
            let known = ["create", "getByName", "maybeCreate", "named", "register"];
            let one = v.p(i + 1, '{') || (known.contains(&word) && v.head_of(i));
            out.all |= matches!(now, In::Catalogs) && called && !one;
            continue;
        };
        if !called || super::gradle::is_keyword(word) {
            continue;
        }
        let first = i + 1 + usize::from(v.p(i + 1, '('));
        let member = i > 0 && v.p(i - 1, '.');
        let table = match word {
            // They say more of the entry before.
            "version" | "versionRef" | "withoutVersion" if member && v.p(i - 2, ')') => continue,
            "because" | "files" | "prefer" | "reject" | "rejectAll" | "require" | "strictly" => {
                continue;
            }
            "from" => {
                let file = v.id(first, "files") && v.p(first + 1, '(');
                let file = file && plain(first + 2).is_some() && v.p(first + 3, ')');
                if !(file && *always && from.insert(name.clone())) {
                    out.whole(name);
                }
                continue;
            }
            "version" => Table::Versions,
            "library" | "alias" => Table::Libraries,
            "plugin" => Table::Plugins,
            "bundle" => Table::Bundles,
            // `System.getProperty("x")` of a condition.
            _ if rule::HARMLESS.contains(&word) => continue,
            _ => {
                out.whole(name);
                continue;
            }
        };
        match plain(first) {
            Some(alias) => {
                let alias = super::gradle::alias_key(&alias);
                out.entries.insert((name.clone(), table, alias));
            }
            None => out.whole(name),
        }
    }
    out
}

/// What a script can add beside its rows.
pub(super) fn of_script(toks: &[Tok], m: &[usize], kotlin: bool, of: rule::Of<'_>) -> Reach {
    let adds = rule::first_unread(toks, m, kotlin, of);
    Reach {
        adds,
        others: match adds {
            Some(_) => rule::others(toks, m, kotlin, of),
            None => Others::default(),
        },
        applies: applies(toks, m, kotlin)
            .into_iter()
            .chain(applies_a_value(toks, m))
            .collect(),
        words: words(toks, m, kotlin),
        strange: super::gradle::known::strange(&rule::View { toks, m, kotlin }, of),
    }
}

/// `apply(options)`: a map that can name a plugin or a script.
pub(super) fn applies_a_value(toks: &[Tok], m: &[usize]) -> Vec<(u32, Target)> {
    let mut out = Vec::new();
    for (i, t) in toks.iter().enumerate().filter(|(_, t)| t.is_id("apply")) {
        step(1);
        let Some(next) = toks.get(i + 1) else { break };
        let before = |n: usize| i.checked_sub(n).and_then(|k| toks.get(k));
        let own = match before(1) {
            Some(d) if d.is_p('.') => before(2).is_some_and(|o| {
                ["project", "rootProject", "it", "this", "p"]
                    .iter()
                    .any(|w| o.is_id(w))
            }),
            // Not `void apply(Project p)`, nor `id 'x' apply enabled`.
            Some(b) => b.kind == Kind::Punct || b.line != t.line || b.is_id("else"),
            None => true,
        };
        let close = m.get(i + 1).copied().filter(|&c| c != NO_MATCH);
        let args = match close.filter(|_| next.is_p('(')) {
            // `apply(x) { ... }` is another function.
            Some(c) if toks.get(c + 1).is_some_and(|b| b.is_p('{')) => &[],
            Some(c) => toks.get(i + 2..c.min(i + 2 + MAX_ARGS)).unwrap_or(&[]),
            None if next.kind == Kind::Ident && next.line == t.line => {
                super::gradle::command(toks, m, i + 1, MAX_ARGS)
            }
            None => &[],
        };
        let value = !args.is_empty() && args.iter().all(|t| t.kind == Kind::Ident || t.is_p('.'));
        // Those have a rule of their own.
        let named = args.iter().any(|t| {
            ["true", "false", "plugin", "from"]
                .iter()
                .any(|w| t.is_id(w))
        });
        if own && value && !named && args.len() < MAX_ARGS {
            out.push((t.line, Target::Unknown));
        }
    }
    out
}

/// Every word, and in Kotlin the functions that signs stand for.
fn words(toks: &[Tok], m: &[usize], kotlin: bool) -> HashSet<String> {
    let idents = toks.iter().filter(|t| t.kind == Kind::Ident);
    let mut out: HashSet<String> = idents.map(|t| t.text.clone()).collect();
    if !kotlin {
        return out;
    }
    let v = rule::View { toks, m, kotlin };
    // Each name once: there are few.
    let mut signs: HashSet<&str> = HashSet::new();
    for i in 0..toks.len() {
        step(1);
        signs.extend(operators(&v, i));
    }
    out.extend(signs.into_iter().map(str::to_string));
    out
}

/// The names of the functions that the sign or the word at `i` can call in
/// Kotlin, when the build defines one as an `operator`.
fn operators(v: &rule::View<'_>, i: usize) -> &'static [&'static str] {
    let Some(t) = v.toks.get(i) else { return &[] };
    let next = |c| v.p(i + 1, c);
    let of = |two: &'static [&'static str], one: &'static [&'static str]| {
        if v.ends_value(i) { two } else { one }
    };
    match (t.kind, t.text.as_str()) {
        (Kind::Punct, "+") if next('=') => &["plusAssign", "plus"],
        (Kind::Punct, "+") if next('+') => &["inc"],
        (Kind::Punct, "+") => of(&["plus"], &["unaryPlus"]),
        (Kind::Punct, "-") if next('>') => &[],
        (Kind::Punct, "-") if next('=') => &["minusAssign", "minus"],
        (Kind::Punct, "-") if next('-') => &["dec"],
        (Kind::Punct, "-") => of(&["minus"], &["unaryMinus"]),
        (Kind::Punct, "*") => &["times", "timesAssign"],
        (Kind::Punct, "/") => &["div", "divAssign"],
        (Kind::Punct, "%") => &["rem", "remAssign"],
        (Kind::Punct, "!") if !next('=') => of(&[], &["not"]),
        (Kind::Punct, "<" | ">") => &["compareTo"],
        (Kind::Punct, ".") if next('.') => &["rangeTo", "rangeUntil"],
        (Kind::Punct, "[") => of(&["get", "set"], &[]),
        (Kind::Punct, "(") if v.back(i, 1).is_some_and(|b| b.is_id("val")) => &[
            "component1",
            "component2",
            "component3",
            "component4",
            "component5",
        ],
        (Kind::Punct, "(") => of(&["invoke"], &[]),
        (Kind::Ident, "in") => &["contains", "iterator"],
        (Kind::Ident, "by") => &["getValue", "provideDelegate", "setValue"],
        _ => &[],
    }
}

/// A class or a helper of the build logic (Kotlin, Java or Groovy).
#[derive(Debug, Clone, Default)]
pub(super) struct Source {
    /// Its classes and objects, and the functions and properties outside of
    /// them.
    pub(super) defines: Vec<Definition>,
    /// Whether code outside of these may add a dependency or applies a
    /// script: it counts for each of them.
    pub(super) adds: bool,
    /// The properties that it sets in projects.
    pub(super) values: rule::Values,
    /// It can change the version catalogs of a build.
    pub(super) catalogs: bool,
    /// It can move the projects of a build to other folders.
    pub(super) moves: bool,
    /// It makes publications for Maven.
    pub(super) publishes: bool,
    /// It gives a project the group of the root project.
    pub(super) hands_group: bool,
    /// The same for the version.
    pub(super) hands_version: bool,
    /// What of the two it gives a project, whatever the value.
    pub(super) sets: Vec<super::gradle::coords::Part>,
}

/// What a source file defines.
#[derive(Debug, Clone, Default)]
pub(super) struct Definition {
    /// The name by which it can be used; none for a plain literal.
    pub(super) name: Option<String>,
    pub(super) class: bool,
    /// The classes inside of it, which have names of their own.
    pub(super) nested: Vec<String>,
    /// Whether its code may add a dependency, or applies a script.
    pub(super) adds: bool,
    pub(super) plugins: Vec<Named>,
    pub(super) words: HashSet<String>,
}

/// Whether the code gives a project the group of the root project, or its version
/// (`word`, and `setter`): `project.group = rootProject.group`, `setGroup(...)`, or
/// by the name of the property: `project.setProperty("group", ...)`.
fn hands(toks: &[Tok], m: &[usize], word: &str, setter: &str) -> bool {
    let v = rule::View {
        toks,
        m,
        kotlin: false,
    };
    let is_root = |t: &Tok| t.is_id("rootProject") || t.is_id("getRootProject");
    let any = |test: &dyn Fn(&Tok) -> bool| toks.iter().any(test);
    step(toks.len());
    if !any(&is_root) {
        return false;
    }
    let named = |t: &Tok| t.kind == Kind::Str && t.text == word;
    if any(&named) && any(&|t| t.is_id("setProperty")) {
        return true;
    }
    toks.iter().enumerate().any(|(i, t)| {
        let sets = t.is_id(word) && v.p(i + 1, '=') && !v.p(i + 2, '=');
        if !(sets || t.is_id(setter) && v.p(i + 1, '(')) {
            return false;
        }
        let value = super::gradle::command(toks, m, i + 1 + usize::from(sets), MAX_ARGS);
        value.iter().any(is_root)
    })
}

pub(super) fn of_source(src: &str, kotlin: bool, max_nesting: usize) -> Source {
    let toks = lex(src, kotlin, max_nesting);
    let m = matching(&toks);
    let starts = defines(&toks, kotlin);
    let adds = |toks: &[Tok], m: &[usize]| {
        rule::first_unread(toks, m, kotlin, rule::Of::Source).is_some()
            || !applies(toks, m, kotlin).is_empty()
    };
    // Each has the code up to the next one. A bracket or a quote without its
    // partner can put the code of one into another.
    let whole = rule::pairs(&toks, &m);
    let ends = starts.iter().skip(1).map(|d| d.0).chain([toks.len()]);
    let mut defines = Vec::new();
    for ((start, class, name), end) in starts.iter().zip(ends) {
        step(1);
        let part = toks.get(*start..end).unwrap_or(&[]);
        let m = matching(part);
        let plugins = plugins(part, &m).into_iter().map(|(_, _, n)| n);
        defines.push(Definition {
            name: name.clone(),
            class: *class,
            nested: nested(part),
            adds: adds(part, &m),
            plugins: plugins.collect(),
            words: words(part, &m, kotlin),
        });
    }
    let v = rule::View {
        toks: &toks,
        m: &m,
        kotlin,
    };
    let of_settings = toks.iter().any(|t| {
        let words = ["ProjectDescriptor", "Settings", "settings"];
        words.iter().any(|w| t.is_id(w))
    });
    let moves = of_settings && (0..toks.len()).any(|i| super::gradle::sets_folder(&v, i));
    let first = starts.first().map_or(toks.len(), |d| d.0);
    let before = toks.get(..first).unwrap_or(&[]);
    Source {
        adds: match whole {
            true => adds(before, &matching(before)),
            false => adds(&toks, &m),
        },
        defines,
        publishes: toks.iter().any(|t| t.is_id("MavenPublication")),
        hands_group: hands(&toks, &m, "group", "setGroup"),
        hands_version: hands(&toks, &m, "version", "setVersion"),
        sets: super::gradle::sets_of_code(&v),
        catalogs: toks.iter().any(|t| {
            [
                "VersionCatalogBuilder",
                "dependencyResolutionManagement",
                "getDependencyResolutionManagement",
            ]
            .iter()
            .any(|w| t.is_id(w))
        }),
        values: rule::Values::of_others(&v, false),
        moves,
    }
}

/// The names of the classes inside the braces of `toks`.
fn nested(toks: &[Tok]) -> Vec<String> {
    let mut depth = 0usize;
    let mut out = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        step(1);
        depth += usize::from(t.is_p('{'));
        depth = depth.saturating_sub(usize::from(t.is_p('}')));
        let class = ["class", "object", "interface"].iter().any(|w| t.is_id(w));
        let name = toks.get(i + 1).filter(|n| n.kind == Kind::Ident);
        out.extend(name.filter(|_| class && depth > 0).map(|n| n.text.clone()));
    }
    out
}

/// Where the classes and objects of a source file, its functions and its
/// Kotlin properties outside of them start, whether it is a class, and the
/// name. A property that is only a literal has no code, and no name here.
fn defines(toks: &[Tok], kotlin: bool) -> Vec<(usize, bool, Option<String>)> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    // Around the parameters of a class or a function.
    let mut round = 0usize;
    for (i, t) in toks.iter().enumerate() {
        step(1);
        if t.is_p('{') {
            depth += 1;
        } else if t.is_p('}') {
            depth = depth.saturating_sub(1);
        }
        round += usize::from(t.is_p('('));
        round = round.saturating_sub(usize::from(t.is_p(')')));
        if depth > 0 || round > 0 {
            continue;
        }
        if kotlin && (t.is_id("val") || t.is_id("var")) {
            out.push((i, false, property(toks, i)));
            continue;
        }
        let class = ["class", "object", "interface"].iter().any(|w| t.is_id(w));
        let name = if class {
            // `X::class`, `T.class` of an annotation.
            let of = i.checked_sub(1).and_then(|k| toks.get(k));
            toks.get(i + 1)
                .filter(|_| !of.is_some_and(|b| b.is_p(':') || b.is_p('.')))
        } else if t.is_id("fun") {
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
            out.push((i, class, Some(n.text.clone())));
        }
    }
    out
}

/// Most tokens of the type and the name of a property that are looked at.
const MAX_PROPERTY: usize = 64;

/// The name of the Kotlin property that is declared at `i`:
/// `val <T> List<T>.name: Type get() = ...`. `None` for a plain literal.
fn property(toks: &[Tok], i: usize) -> Option<String> {
    let mut name = None;
    let mut angle = 0usize;
    let mut k = i + 1;
    while let Some(t) = toks.get(k).filter(|_| k < i + MAX_PROPERTY) {
        step(1);
        let ends = [':', '=', '{', ';'].iter().any(|&c| t.is_p(c)) || t.is_id("by");
        if angle == 0 && (ends || (t.is_id("get") && name.is_some())) {
            break;
        }
        angle += usize::from(t.is_p('<'));
        angle = angle.saturating_sub(usize::from(t.is_p('>')));
        if angle == 0 && t.kind == Kind::Ident {
            name = Some(t.text.clone());
        }
        k += 1;
    }
    // `= "x"`, also behind a type of one word.
    if toks.get(k).is_some_and(|t| t.is_p(':')) && toks.get(k + 2).is_some_and(|t| t.is_p('=')) {
        k += 2;
    }
    let value = toks
        .get(k + 1)
        .filter(|_| toks.get(k).is_some_and(|t| t.is_p('=')));
    let literal = value.is_some_and(|t| match t.kind {
        Kind::Str => !t.text.contains("${"),
        Kind::Num => true,
        _ => false,
    });
    let alone = toks.get(k + 2).is_none_or(|n| {
        let accessor = n.is_id("get") || n.is_id("set");
        value.is_some_and(|t| n.line > t.line) && !accessor && !n.is_p('.')
    });
    name.filter(|_| !(literal && alone))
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
    use super::super::gradle::{ScriptKind, reach_of};
    use super::*;

    fn script(src: &str, kotlin: bool) -> Reach {
        reach_of(src, kotlin, ScriptKind::Build)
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
        assert_eq!(reach_of(block, false, ScriptKind::Settings).adds, Some(1));
        assert!(of_source(block, true, 64).adds);
        let of = of_source(
            &format!("fun f() {{ {block} }}\nval p get() = 1\n"),
            true,
            64,
        );
        assert!(!of.adds && of.defines[0].adds && !of.defines[1].adds);
    }

    #[test]
    fn the_names_of_a_source_are_found() {
        let kotlin = "class P : Plugin<Project> { override fun apply(t: Project) {} }\nfun Project.addCommon() {}\n";
        let names = |src: &str, kotlin| -> Vec<String> {
            let defines = of_source(src, kotlin, 64).defines.into_iter();
            defines
                .flat_map(|d| d.name.into_iter().chain(d.nested))
                .collect()
        };
        assert_eq!(names(kotlin, true), ["P", "addCommon"]);
        let groovy = "class C { static void common(h) { return make(h) } }";
        assert_eq!(names(groovy, false), ["C"]);
        let inner = "class C { class D { } }\nfun f(x: Any) = x::class\nval S = \"a\"\n";
        assert_eq!(names(inner, true), ["C", "D", "f"]);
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
            "dependencies { ",
            "{ a, ",
            "for ( ",
            "a.b.c = ",
            "implementation 'g:$x:1'; ",
        ] {
            let steps = |n: usize| {
                let src = part.repeat(n);
                let of = steps_of(|| {
                    let reach = script(&src, true);
                    let source = of_source(&src, true, 64);
                    let toks = lex(&src, true, 64);
                    let m = matching(&toks);
                    let ids = registered(&toks, &m);
                    assert!(reach.applies.len() + source.defines.len() + ids.len() <= 8 * n);
                });
                (of, lex(&src, true, 64).len() as u64)
            };
            let ((one, toks), (two, _)) = (steps(800), steps(1600));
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

    /// A script that applies one of these is not noted for it.
    #[test]
    fn the_plugins_of_gradle_come_from_outside() {
        let all = "antlr application assembler assembler-lang base build-announcements \
                    build-dashboard build-init c c-lang checkstyle codenarc cpp cpp-application \
                    cpp-lang cpp-library cpp-unit-test cunit distribution ear eclipse eclipse-wtp \
                    google-test groovy groovy-base groovy-gradle-plugin help-tasks idea ivy-publish \
                    jacoco jacoco-report-aggregation java java-base java-gradle-plugin java-library \
                    java-library-distribution java-platform java-test-fixtures jvm-ecosystem \
                    jvm-test-suite jvm-toolchains kotlin-dsl kotlin-dsl-base \
                    kotlin-dsl-precompiled-script-plugins maven maven-publish pmd project-report \
                    project-reports publishing reporting-base scala scala-base signing \
                    swift-application swift-library test-report-aggregation test-suite-base \
                    version-catalog visual-studio war windows-resources wrapper xcode xctest";
        for id in all.split_whitespace() {
            assert!(is_core_plugin(id), "{id}");
        }
        assert!(!is_core_plugin("more"));
    }

    #[test]
    fn every_form_of_a_plugin_is_found() {
        let id = |s: &str| Named::Id(s.into());
        let alias = |c: Option<&str>, s: &str| Named::Alias(c.map(Into::into), s.into());
        let class = |s: &str| Named::Class(s.into());
        for (src, want) in [
            ("apply plugin: 'a.b'", vec![id("a.b")]),
            ("apply(plugin = \"a.b\")", vec![id("a.b")]),
            ("project.getPluginManager().apply(\"a.b\")", vec![id("a.b")]),
            ("getPlugins().apply(\"a.b\")", vec![id("a.b")]),
            (
                "getPluginManager().apply(Left::class.java)",
                vec![class("Left")],
            ),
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
            ("apply plugin: org.ex.MyPlugin", vec![class("MyPlugin")]),
            ("apply<MyPlugin>()", vec![class("MyPlugin")]),
            ("apply<org.ex.K1>()", vec![class("K1")]),
            ("apply { plugin<MyPlugin>() }", vec![class("MyPlugin")]),
            ("apply type: MyPlugin", vec![class("MyPlugin")]),
            ("apply<MyPlugin> { }", vec![]),
            ("x.apply<MyPlugin>(y)", vec![]),
            (
                "plugins.apply(MyPlugin::class.java)",
                vec![class("MyPlugin")],
            ),
            // No plugin.
            ("apply from: 'a.gradle'", vec![]),
            ("override fun apply(target: Project) {}", vec![]),
            ("public void apply(Project project) {}", vec![]),
            ("copy.apply(action)", vec![]),
            ("id(\"x\").apply(false)", vec![]),
            ("plugins { id(\"x\").apply(false) }", vec![]),
            ("apply { it.plugin 'a' }", vec![id("a")]),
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
