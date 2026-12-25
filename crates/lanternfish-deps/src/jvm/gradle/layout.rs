//! Which folder is which project.
//!
//! `include 'a:b'` makes the projects `:a` and `:a:b`, each in a folder of its
//! name below that of its parent, and `project(':a').projectDir = file('x')`
//! moves one. Statements of these two forms are followed in their order. The
//! folder is taken from the statement only when all of it is read
//! ([`folder`]). One that need not run says which project a folder is for all
//! the same, and so does one with a variable in both names
//! (`project(":a-$x").projectDir = file("b/a-$x")`): the project can then be
//! in several folders. A function that does both with the folder that it is
//! called with is followed too ([`Helper`]). A settings script is code, though, and can move its
//! projects in any other way: with a name that it computes, by a function, in
//! a loop over all. Then it is not known which project a script is for
//! ([`Placed`]), so a value that another project can give it is not certain,
//! and the settings are noted as not read in full.

use std::collections::{HashMap, HashSet};

use super::helper::Helper;
use super::names::Renames;
use super::rule::{View, assigns};
use super::unread::Files;
use super::{Gradle, Kind, Tok, call_args, dirname, join, logical_end, under, values};
use crate::jvm::normalize_path;
use crate::parser::ups;
use crate::work::step;

/// How well the project of a script is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Placed {
    /// It has this path.
    Known,
    /// It is some project of this build.
    Below,
    /// It can be one of another build too.
    Lost,
}

/// What a settings script says of the folders of its projects.
#[derive(Debug, Clone, Default)]
pub(super) struct Layout {
    /// By path: the folder, from that of the settings, or each that it can
    /// have.
    dirs: HashMap<String, Vec<String>>,
    /// The paths among these that a statement gives a folder which need not
    /// run.
    maybe: HashSet<String>,
    /// Path and folder with the same variable in both.
    both: Vec<(Template, Template)>,
    /// What an `include` names that is not a plain string: by its text around
    /// a variable, or anything.
    includes: Vec<Template>,
    include_any: bool,
    /// The folders that projects were moved to.
    moved: Vec<String>,
    /// The first line that may move projects in a way that is not read.
    pub(super) unread: Option<u32>,
    /// Those that such a line names, when each does.
    named: HashSet<String>,
    any: bool,
    /// Such a line can lead out of the folder of the settings.
    out: bool,
    /// The first line that may give projects other names in a way that is not
    /// read ([`names`]).
    pub(super) renames: Option<u32>,
}

/// Most folders that are kept for one project, and most templates of one
/// script.
const MAX_FOLDERS: usize = 8;
const MAX_TEMPLATES: usize = 32;

/// A string with one variable in it: what is before and behind that.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Template {
    before: String,
    name: String,
    behind: String,
}

impl Template {
    fn of(s: &str) -> Option<Self> {
        let (before, rest) = s.split_once('$')?;
        let (name, behind) = match rest.strip_prefix('{') {
            Some(r) => r.split_once('}')?,
            None => {
                let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_'));
                rest.split_at(end.unwrap_or(rest.len()))
            }
        };
        let word = |c: char| c.is_alphanumeric() || c == '_';
        let ok = !name.is_empty() && name.chars().all(word) && !behind.contains('$');
        ok.then(|| Template {
            before: before.to_string(),
            name: name.to_string(),
            behind: behind.to_string(),
        })
    }

    /// What the variable is when the whole is `s`.
    fn value<'s>(&self, s: &'s str) -> Option<&'s str> {
        s.strip_prefix(self.before.as_str())?
            .strip_suffix(self.behind.as_str())
    }

    fn with(&self, value: &str) -> String {
        format!("{}{value}{}", self.before, self.behind)
    }
}

