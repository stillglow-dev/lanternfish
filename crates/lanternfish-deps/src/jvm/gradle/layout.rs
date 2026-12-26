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
    /// The paths that only a statement includes which need not run.
    gated_in: HashSet<String>,
    /// By path: the first line that names the project in an `include`, or
    /// gives it a folder.
    lines: HashMap<String, u32>,
    /// The folders that projects were moved to.
    moved: Vec<String>,
    /// The first line that may move projects in a way that is not read.
    pub(super) unread: Option<u32>,
    /// The first line that gives a project a folder and is behind a branch
    /// or a `return`.
    pub(super) gated: Option<u32>,
    /// Those that such a line names, when each does.
    named: HashSet<String>,
    any: bool,
    /// Such a line can lead out of the folder of the settings.
    out: bool,
    /// The first line that may give projects other names in a way that is not
    /// read ([`names`]).
    pub(super) renames: Option<u32>,
    /// The projects that have one below them.
    parents: HashSet<String>,
    /// It gives projects other names, in whatever way.
    names: bool,
}

/// Most folders that are kept for one project, and most templates of one
/// script.
const MAX_FOLDERS: usize = 8;
const MAX_TEMPLATES: usize = 32;

/// How far into the block of a loop an `include` of its variable is read.
const MAX_BODY: usize = 256;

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
        out.names = renames.any;
        // One of a project that has another name then makes another one.
        let helper = Helper::of(v).filter(|_| !strange && !renames.any);
        // For each block that is open: whether it is that of a branch, or in
        // one.
        let mut open: Vec<bool> = Vec::new();
        // Where each of them starts.
        let mut starts: Vec<usize> = Vec::new();
        let mut branch = 0usize;
        let mut done = 0usize;
        // A `return` at the top: the rest need not run.
        let mut left = false;
        for (i, t) in v.toks.iter().enumerate() {
            step(1);
            if t.is_p('{') {
                let b = i.wrapping_sub(1);
                let own = v.id(b, "else") || v.p(b, ')') && v.after_head(b);
                open.push(own || open.last() == Some(&true));
                starts.push(i);
            } else if t.is_p('}') {
                open.pop();
                starts.pop();
            }
            if i >= branch {
                branch = values::branch_end(v, i).unwrap_or(branch);
            }
            left |= t.is_id("return");
            if i < done || t.kind == Kind::Punct {
                continue;
            }
            let own = i == 0 || !v.p(i - 1, '.') || v.id(i.wrapping_sub(2), "settings");
            let gated = i < branch || left || open.last() == Some(&true);
            if own && (t.is_id("include") || t.is_id("includeFlat")) {
                let args = call_args(v.toks, v.m, i).map_or_else(Vec::new, |a| a.0);
                let flat = t.is_id("includeFlat");
                for a in &args {
                    if let Some(all) = listed(v, i, a, starts.last().copied()) {
                        // A loop over a list that is not empty runs.
                        let outer = open.len().checked_sub(2).and_then(|k| open.get(k));
                        let by_loop = starts.last().is_some_and(|&b| runs_loop(v, b));
                        let gated =
                            gated && (!by_loop || i < branch || left || outer == Some(&true));
                        for path in all {
                            step(1);
                            out.include(path, flat, gated, t.line);
                        }
                        continue;
                    }
                    match a.as_slice() {
                        [s] if is_plain(s) => out.include(&s.text, flat, gated, s.line),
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
            let always = open.is_empty() && !gated;
            if let Some(end) = helper.as_ref().and_then(|h| h.skip(i)) {
                done = end;
                continue;
            }
            if let Some((name, dir)) = helper.as_ref().and_then(|h| h.call(v, i)) {
                out.include(name, false, gated, t.line);
                if !out.place(path_of(name), dir.to_string(), always, t.line) {
                    out.unread.get_or_insert(t.line);
                    out.named.insert(path_of(name));
                }
                continue;
            }
            if own
                && !strange
                && (v.begins(i) || v.after_head(i.wrapping_sub(1)))
                && let Some((path, dir, end)) = moves(v, i)
                && out.place(path, dir, always, t.line)
            {
                if gated {
                    out.gated.get_or_insert(t.line);
                }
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

    /// `gated`: the statement need not run.
    fn include(&mut self, text: &str, flat: bool, gated: bool, line: u32) {
        let path = path_of(text);
        self.lines.entry(path.clone()).or_insert(line);
        if flat {
            if !gated {
                self.parents.insert(":".into());
            }
            let dir = format!("../{}", path.trim_start_matches(':'));
            self.note_gated(&path, gated);
            self.dirs.entry(path).or_insert_with(|| vec![dir]);
            return;
        }
        let mut at = String::new();
        let mut dirs = vec![String::new()];
        for name in path.split(':').skip(1).filter(|n| !n.is_empty()) {
            step(dirs.len());
            // One that only a statement includes which need not run may not be
            // there.
            if !gated {
                self.parents.insert(if at.is_empty() {
                    ":".into()
                } else {
                    at.clone()
                });
            }
            at = format!("{at}:{name}");
            let of = |dir: &String| match dir.is_empty() {
                true => name.to_string(),
                false => format!("{dir}/{name}"),
            };
            let own = || dirs.iter().map(of).collect();
            self.note_gated(&at, gated);
            dirs = self.dirs.entry(at.clone()).or_insert_with(own).clone();
        }
    }

    /// Whether a statement names the project `path`.
    pub(super) fn has(&self, path: &str) -> bool {
        self.dirs.contains_key(path)
    }

    /// Whether every project that the settings can have is among
    /// [`Self::sure_paths`].
    pub(super) fn names_all(&self) -> bool {
        let read = self.unread.is_none() && self.renames.is_none();
        read && !self.include_any && self.includes.is_empty() && self.maybe.is_empty()
    }

    /// The projects that a statement names which always runs, but for those that
    /// another one can move.
    pub(super) fn sure_paths(&self) -> impl Iterator<Item = &str> {
        let all = self.dirs.keys().filter(|p| {
            step(1);
            !self.gated_in.contains(*p) && !self.unsure(p)
        });
        let mut all: Vec<&str> = all.map(String::as_str).collect();
        all.sort_unstable();
        all.into_iter()
    }

    /// Whether a statement that always runs names a project below `path`.
    pub(super) fn has_below(&self, path: &str) -> bool {
        self.parents.contains(path)
    }

    fn note_gated(&mut self, path: &str, gated: bool) {
        if !gated {
            self.gated_in.remove(path);
        } else if !self.dirs.contains_key(path) {
            self.gated_in.insert(path.to_string());
        }
    }

    /// Give the project `path` the folder `dir`; `always`: the statement runs
    /// whatever happens. Whether that is understood.
    fn place(&mut self, path: String, dir: String, always: bool, line: u32) -> bool {
        match (Template::of(&path), Template::of(&dir)) {
            (None, None) => {
                self.moved.push(dir.clone());
                self.lines.entry(path.clone()).or_insert(line);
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

    /// The folders, from that of the settings, that the project `path` can
    /// have by what is read, and whether it is the first of them for sure.
    /// `None`: no statement names it.
    fn folders(&self, path: &str) -> Option<(Vec<String>, bool)> {
        let usual = || path.trim_start_matches(':').replace(':', "/");
        step(1 + self.both.len());
        let by = self.both.iter().filter_map(|(p, d)| {
            let value = p.value(path).filter(|v| !v.contains(['/', ':']))?;
            Some(d.with(value))
        });
        let by: Vec<String> = by.collect();
        let own = self.dirs.get(path);
        if own.is_none() && by.is_empty() {
            return None;
        }
        let maybe = own.is_none() || self.maybe.contains(path);
        let mut all = own.cloned().unwrap_or_default();
        if maybe {
            all.push(usual());
        }
        all.extend(by);
        let mut seen = HashSet::new();
        all.retain(|d| seen.insert(d.clone()));
        let sure = all.len() == 1 && !self.unsure(path);
        Some((all, sure))
    }

    /// Every folder that a project can have which a statement names, from
    /// that of the settings, with the line.
    pub(super) fn places(&self) -> impl Iterator<Item = (String, u32)> {
        let mut all: Vec<(&str, u32)> = self.lines.iter().map(|(p, l)| (&p[..], *l)).collect();
        all.sort_unstable_by_key(|&(path, line)| (line, path));
        all.into_iter().flat_map(|(path, line)| {
            let dirs = self.folders(path).map_or_else(Vec::new, |f| f.0);
            dirs.into_iter().map(move |d| (d, line))
        })
    }

    /// Whether there can be projects, or folders of them, that
    /// [`Self::places`] does not have.
    pub(super) fn has_more(&self) -> bool {
        self.include_any || !self.includes.is_empty() || self.unread.is_some()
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

/// Whether `t` is a string without a variable.
pub(super) fn is_plain(t: &Tok) -> bool {
    t.kind == Kind::Str && !(t.interp && t.text.contains('$'))
}

/// The strings of a list, `'a', 'b'`, when it has nothing else.
fn strings(toks: &[Tok]) -> Option<Vec<&str>> {
    step(toks.len());
    let mut out = Vec::new();
    for (k, t) in toks.iter().enumerate() {
        match k % 2 {
            0 if is_plain(t) => out.push(t.text.as_str()),
            1 if t.is_p(',') => {}
            _ => return None,
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Whether the block at `b` is that of a `for` that no branch is in front of.
fn runs_loop(v: &View<'_>, b: usize) -> bool {
    let open = b.checked_sub(1).filter(|&c| v.p(c, ')'));
    let head = open.and_then(|c| v.pair(c)).and_then(|o| o.checked_sub(1));
    head.is_some_and(|h| {
        let after = h > 0 && (v.p(h - 1, ')') || v.id(h - 1, "else") || v.id(h - 1, "do"));
        v.id(h, "for") && !after
    })
}

/// The paths that the argument `arg` of the `include` at `i` stands for, when
/// it is a list of plain strings, or the variable of a loop over one:
/// `['a', 'b'].each { include it }`, `for (n in ['a']) { include n }`,
/// `include(['a', 'b'] as String[])`. `block`: where the block around it
/// starts.
fn listed<'t>(
    v: &View<'t>,
    i: usize,
    arg: &'t [Tok],
    block: Option<usize>,
) -> Option<Vec<&'t str>> {
    // `*['a']`, `['a'] as String[]`.
    let from = usize::from(arg.first().is_some_and(|t| t.is_p('*')));
    if arg.get(from).is_some_and(|t| t.is_p('[')) {
        let end = arg.iter().position(|t| t.is_p(']'))?;
        let array = |t: &[Tok]| match t {
            [a, s, o, c] => a.is_id("as") && s.is_id("String") && o.is_p('[') && c.is_p(']'),
            _ => false,
        };
        let rest = arg.get(end + 1..)?;
        return strings(arg.get(from + 1..end)?).filter(|_| rest.is_empty() || array(rest));
    }
    let name = match arg {
        [t] if t.kind == Kind::Ident => t.text.as_str(),
        _ => return None,
    };
    // The list that ends at `close`, and nothing in front of it.
    let list = |close: usize, first: Option<usize>| {
        let open = v.pair(close).filter(|&o| o < close)?;
        let of = open.checked_sub(1).filter(|&k| v.id(k, "listOf"));
        let start = match (v.p(open, '['), of) {
            (true, _) if !v.kotlin => open,
            (_, Some(k)) if v.kotlin => k,
            _ => return None,
        };
        let begins = first.map_or_else(|| v.begins(start), |f| f == start);
        strings(v.toks.get(open + 1..close)?).filter(|_| begins)
    };
    // `for (n in LIST)`, whose brackets close at `close`.
    let by_for = |close: usize| {
        let open = v.pair(close).filter(|&o| o < close && o > 0)?;
        let head = v.id(open - 1, "for") && v.id(open + 1, name) && v.id(open + 2, "in");
        list(close.checked_sub(1)?, Some(open + 3)).filter(|_| head)
    };
    // `for (n in LIST) include n`.
    if i > 0 && v.p(i - 1, ')') {
        return by_for(i - 1);
    }
    let b = block.filter(|b| i - b <= MAX_BODY)?;
    // The variable can be given another value.
    let changes = (b..i).any(|k| {
        step(1);
        let sign = (v.p(k + 1, '+') || v.p(k + 1, '-')) && !v.p(k + 2, '>');
        v.id(k, name) && (v.p(k + 1, '=') || sign)
    });
    if changes || b == 0 {
        return None;
    }
    if v.p(b - 1, ')') {
        return by_for(b - 1);
    }
    let each = b > 2 && (v.id(b - 1, "each") || v.id(b - 1, "forEach")) && v.p(b - 2, '.');
    let arrow = |k: usize| v.p(k, '-') && v.p(k + 1, '>');
    let bound = match name {
        // `{ include it }`, without names of its own.
        "it" => !(b + 1..i).any(arrow),
        _ => v.id(b + 1, name) && arrow(b + 2),
    };
    if each && bound {
        list(b - 3, None)
    } else {
        None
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
    /// Those that may have one in any folder below theirs.
    unread: HashSet<String>,
    /// The folders of included builds: what is in one is not of a build
    /// further up, unless that names it.
    own: HashSet<String>,
}

/// The builds of a folder with a build script. A build can stand in a folder
/// of another one, and then the script there is one of both.
pub(super) struct Place {
    /// The build that it is taken for.
    pub(super) root: String,
    /// The path, when the settings say it.
    pub(super) path: Option<String>,
    /// How well both are known.
    pub(super) placed: Placed,
    /// The other builds that can have a project there; `None`: any.
    pub(super) others: Vec<Option<String>>,
}

/// Most builds that are kept for one folder.
pub(super) const MAX_BUILDS: usize = 4;

/// Where the project of a path is.
#[derive(Debug, Default)]
pub(super) struct At {
    /// Its folder.
    pub(super) dir: String,
    /// What has a script there.
    pub(super) project: Option<usize>,
    /// The folders that it can have in the place of `dir`, which then is a
    /// guess; `None`: any.
    pub(super) other: Option<Vec<String>>,
    /// `dir` is a guess.
    pub(super) loose: bool,
}

impl Gradle<'_> {
    /// Where the project `path` of the build `root` is.
    pub(super) fn at_path(&self, root: &str, path: &str) -> At {
        let by_path = self.by_path.get(&(root.to_string(), path.to_string()));
        let usual = || join(root, &path.trim_start_matches(':').replace(':', "/"));
        let of = self.layout(root).filter(|_| path != ":");
        let Some((all, sure)) = of.and_then(|l| l.folders(path)) else {
            let project = by_path.copied();
            let dir = project.and_then(|p| self.projects.get(p));
            return At {
                dir: dir.map_or_else(|| usual().unwrap_or_default(), |p| p.dir.clone()),
                project,
                ..At::default()
            };
        };
        // With more it can be any.
        let more = (all.len() > MAX_FOLDERS).then_some(None);
        let all = all.iter().map(|d| join(root, d));
        let all: Vec<Option<String>> = all.take(MAX_FOLDERS).chain(more).collect();
        let first = all.first().cloned().flatten();
        let project = first.as_ref().and_then(|d| self.root_of.get(d)).copied();
        // A script of another build, or one that several projects can have.
        let own = project.and_then(|p| self.projects.get(p));
        let own = own.is_none_or(|p| p.root == root && p.placed == Placed::Known);
        At {
            loose: !sure || !own || first.is_none(),
            dir: first.unwrap_or_default(),
            project,
            other: all.into_iter().collect(),
        }
    }

    /// The folders of the projects of the build `root`, as far as statements
    /// name them.
    pub(super) fn folders_of<'g>(&'g self, root: &'g str) -> impl Iterator<Item = String> + 'g {
        let all = self.layout(root).into_iter();
        let all = all.flat_map(|l| l.dirs.values().flatten().chain(&l.moved));
        all.filter_map(move |d| {
            step(1);
            join(root, d)
        })
    }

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
        // What another script than the settings does to names is not followed.
        self.run_by_settings(files, |l| l.names, &mut named);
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
                    if s != self.settings[root] && test(&sc.facts.layout) {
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
        let mut out = Layouts {
            own: self.included.iter().cloned().collect(),
            ..Layouts::default()
        };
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
            if l.unread.is_some() {
                out.unread.insert(root.clone());
            }
        }
        for all in out.at.values_mut() {
            all.sort();
            all.dedup();
        }
        out
    }

    /// The builds further up that can have a project in `dir` by an `include`
    /// that is not read, and the nearest one when it is one of these.
    fn may_include(&self, all: &Layouts, dir: &str) -> Vec<String> {
        let mut out = Vec::new();
        for up in ups(dir) {
            step(1);
            let rel = dir.strip_prefix(up).unwrap_or(dir);
            let usual = path_of(&rel.trim_start_matches('/').replace('/', ":"));
            if usual != ":" && self.layout(up).is_some_and(|l| l.can_be(&usual)) {
                out.push(up.to_string());
            }
            if all.own.contains(up) || super::basename(up) == "buildSrc" {
                break;
            }
        }
        out
    }

    /// Of which build the project whose script is in `dir` is.
    pub(super) fn place(&self, all: &Layouts, dir: &str) -> Place {
        let may = self.may_include(all, dir);
        let (root, path, placed) = self.place_in(all, dir, &may);
        // A project of a build further up can have been moved here.
        let up = self.build_root(dir);
        let apart = up != root && self.apart(all, dir, &up) == Some(&root);
        let near = if apart { root.clone() } else { up };
        let above = ups(&near).skip(1).filter(|d| all.unread.contains(*d));
        let above: Vec<&str> = match apart || self.settings.contains_key(&near) {
            true if !all.unread.is_empty() => above.collect(),
            _ => Vec::new(),
        };
        let placed = if above.is_empty() {
            placed
        } else {
            Placed::Lost
        };
        let named = all.at.get(dir).into_iter().flatten().map(|(r, _)| r);
        let far = all.out.iter().filter(|_| placed == Placed::Lost);
        let far = far.filter(|r| !under(dir, r)).take(MAX_BUILDS + 1);
        let named = named.chain(&may).chain(far).map(String::as_str);
        let named = named.chain(above).chain([near.as_str()]);
        let mut others: Vec<Option<String>> = Vec::new();
        for r in named.filter(|r| *r != root) {
            step(1);
            if others.len() >= MAX_BUILDS {
                others = vec![None];
                break;
            }
            if !others.iter().any(|o| o.as_deref() == Some(r)) {
                others.push(Some(r.to_string()));
            }
        }
        Place {
            root,
            path,
            placed,
            others,
        }
    }

    /// The build without a settings script that `dir` is in: `buildSrc` or an
    /// included one. `near`: the folder of the settings script that is the
    /// nearest one, or the top.
    fn apart<'d>(&self, all: &Layouts, dir: &'d str, near: &str) -> Option<&'d str> {
        ups(dir).take_while(|d| *d != near).find(|d| {
            step(1);
            all.own.contains(*d) || super::basename(d) == "buildSrc"
        })
    }

    /// The same, when no code that is not read moves a project out of the
    /// build of another one.
    /// `may`: see [`Self::may_include`].
    fn place_in(
        &self,
        all: &Layouts,
        dir: &str,
        may: &[String],
    ) -> (String, Option<String>, Placed) {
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
            let lost = !may.is_empty() || (other && (!here.is_empty() || self.names_root(dir)));
            let placed = if lost { Placed::Lost } else { Placed::Known };
            return (near, None, placed);
        }
        let mut roots: Vec<&str> = here.iter().map(|(r, _)| r.as_str()).collect();
        roots.dedup();
        // Another build can have it too.
        let first = roots.first().copied().unwrap_or(&near);
        if may.iter().any(|r| r != first) {
            let one = here.first().filter(|_| roots.len() == 1);
            let path = one.map(|(_, p)| p.clone());
            return (first.to_string(), path, Placed::Lost);
        }
        // The build that has it only when a statement runs which need not.
        let gated = |root: &str, path: &str| {
            root != near && (self.layout(root)).is_some_and(|l| l.gated_in.contains(path))
        };
        match (roots.as_slice(), here.as_slice()) {
            ([root], [(_, path)]) => {
                let below = unsure(root, path) || usual_too(path);
                let placed = match (gated(root, path), below) {
                    (true, _) => Placed::Lost,
                    (false, true) => Placed::Below,
                    (false, false) => Placed::Known,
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
                if let Some(apart) = self.apart(all, dir, &near) {
                    let placed = if away { Placed::Lost } else { Placed::Known };
                    return (apart.to_string(), None, placed);
                }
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