/// The folder that the whole expression `e` names, from that of the settings.
/// It can have one variable in it.
fn folder(e: &[Tok]) -> Option<String> {
    const TOP: &[&str] = &["rootDir", "settingsDir"];
    let p = |k: usize, c: char| e.get(k).is_some_and(|t| t.is_p(c));
    let id = |k: usize, w: &str| e.get(k).is_some_and(|t| t.is_id(w));
    let text = |k: usize| e.get(k).filter(|t| t.kind == Kind::Str);
    let plain = |s: &str| {
        let odd = ['\\', ':', super::ESCAPED_DOLLAR];
        let ok = !s.is_empty() && !s.contains(odd);
        (ok && (!s.contains('$') || Template::of(s).is_some())).then(|| s.to_string())
    };
    // `'$x'` is no template.
    let string = |t: &Tok| plain(&t.text).filter(|s| t.interp || !s.contains('$'));
    // `rootDir`, `rootProject.projectDir`, also of `settings`: what is behind.
    let top = |k: usize| {
        let k = k + 2 * usize::from(id(k, "settings") && p(k + 1, '.'));
        if TOP.iter().any(|w| id(k, w)) {
            return Some(k + 1);
        }
        let root = id(k, "rootProject") && p(k + 1, '.') && id(k + 2, "projectDir");
        root.then_some(k + 3)
    };
    // `"$rootDir/x"`.
    let below = |t: &Tok| {
        let s = t.text.strip_prefix('$').filter(|_| t.interp)?;
        let s = TOP
            .iter()
            .chain(&["rootProject.projectDir"])
            .find_map(|w| {
                let braced = s.strip_prefix('{').and_then(|s| s.strip_prefix(w));
                let braced = braced.and_then(|s| s.strip_prefix('}'));
                braced.or_else(|| s.strip_prefix(w))
            })?;
        plain(s.strip_prefix('/')?)
    };
    let new = usize::from(id(0, "new"));
    let file = id(new, "File");
    if (file || (new == 0 && id(0, "file"))) && p(new + 1, '(') {
        // `file("x")`, `file("$rootDir/x")`, `File("$rootDir/x")`.
        if let Some(t) = text(new + 2) {
            let ends = p(new + 3, ')') && e.len() == new + 4;
            let own = || string(t).filter(|s| !file && !s.starts_with('/'));
            return below(t).or_else(own).filter(|_| ends);
        }
        // `new File(rootDir, "x")`.
        let k = top(new + 2).filter(|&k| file && p(k, ','))?;
        let ends = p(k + 2, ')') && e.len() == k + 3;
        return string(text(k + 1)?).filter(|_| ends);
    }
    // `rootDir.resolve("x")`.
    if let Some(k) = top(0) {
        let ends = p(k, '.') && id(k + 1, "resolve") && p(k + 2, '(') && p(k + 4, ')');
        let s = string(text(k + 3)?).filter(|s| !s.starts_with('/'));
        return s.filter(|_| ends && e.len() == k + 5);
    }
    // `"$rootDir/x" as File`.
    let ends = id(1, "as") && id(2, "File") && e.len() == 3;
    below(text(0)?).filter(|_| ends)
}

/// The path that `s` names from the root.
fn path_of(s: &str) -> String {
    format!(":{}", s.trim_start_matches(':'))
}

impl Layout {
    pub(super) fn of(v: &View<'_>) -> Self {
        let mut out = Layout::default();
        out.dirs.insert(":".into(), vec![String::new()]);
        // `def rootDir = ...`, `def file(x)`: other things than those of Gradle.
        let own = |i: usize| {
            let names = ["file", "rootDir", "settingsDir", "rootProject"];
            names.iter().any(|w| v.id(i, w)) && v.defined_here(i) && !v.id(i - 1, "new")
        };
        let strange = (1..v.toks.len()).any(own);
        let renames = Renames::of(v);
        out.renames = renames.unread;
        // One of a project that has another name then makes another one.
        let helper = Helper::of(v).filter(|_| !strange && !renames.any);
        let mut open = 0usize;
        let mut branch = 0usize;
        let mut done = 0usize;
        // A `return` at the top: the rest need not run.
        let mut left = false;
        for (i, t) in v.toks.iter().enumerate() {
            step(1);
            if t.is_p('{') {
                open += 1;
            } else if t.is_p('}') {
                open = open.saturating_sub(1);
            }
            if i >= branch {
                branch = values::branch_end(v, i).unwrap_or(branch);
            }
            left |= t.is_id("return");
            if i < done || t.kind == Kind::Punct {
                continue;
            }
            let own = i == 0 || !v.p(i - 1, '.') || v.id(i.wrapping_sub(2), "settings");
            if own && (t.is_id("include") || t.is_id("includeFlat")) {
                let args = call_args(v.toks, v.m, i).map_or_else(Vec::new, |a| a.0);
                for a in &args {
                    match a.as_slice() {
                        [s] if s.kind == Kind::Str && !(s.interp && s.text.contains('$')) => {
                            out.include(&s.text, t.is_id("includeFlat"));
                        }
                        [s] if out.includes.len() < MAX_TEMPLATES
                            && let Some(of) = Template::of(&path_of(&s.text)) =>
                        {
                            out.includes.push(of);
                        }
                        _ => out.include_any = true,
                    }
                }
                out.include_any |= args.is_empty();
                continue;
            }
            let always = open == 0 && i >= branch && !left;
            if let Some(end) = helper.as_ref().and_then(|h| h.skip(i)) {
                done = end;
                continue;
            }
            if let Some((name, dir)) = helper.as_ref().and_then(|h| h.call(v, i)) {
                out.include(name, false);
                if !out.place(path_of(name), dir.to_string(), always) {
                    out.unread.get_or_insert(t.line);
                    out.named.insert(path_of(name));
                }
                continue;
            }
            if own
                && !strange
                && (v.begins(i) || v.after_head(i.wrapping_sub(1)))
                && let Some((path, dir, end)) = moves(v, i)
                && out.place(path, dir, always)
            {
                done = end;
                continue;
            }
            if sets_folder(v, i) {
                out.unread.get_or_insert(t.line);
                match named(v, i) {
                    Some(path) => {
                        out.named.insert(path);
                    }
                    None => out.any = true,
                }
            }
        }
        out.out = out.unread.is_some()
            && v.toks.iter().any(|t| {
                step(1);
                let up = ["getParentFile", "parentFile", "resolveSibling"];
                (t.kind == Kind::Str && t.text.contains(".."))
                    || (t.kind == Kind::Ident && up.contains(&t.text.as_str()))
            });
        out
    }

    /// Something else that a build runs with its settings may move projects.
    pub(super) fn add_unread(&mut self) {
        self.any = true;
        self.out = true;
        self.unread.get_or_insert(0);
    }

    fn include(&mut self, text: &str, flat: bool) {
        let path = path_of(text);
        if flat {
            let dir = format!("../{}", path.trim_start_matches(':'));
            self.dirs.entry(path).or_insert_with(|| vec![dir]);
            return;
        }
        let mut at = String::new();
        let mut dirs = vec![String::new()];
        for name in path.split(':').skip(1).filter(|n| !n.is_empty()) {
            step(dirs.len());
            at = format!("{at}:{name}");
            let of = |dir: &String| match dir.is_empty() {
                true => name.to_string(),
                false => format!("{dir}/{name}"),
            };
            let own = || dirs.iter().map(of).collect();
            dirs = self.dirs.entry(at.clone()).or_insert_with(own).clone();
        }
    }

    /// Give the project `path` the folder `dir`; `always`: the statement runs
    /// whatever happens. Whether that is understood.
    fn place(&mut self, path: String, dir: String, always: bool) -> bool {
        match (Template::of(&path), Template::of(&dir)) {
            (None, None) => {
                self.moved.push(dir.clone());
                if always {
                    self.dirs.insert(path, vec![dir]);
                    return true;
                }
                let all = self.dirs.entry(path.clone()).or_default();
                self.maybe.insert(path);
                if all.len() < MAX_FOLDERS && !all.contains(&dir) {
                    all.push(dir);
                    return true;
                }
                all.contains(&dir)
            }
            (Some(p), Some(d))
                if p.name == d.name
                    && normalize_path(&dir).as_deref() == Some(dir.as_str())
                    && self.both.len() < MAX_TEMPLATES =>
            {
                self.both.push((p, d));
                true
            }
            _ => false,
        }
    }

    /// The paths of the projects that a template puts in the folder `dir`,
    /// which is from that of the settings.
    fn by_template(&self, dir: &str) -> impl Iterator<Item = String> {
        self.both.iter().filter_map(move |(p, d)| {
            step(1);
            let value = d.value(dir).filter(|v| !v.contains(['/', ':']))?;
            Some(p.with(value))
        })
    }

    /// Whether some `include` that is not a plain string can name `path`, or a
    /// template can move it.
    fn can_be(&self, path: &str) -> bool {
        step(self.includes.len() + self.both.len());
        self.include_any || self.includes.iter().any(|t| t.value(path).is_some())
    }

    /// Whether another project than the one that is written can have the
    /// path `path`.
    fn unsure(&self, path: &str) -> bool {
        self.any || self.named.contains(path)
    }
}

/// The statement at `i`, when it moves a project to a folder that is read:
/// the path, the folder, and the end.
fn moves(v: &View<'_>, i: usize) -> Option<(String, String, usize)> {
    let i = i + 2 * usize::from(v.id(i, "settings") && v.p(i + 1, '.'));
    if !(v.id(i, "project") && v.p(i + 1, '(') && v.p(i + 3, ')') && v.p(i + 4, '.')) {
        return None;
    }
    let path = v.toks.get(i + 2).filter(|s| s.kind == Kind::Str)?;
    let computed = path.text.contains('$');
    if computed && !(path.interp && Template::of(&path.text).is_some()) {
        return None;
    }
    let (from, to, end) = if v.id(i + 5, "projectDir") && v.p(i + 6, '=') && assigns(v, i + 6) {
        let end = logical_end(v.toks, v.m, i + 7, false);
        (i + 7, end, end)
    } else if v.id(i + 5, "setProjectDir") && v.p(i + 6, '(') {
        let close = v.pair(i + 6)?;
        (i + 7, close, close + 1)
    } else {
        return None;
    };
    let dir = folder(v.toks.get(from..to)?)?;
    Some((path_of(&path.text), dir, end))
}

/// Whether the word at `i` may give a project a folder.
pub(in crate::jvm) fn sets_folder(v: &View<'_>, i: usize) -> bool {
    let Some(t) = v.toks.get(i) else { return false };
    let given = v.p(i + 1, '=') && assigns(v, i + 1);
    match (t.kind, t.text.as_str()) {
        (Kind::Ident, "setProjectDir") => true,
        // `def projectDir = `, and an argument of Kotlin.
        (Kind::Ident, "projectDir") => {
            let argument = v.kotlin && i > 0 && (v.p(i - 1, '(') || v.p(i - 1, ','));
            given && !v.defined_here(i) && !argument
        }
        // `setProperty("projectDir", x)`, `p["projectDir"] = x`.
        (Kind::Str, "projectDir") => true,
        // `p."$name" = x`.
        (Kind::Str, s) => t.interp && s.contains('$') && given && i > 0 && v.p(i - 1, '.'),
        _ => false,
    }
}

/// The path in `project(":x")` in front of the word at `i`.
fn named(v: &View<'_>, i: usize) -> Option<String> {
    let mut k = i.checked_sub(1).filter(|&k| v.p(k, '.'))?;
    while k > 0 && (v.p(k - 1, '?') || v.p(k - 1, '!')) {
        k -= 1;
    }
    let close = k.checked_sub(1).filter(|&c| v.p(c, ')'))?;
    let open = v.pair(close).filter(|&o| o + 2 == close && o > 0)?;
    let s = v.toks.get(open + 1).filter(|s| s.kind == Kind::Str)?;
    let of = ["findProject", "project"].iter().any(|w| v.id(open - 1, w));
    (of && !s.text.contains('$')).then(|| path_of(&s.text))
}

/// The projects that the settings of all builds make.
#[derive(Default)]
pub(super) struct Layouts {
    /// By folder: the build root and the path of each project there.
    at: HashMap<String, Vec<(String, String)>>,
    /// The folders that a project was moved to.
    moved: HashSet<String>,
    /// The builds that may have a project outside of their folder.
    out: Vec<String>,
}

impl Gradle<'_> {
    /// Note in the layouts what else moves projects: a script that settings
    /// apply, a settings plugin, a class of the build logic.
    pub(super) fn moved_elsewhere(&mut self, files: &Files<'_>) {
        let mut roots: Vec<Option<String>> = Vec::new();
        for l in files.logic.iter().filter(|l| l.of.moves) {
            roots.push(self.serves(&format!("{}/src", l.dir)));
        }
        let moves = |l: &Layout| l.unread.is_some() || !l.moved.is_empty();
        self.run_by_settings(files, moves, &mut roots);
        let mut named: Vec<Option<String>> = Vec::new();
        self.run_by_settings(files, |l| l.renames.is_some(), &mut named);
        let all: Vec<(String, usize)> =
            self.settings.iter().map(|(r, s)| (r.clone(), *s)).collect();
        for (root, s) in all {
            step(roots.len() + named.len());
            let of =
                |all: &[Option<String>]| all.iter().any(|r| r.as_ref().is_none_or(|r| *r == root));
            let (moved, named) = (of(&roots), of(&named));
            let Some(sc) = self.scripts.get_mut(s) else {
                continue;
            };
            if moved {
                sc.facts.layout.add_unread();
            }
            if named {
                sc.facts.layout.renames.get_or_insert(0);
            }
        }
    }

    /// Add to `roots` the builds that run another script than their settings
    /// with them whose layout is as `test` says.
    fn run_by_settings(
        &self,
        files: &Files<'_>,
        test: impl Fn(&Layout) -> bool,
        roots: &mut Vec<Option<String>>,
    ) {
        let plugins = files.settings_plugins.iter();
        for (path, _) in plugins.filter(|(_, f)| test(&f.layout)) {
            roots.push(self.serves(path));
        }
        if self.scripts.iter().any(|s| test(&s.facts.layout)) {
            let at = self.scripts.iter().enumerate();
            let at: HashMap<&str, usize> = at.map(|(i, s)| (s.file.path.as_str(), i)).collect();
            for (root, &s) in &self.settings {
                let mut seen = HashSet::from([s]);
                let mut open = vec![s];
                while let Some(s) = open.pop() {
                    let Some(sc) = self.scripts.get(s) else {
                        continue;
                    };
                    let path = sc.file.path.as_str();
                    if seen.len() > 1 && s != self.settings[root] && test(&sc.facts.layout) {
                        roots.push(Some(root.clone()));
                    }
                    let applies = files.reach.get(path).into_iter().flat_map(|r| &r.applies);
                    for (_, target) in applies {
                        step(1);
                        let to = super::given::target_of(&at, dirname(path), root, target);
                        open.extend(to.filter(|&t| seen.insert(t)));
                    }
                }
            }
        }
    }

    pub(super) fn layout(&self, root: &str) -> Option<&Layout> {
        Some(&self.settings_facts(root)?.layout)
    }

    pub(super) fn layouts(&self) -> Layouts {
        let mut out = Layouts::default();
        for root in self.settings.keys() {
            let Some(l) = self.layout(root) else { continue };
            let all = l.dirs.iter().filter(|(p, _)| *p != ":");
            for (path, dir) in all.flat_map(|(p, all)| all.iter().map(move |d| (p, d))) {
                step(1);
                if let Some(dir) = join(root, dir) {
                    let all = out.at.entry(dir).or_default();
                    all.push((root.clone(), path.clone()));
                }
            }
            let moved = l.moved.iter().filter_map(|d| join(root, d));
            out.moved.extend(moved);
            if l.out {
                out.out.push(root.clone());
            }
        }
        for all in out.at.values_mut() {
            all.sort();
            all.dedup();
        }
        out
    }

    /// The build root, the path when the settings say it, and how well both
    /// are known, of the project whose script is in `dir`.
    pub(super) fn place(&self, all: &Layouts, dir: &str) -> (String, Option<String>, Placed) {
        let near = self.build_root(dir);
        let mut here = all.at.get(dir).cloned().unwrap_or_default();
        let below = dir.strip_prefix(near.as_str()).unwrap_or(dir);
        let below = below.trim_start_matches('/');
        let usual = path_of(&below.replace('/', ":"));
        let layout = self.layout(&near);
        let by = layout.into_iter().flat_map(|l| l.by_template(below));
        here.extend(by.map(|p| (near.clone(), p)));
        here.sort();
        here.dedup();
        // What need not run leaves the folder to the project that has it
        // without that.
        let usual_too = |path: &str| {
            let open = |l: &Layout| {
                let sure = l.dirs.contains_key(path) && !l.maybe.contains(path);
                !sure && *path != usual && l.can_be(&usual)
            };
            layout.is_some_and(open)
        };
        let unsure = |root: &str, path: &str| self.layout(root).is_some_and(|l| l.unsure(path));
        // The root project of a build.
        if self.settings.contains_key(dir) {
            let other = here.iter().any(|(r, _)| r != dir) || unsure(dir, ":");
            // One whose root itself can be in any folder has none that is
            // known, but the script of the settings' folder is its usual one.
            let lost = other && (!here.is_empty() || self.names_root(dir));
            let placed = if lost { Placed::Lost } else { Placed::Known };
            return (near, None, placed);
        }
        let mut roots: Vec<&str> = here.iter().map(|(r, _)| r.as_str()).collect();
        roots.dedup();
        match (roots.as_slice(), here.as_slice()) {
            ([root], [(_, path)]) => {
                let placed = match unsure(root, path) || usual_too(path) {
                    true => Placed::Below,
                    false => Placed::Known,
                };
                (root.to_string(), Some(path.clone()), placed)
            }
            ([root], [(_, path), ..]) => (root.to_string(), Some(path.clone()), Placed::Below),
            ([_, ..], _) => (near, None, Placed::Lost),
            ([], _) => {
                let own = self.layout(&near).is_some_and(|l| l.unread.is_some());
                // The project of a folder below one that was moved is one of
                // the project there, or none.
                let moved = ups(dir).skip(1).any(|d| all.moved.contains(d));
                let mut outs = all.out.iter();
                let away = !self.settings.contains_key(&near)
                    && outs.any(|r| {
                        step(1);
                        !under(dir, r)
                    });
                // The project that has the usual path of this folder is in
                // another one.
                let taken = layout.is_some_and(|l| {
                    let mut both = l.both.iter();
                    l.dirs.contains_key(&usual) || both.any(|(p, _)| p.value(&usual).is_some())
                });
                let placed = match (away, own || moved || taken) {
                    (true, _) => Placed::Lost,
                    (false, true) => Placed::Below,
                    (false, false) => Placed::Known,
                };
                (near, None, placed)
            }
        }
    }

    fn names_root(&self, root: &str) -> bool {
        self.layout(root).is_some_and(|l| l.named.contains(":"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jvm::gradle::{lex, matching};

    #[test]
    fn a_folder_is_read_from_a_whole_expression_only() {
        for (kotlin, e, want) in [
            (false, "file('x')", Some("x")),
            (false, "file('../x/y')", Some("../x/y")),
            (false, "file(\"$rootDir/x\")", Some("x")),
            (false, "file(\"${rootDir}/x\")", Some("x")),
            (false, "file(\"$settingsDir/x\")", Some("x")),
            (false, "file(\"${rootProject.projectDir}/x\")", Some("x")),
            (false, "new File(rootDir, 'x')", Some("x")),
            (false, "new File(settingsDir, \"x/y\")", Some("x/y")),
            (false, "new File(rootProject.projectDir, 'x')", Some("x")),
            (false, "new File(settings.rootDir, 'x')", Some("x")),
            (false, "new File(\"$rootDir/x\")", Some("x")),
            (false, "\"$rootDir/x\" as File", Some("x")),
            (true, "File(rootDir, \"x\")", Some("x")),
            (true, "rootDir.resolve(\"x\")", Some("x")),
            (true, "settingsDir.resolve(\"x\")", Some("x")),
            (true, "file(\"x\")", Some("x")),
            // The folder that Gradle runs in counts.
            (false, "new File('x')", None),
            (false, "'x' as File", None),
            (false, "file(d)", None),
            (false, "file('x' + 'y')", None),
            // One variable.
            (false, "file(\"$d/x\")", Some("$d/x")),
            (false, "file(\"$rootDir/$d\")", Some("$d")),
            (false, "new File(rootDir, \"x-${d}\")", Some("x-${d}")),
            (false, "file(\"$d/$e\")", None),
            (false, "file(\"x/${it.name}\")", None),
            (false, "file('x$d')", None),
            (false, "file('$rootDir/x')", None),
            (false, "file(\"$rootDirs/x\")", Some("$rootDirs/x")),
            (false, "file(\"${rootDir.parent}/x\")", None),
            (false, "file('x').parentFile", None),
            (false, "file(true ? 'x' : 'y')", None),
            (false, "file('/x')", None),
            (false, "file('C:/x')", None),
            (false, "file('x\\\\y')", None),
            (false, "file('')", None),
            (false, "new File(d, 'x')", None),
            (false, "new File(rootDir.parentFile, 'x')", None),
            (false, "new File(new File(rootDir, 'x'), 'y')", None),
            (true, "rootDir.resolve(\"/x\")", None),
            (true, "rootDir.resolve(\"x\").resolve(\"y\")", None),
            (true, "rootDir.parentFile", None),
            (false, "rootDir", None),
        ] {
            let toks = lex(e, kotlin, 64);
            assert_eq!(folder(&toks).as_deref(), want, "{e}");
        }
    }

    #[test]
    fn a_template_has_one_variable() {
        for (s, want) in [
            ("a$b", Some(("a", "b", ""))),
            ("a-${b}-c", Some(("a-", "b", "-c"))),
            ("$b/c", Some(("", "b", "/c"))),
            ("a", None),
            ("$a$b", None),
            ("${a.b}", None),
            ("a$", None),
            ("${a", None),
        ] {
            let of = Template::of(s);
            let of = of.as_ref();
            let of = of.map(|t| (t.before.as_str(), t.name.as_str(), t.behind.as_str()));
            assert_eq!(of, want, "{s}");
        }
    }

    #[test]
    fn a_layout_follows_the_order_of_the_statements() {
        let of = |s: &str| {
            let toks = lex(s, false, 64);
            let m = matching(&toks);
            let v = View {
                toks: &toks,
                m: &m,
                kotlin: false,
            };
            Layout::of(&v)
        };
        for (s, path, want) in [
            ("include 'a'", ":a", "a"),
            ("include 'a:b'", ":a:b", "a/b"),
            ("include 'a:b'", ":a", "a"),
            ("includeFlat 'a'", ":a", "../a"),
            (
                "include 'a'\nproject(':a').projectDir = file('x')",
                ":a",
                "x",
            ),
            (
                "include 'a'\nproject(':a').setProjectDir(file('x'))",
                ":a",
                "x",
            ),
            (
                "include 'a'\nproject('a').projectDir = file('x')",
                ":a",
                "x",
            ),
            (
                "include 'a'\nif (x) project(':a').projectDir = file('x')",
                ":a",
                "a x",
            ),
            (
                "include 'a'\nif (x) { project(':a').projectDir = file('x') } else { project(':a').projectDir = file('y') }",
                ":a",
                "a x y",
            ),
            (
                "include 'a'\nif (x) return\nproject(':a').projectDir = file('x')\ninclude 'a:b'",
                ":a:b",
                "a/b x/b",
            ),
            (
                "include 'a'\nif (x) project(':a').projectDir = file('x')\nproject(':a').projectDir = file('y')",
                ":a",
                "y",
            ),
            // A child has the folder of its parent from when it is included.
            (
                "include 'a', 'a:b'\nproject(':a').projectDir = file('x')",
                ":a:b",
                "a/b",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file('x')\ninclude 'a:b'",
                ":a:b",
                "x/b",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file('x')\nproject(':a').projectDir = file('y')",
                ":a",
                "y",
            ),
        ] {
            let l = of(s);
            assert_eq!(
                l.dirs.get(path).map(|d| d.join(" ")).as_deref(),
                Some(want),
                "{s}"
            );
            assert_eq!(l.unread, None, "{s}");
        }
        for (s, named) in [
            (
                "def rootDir = f()\nproject(':a').projectDir = new File(rootDir, 'x')",
                true,
            ),
            (
                "def file(x) { f(x) }\nproject(':a').projectDir = file('x')",
                true,
            ),
            ("project(\":a$n\").projectDir = file(\"x$m\")", false),
            ("project(\":a$n\").projectDir = file(\"../x$n\")", false),
            ("project(\":a$n\").projectDir = file(\"x//$n\")", false),
            ("project(\":a$n$n\").projectDir = file(\"x$n\")", false),
            ("project(':a').projectDir = file(d)", true),
            ("findProject(':a')?.projectDir = file('x')", true),
            ("project(':a')\n.projectDir = f()", true),
            ("def p = project(':a')\np.projectDir = file('x')", false),
            ("project(':a').with { projectDir = file('x') }", false),
            ("project(\":$n\").projectDir = file('x')", false),
            (
                "rootProject.children.each { it.projectDir = file('x') }",
                false,
            ),
            (
                "rootProject.children.each { it.setProjectDir(file('x')) }",
                false,
            ),
            ("p.setProperty('projectDir', file('x'))", false),
            ("p['projectDir'] = file('x')", false),
            ("p.\"$k\" = file('x')", false),
            (
                "rootProject.children.each(this::f)\ndef f(p) { p.projectDir = file('x') }",
                false,
            ),
        ] {
            let l = of(s);
            assert!(l.unread.is_some(), "{s}");
            assert_eq!((l.named.contains(":a"), l.any), (named, !named), "{s}");
        }
        for s in [
            "println rootProject.projectDir",
            "def projectDir = file('x')",
            "if (p.projectDir == file('x')) { }",
            "new File(rootProject.projectDir, 'x').exists()",
        ] {
            assert_eq!(of(s).unread, None, "{s}");
        }
    }

    /// A function that makes a project from its folder.
    #[test]
    fn a_function_for_projects_is_followed_when_all_of_it_is_read() {
        let of = |s: &str| {
            let toks = lex(s, true, 64);
            let m = matching(&toks);
            let v = View {
                toks: &toks,
                m: &m,
                kotlin: true,
            };
            Layout::of(&v)
        };
        let after = "fun module(path: String) {\n val name = path.substringAfterLast(\"/\")\n include(name)\n project(\":$name\").projectDir = file(path)\n}\n";
        let index = "fun module(path: String) {\n val i = path.lastIndexOf(\"/\")\n val name = path.substring(i + 1)\n include(name)\n project(\":${name}\").projectDir = file(path)\n}\n";
        for (calls, path, want) in [
            ("module(\"a\")", ":a", "a"),
            ("module(\"x/a\")", ":a", "x/a"),
            ("module(\"x/y/a\")", ":a", "x/y/a"),
            ("module(\"x/a\"); module(\"y/b\")", ":a", "x/a"),
            ("module(\"x/a\")\nmodule(\"y/a\")", ":a", "y/a"),
            ("if (q) {\n module(\"x/a\")\n}", ":a", "a x/a"),
            ("if (q) module(\"x/a\")", ":a", "a x/a"),
            ("fun g() {\n module(\"x/a\")\n}", ":a", "a x/a"),
        ] {
            for f in [after, index] {
                for s in [format!("{f}{calls}\n"), format!("{calls}\n{f}")] {
                    let l = of(&s);
                    let dirs = l.dirs.get(path).map(|d| d.join(" "));
                    assert_eq!(dirs.as_deref(), Some(want), "{s}");
                    assert_eq!(
                        (l.unread, l.any, l.include_any),
                        (None, false, false),
                        "{s}"
                    );
                }
            }
        }
        // Two folders with the same last part are one project: the last counts.
        let l = of(&format!(
            "{after}module(\"x/a\")\nmodule(\"y/a\")\nmodule(\"y/b\")\n"
        ));
        let mut all: Vec<_> = l
            .dirs
            .iter()
            .map(|(p, d)| (p.as_str(), d.join(" ")))
            .collect();
        all.sort();
        let want = [(":", ""), (":a", "y/a"), (":b", "y/b")];
        assert_eq!(all, want.map(|(p, d)| (p, d.to_string())));
        // The name of the root project is no part of it.
        let l = of(&format!(
            "rootProject.name = \"r\"\n{after}module(\"x/a\")\n"
        ));
        assert_eq!((l.unread, l.renames), (None, None));
        // Another function, or another use of it.
        let one = "module(\"x/a\")\n";
        let with = |from: &str, to: &str| {
            assert!(after.contains(from), "{from}");
            format!("{}{one}", after.replace(from, to))
        };
        for s in [
            with("(path: String)", "(path: String, b: Boolean = false)"),
            with("(path: String)", "(path: Any)"),
            with("AfterLast", "BeforeLast"),
            with("AfterLast", "After"),
            with("\"/\"", "\"-\""),
            with("include(name)", "include(path)"),
            with("include(name)", "include(\"x-$name\")"),
            with("include(name)", "if (name != \"a\") include(name)"),
            with("\":$name\"", "\":x$name\""),
            with("\":$name\"", "\":$path\""),
            with("file(path)", "file(name)"),
            with("file(path)", "file(\"z/$path\")"),
            with("file(path)", "file(path).parentFile"),
            with("file(path)\n", "file(path)\n println(name)\n"),
            with("fun module", "private fun module"),
            with("\n}\n", "\n}\nfun file(x: String) = f(x)\n"),
            with("\n}\n", "\n}\nfun include(x: String) = f(x)\n"),
            with("\n}\n", "\n}\nfun module(x: Int) { }\n"),
            // An `include` of the script itself, in each way to write it.
            with("\n}\n", "\n}\nfun Settings.include(x: String) = f(x)\n"),
            with("\n}\n", "\n}\nfun <T : Any> include(x: T) = f(x)\n"),
            with("\n}\n", "\n}\nfun a.b.C<D?>.project(x: String) = f(x)\n"),
            with("\n}\n", "\n}\nval include = { x: String -> f(x) }\n"),
            with("\n}\n", "\n}\nval project: (String) -> P = f()\n"),
            format!("import a.b.include\n{after}{one}"),
            format!("import a.b.include as c\n{after}{one}"),
            // The names of Gradle's own functions for its own.
            after.replace("path", "file") + one,
            after.replace("path", "project") + one,
            after.replace("path", "include") + one,
            after.replace("name", "file") + one,
            after.replace("name", "include") + one,
            index
                .replace("val i ", "val file ")
                .replace("(i ", "(file ")
                + one,
            // Projects that get another name.
            format!("{after}{one}project(\":a\").name = \"b\"\n"),
            format!("{after}{one}project(\":a\").setName(\"b\")\n"),
            format!("{after}{one}findProject(\":a\")?.name = \"b\"\n"),
            format!("{after}{one}for (p in rootProject.children) p.name = \"b\"\n"),
            format!("rootProject.children.forEach {{ it.name = \"b\" }}\n{after}{one}"),
            // A call that is a part of an expression, or of another statement.
            format!("{after}{one}val x = module(\"y/b\")\n"),
            format!("{after}{one}println(module(\"y/b\"))\n"),
            format!("{after}{one}q && module(\"y/b\") == Unit\n"),
            format!("{after}{one}module(\"y/b\") + x\n"),
            format!("{after}{one}module(\"y/b\") ?: x\n"),
            format!("{after}{one}module(\"y/b\").let {{ }}\n"),
            format!("{after}{one}x.module(\"y/b\")\n"),
            index.replace("i + 1", "i + 2") + one,
            index.replace("substring(i", "substring(j") + one,
            index.replace("val i", "val name") + one,
            index
                .replace("val i ", "val name ")
                .replace("(i ", "(name ")
                + one,
            format!("object O {{\n{after}}}\n{one}"),
            format!("{after}module(d)\n"),
            format!("{after}module(\"x/$d\")\n"),
            format!("{after}module(\"../a\" + d)\n"),
            format!("{after}module(\"../a\")\n"),
            format!("{after}module(\"/a\")\n"),
            format!("{after}module(\"x/\")\n"),
            format!("{after}module(\"x:a\")\n"),
            format!("{after}module(\"x/a\").also {{ }}\n"),
            format!("{after}listOf(\"x/a\").forEach(::module)\n"),
            format!("{after}for (d in all) module(d)\n"),
            format!("{after}{one}println(\"${{module(\"b\")}}\")\n"),
            format!("{after}{one}module(d)\n"),
        ] {
            let l = of(&s);
            assert!(l.unread.is_some() && l.any, "{s}");
        }
        // Groovy has no types to go by.
        let toks = lex(after, false, 64);
        let m = matching(&toks);
        let v = View {
            toks: &toks,
            m: &m,
            kotlin: false,
        };
        assert!(Layout::of(&v).unread.is_some());
        // More folders for one project than are kept.
        let more: String = (0..=MAX_FOLDERS)
            .map(|k| format!("if (q) module(\"x{k}/a\")\n"))
            .collect();
        let l = of(&format!("{after}{more}"));
        assert!(l.unread.is_some() && l.named.contains(":a"));
    }
}
