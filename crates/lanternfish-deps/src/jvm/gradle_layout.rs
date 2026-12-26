//! Which projects the settings of a Gradle build make: their paths, their
//! names and their folders.
//!
//! `include ":a:b"` makes `:a` and `:a:b`, each in the folder of its name
//! below that of the one around it. `project(":a").name = "x"` gives it
//! another name and with it another path, but leaves the paths of those that
//! are below it. `project(":a").projectDir = file("x")` moves it, and only it.
//! The last part of a path always is the name of the project.
//!
//! Nothing is evaluated. A name or a folder that is not read leaves that of
//! the project open, and where it is not known which project is meant, those of
//! all of them.

use std::collections::{HashMap, HashSet};

use super::gradle::{ESCAPED_DOLLAR, Kind, NO_MATCH, Tok, call_args, logical_end, stmt_start};
use super::gradle_scripts::{chain_start, is_kept};
use super::join;

/// What a settings script says of its projects, in the order of the script.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Layout {
    steps: Vec<Step>,
    /// The name of the root project. `None`: the script gives it none.
    root: Option<Name>,
}

/// A name or a path; `None`: one that is not known.
type Name = Option<String>;

/// A folder, from that of the settings and then from the root of the snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Dir {
    Is(String),
    /// It is not known but for how it starts.
    Starts(String),
    /// One of these.
    Either(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Include(String),
    /// `includeFlat 'x'`: the folder beside that of the build.
    Beside(String),
    Name(String, Name),
    Dir(String, Dir),
    /// Each project whose path starts so can have another name.
    Names(String),
    /// Each of those can be in another folder, which starts so.
    Dirs(String, String),
}

/// One project of a build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Included {
    /// The path that it is included by.
    pub by: String,
    /// The path that it has. `None`: its name is not known.
    pub at: Name,
    /// Which one is around it: 0 for the root project, and else one more than
    /// its place.
    around: usize,
    pub dir: Dir,
}

/// The projects of a build.
#[derive(Debug, Clone, Default)]
pub(crate) struct Projects {
    pub all: Vec<Included>,
    /// By its path, and by the one that it is included by; `None`: there are
    /// several.
    of_path: HashMap<String, usize>,
    by: HashMap<String, Option<usize>>,
    /// By its folder; `None`: there are several in it.
    of_dir: HashMap<String, Option<usize>>,

    /// How the paths start of projects that can have other names, and that can
    /// be in other folders.
    named: Vec<String>,
    moved: Vec<String>,
    /// How folders start that any of them can be in.
    places: Vec<String>,
    /// The name of the root project; `None`: it has none, or it is not known.
    pub root: Name,
    /// The settings give the root project a name, but not one that is read.
    pub root_unread: bool,
}

/// Which project the script of a folder is of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Found<'a> {
    /// This one.
    One(&'a Included),
    /// The one that the folder names: nothing says otherwise.
    Folder,
    Unknown,
}

/// Most projects that are read from the settings of one build, and most
/// statements that are for several of them.
const MAX_INCLUDED: usize = 20_000;
const MAX_WIDE: usize = 256;

/// How far a chain and the line before a word are looked at.
const NEAR: usize = 64;

/// How each path and how each folder starts.
const ALL: &str = "";

/// Stands for a folder outside of the snapshot.
const OUTSIDE: &str = "\u{0}";

/// Words that declare a name of the script's own.
const DECLARES: &[&str] = &["def", "val", "var", "fun", "final", "String", "File"];

/// Names that must mean what Gradle has them mean: functions, and others.
const CALLS: &[&str] = &["include", "includeFlat", "project", "findProject", "file"];
const VALUES: &[&str] = &["rootProject", "rootDir", "settingsDir", "settings"];

/// Blocks of settings whose `name` is not that of a project.
const OF_OTHERS: &[&str] = &[
    "repositories",
    "pluginManagement",
    "dependencyResolutionManagement",
    "toolchainManagement",
    "buildCache",
    "gradleEnterprise",
    "develocity",
    "includeBuild",
    "plugins",
    "maven",
    "ivy",
    "versionCatalogs",
    "sourceControl",
    "buildscript",
];

/// Statements with a block that is no closure.
const STATEMENTS: &[&str] = &[
    "if", "else", "for", "while", "do", "when", "switch", "try", "catch", "finally",
];

/// Which project a name or a folder is given to.
enum Whose {
    Root,
    /// By its path.
    One(String),
    /// Some whose paths start so.
    Starts(String),
    Any,
    /// It is no project.
    None,
}

/// An open bracket.
struct Open {
    at: usize,
    /// It opens a block.
    block: bool,
    /// It is in a block that has names of something else.
    of_others: bool,
    /// How the paths start of the projects whose `children` it goes over.
    children: Option<String>,
}

struct Reader<'t> {
    toks: &'t [Tok],
    m: &'t [usize],
    kotlin: bool,
    /// The open brackets.
    open: Vec<Open>,
    /// What each block includes: where that opens, and the text as it stands
    /// without the first `:`.
    included: HashSet<(usize, &'t str)>,
    /// The blocks that something in them can leave.
    left: HashSet<usize>,
    /// Names that the script declares.
    declared: HashSet<&'t str>,
    /// For each token, whether a condition decides if it is run.
    sometimes: &'t [bool],
}

/// Read what a settings script says of its projects. `sometimes`: whether a
/// condition decides if a token is run.
pub(crate) fn layout(toks: &[Tok], m: &[usize], sometimes: &[bool], kotlin: bool) -> Layout {
    let mut out = Layout::default();
    let mut reader = Reader {
        toks,
        m,
        kotlin,
        open: Vec::new(),
        included: HashSet::new(),
        left: HashSet::new(),
        declared: (toks.windows(2))
            .filter(|w| DECLARES.contains(&w[0].text.as_str()) && w[1].kind == Kind::Ident)
            .map(|w| w[1].text.as_str())
            .collect(),
        sometimes,
    };
    for (i, t) in toks.iter().enumerate() {
        if ['(', '[', '{'].iter().any(|c| t.is_p(*c)) {
            reader.enter(i);
        } else if [')', ']', '}'].iter().any(|c| t.is_p(*c)) {
            if m.get(i).is_some_and(|o| *o != NO_MATCH) {
                reader.open.pop();
            }
        } else if t.kind == Kind::Ident {
            reader.word(i, &mut out);
        }
        if out.steps.len() > MAX_INCLUDED {
            out.open();
            break;
        }
    }
    out
}

impl Reader<'_> {
    fn tok(&self, k: usize) -> Option<&Tok> {
        self.toks.get(k)
    }

    fn is(&self, k: usize, c: char) -> bool {
        self.tok(k).is_some_and(|t| t.is_p(c))
    }

    /// Read what the bracket at `i` opens.
    fn enter(&mut self, i: usize) {
        let block = self.is(i, '{');
        let around = self.open.last();
        let mut open = Open {
            at: i,
            block,
            of_others: around.is_some_and(|o| o.of_others),
            children: around.and_then(|o| o.children.clone()),
        };
        if let Some(name) = self.callee(i).filter(|_| block) {
            let named = self.tok(name).map_or("", |t| t.text.as_str());
            open.of_others |= OF_OTHERS.contains(&named);
            let (start, _) = chain_start(self.toks, self.m, name);
            let chain = start..i.min(start + NEAR);
            open.children = self.of_children(chain).or(open.children);
        }
        self.open.push(open);
    }

    fn word(&mut self, i: usize, out: &mut Layout) {
        let toks = self.toks;
        let Some(t) = toks.get(i) else {
            return;
        };
        let before = i.checked_sub(1).and_then(|k| self.tok(k));
        let declared = before.is_some_and(|p| {
            p.line == t.line && p.kind == Kind::Ident && DECLARES.contains(&p.text.as_str())
        });
        // `def file = ...` leaves `file("x")` what it is, but for a closure.
        let called = self.is(i + 1, '(') || (self.is(i + 1, '=') && self.is(i + 2, '{'));
        let name = t.text.as_str();
        if declared && (VALUES.contains(&name) || (called && CALLS.contains(&name))) {
            out.open();
            return;
        }
        match t.text.as_str() {
            call @ ("include" | "includeFlat") => {
                let Some((args, _)) = call_args(self.toks, self.m, i) else {
                    return;
                };
                if let Some(block) = self.block() {
                    let last = args.iter().map(Vec::len).sum::<usize>() + args.len() + 2;
                    let texts = toks.iter().skip(i + 1).take(last);
                    let texts = texts.filter(|t| t.kind == Kind::Str);
                    let texts = texts.map(|t| t.text.trim_start_matches(':'));
                    self.included.extend(texts.map(|text| (block, text)));
                }
                for text in args.iter().filter_map(|a| literal(a)) {
                    let text = text.trim_matches(':').to_string();
                    if text.is_empty() || text.contains('*') {
                        continue;
                    }
                    out.steps.push(if call == "include" {
                        Step::Include(format!(":{text}"))
                    } else {
                        Step::Beside(text)
                    });
                }
            }
            "return" | "break" | "continue" | "throw" => {
                let blocks = self.open.iter().rev().filter(|o| o.block);
                self.left.extend(blocks.take(NEAR).map(|o| o.at));
            }
            "name" | "projectDir" => {
                // Neither `name == "x"` nor `name =~ /x/`.
                let assigned = self.is(i + 1, '=') && !self.is(i + 2, '=') && !self.is(i + 2, '~');
                if !assigned || declared || self.is_an_argument(i) {
                    return;
                }
                let end = logical_end(self.toks, self.m, i + 2, true);
                let value = self.toks.get(i + 2..end).unwrap_or_default();
                self.gives(i, t.text == "name", value, out);
            }
            "setName" | "setProjectDir" => {
                if let Some((args, _)) = call_args(self.toks, self.m, i) {
                    let value = args.first().map_or(&[][..], Vec::as_slice);
                    self.gives(i, t.text == "setName", value, out);
                }
            }
            _ => {}
        }
    }

    /// Whether the word at `i` names an argument: `maven(name = "x")`.
    fn is_an_argument(&self, i: usize) -> bool {
        let starts = i
            .checked_sub(1)
            .is_some_and(|k| self.is(k, '(') || self.is(k, ','));
        starts && self.open.last().is_some_and(|o| self.is(o.at, '('))
    }

    fn gives(&self, i: usize, a_name: bool, value: &[Tok], out: &mut Layout) {
        let (start, _) = chain_start(self.toks, self.m, i);
        let whose = if start == i {
            self.of_the_block(i)
        } else {
            self.named(start, i)
        };
        // `findProject(":a")?.name = ...` is so wherever there is one. Behind the
        // condition that it is included by it is so for certain.
        let maybe = self.sometimes.get(start).copied().unwrap_or(true);
        let maybe = maybe && !self.is_included_here(start, i);
        let name = literal(value).map(str::to_string).filter(|_| !maybe);
        let dir = || match folder(value) {
            // It can be in the one that it was in, too.
            Some(Dir::Is(dir)) if maybe => Dir::Either(vec![dir]),
            Some(dir) if !maybe => dir,
            _ => Dir::Starts(ALL.to_string()),
        };
        let all = ALL.to_string();
        out.steps.push(match (whose, a_name) {
            (Whose::None, _) => return,
            (Whose::Root, true) => {
                out.root = Some(name);
                return;
            }
            // Those of all the others move with it.
            (Whose::Root, false) => Step::Dirs(all.clone(), all),
            (Whose::One(path), true) => Step::Name(path, name),
            (Whose::One(path), false) => Step::Dir(path, dir()),
            (Whose::Starts(path), true) => Step::Names(path),
            (Whose::Starts(path), false) => Step::Dirs(
                path,
                match folder(value) {
                    Some(Dir::Is(dir) | Dir::Starts(dir)) => dir,
                    _ => all,
                },
            ),
            (Whose::Any, true) => {
                out.root = Some(None);
                Step::Names(all)
            }
            (Whose::Any, false) => Step::Dirs(all.clone(), all),
        });
    }

    /// The innermost block that is open.
    fn block(&self) -> Option<usize> {
        self.open.iter().rev().find(|o| o.block).map(|o| o.at)
    }

    /// Whether the project that the statement from `start` on names is included
    /// in the same block, `include ":a"` before `project(":a").name = "x"`, and
    /// nothing in it leaves out one of them alone.
    fn is_included_here(&self, start: usize, end: usize) -> bool {
        let Some(block) = self.block() else {
            return false;
        };
        let named = self.toks.get(start..end).unwrap_or_default();
        let mut near = named.iter().take(NEAR);
        let Some(path) = near.find(|t| t.kind == Kind::Str) else {
            return false;
        };
        let path = path.text.trim_start_matches(':');
        self.included.contains(&(block, path))
            && stmt_start(self.toks, start)
            && !self.left.contains(&block)
            && self.open.len() < NEAR
    }

    /// The project that the chain from `start` to the name at `end` is, as in
    /// `settings.project(":a").name`.
    fn named(&self, start: usize, end: usize) -> Whose {
        let mut last = end.saturating_sub(1);
        while last > start && ['?', '!'].iter().any(|c| self.is(last - 1, *c)) {
            last -= 1;
        }
        let mut of = self.toks.get(start..last).unwrap_or_default();
        while let [first, dot, rest @ ..] = of
            && (first.is_id("settings") || first.is_id("this"))
            && dot.is_p('.')
        {
            of = rest;
        }
        match of {
            [root] if root.is_id("rootProject") => Whose::Root,
            [root, open, close]
                if root.is_id("getRootProject") && open.is_p('(') && close.is_p(')') =>
            {
                Whose::Root
            }
            [call, open, path @ .., close]
                if (call.is_id("project") || call.is_id("findProject"))
                    && open.is_p('(')
                    && close.is_p(')') =>
            {
                match literal(path) {
                    Some(":") => Whose::Root,
                    Some(path) if path.starts_with(':') => Whose::One(path.to_string()),
                    _ => match path.first().filter(|t| t.kind == Kind::Str) {
                        // `project(":a-$it")`: the root project is none of them.
                        Some(first) if first.text.starts_with(':') => {
                            Whose::Starts(before_value(first).to_string())
                        }
                        _ => Whose::Any,
                    },
                }
            }
            _ if self.open.last().is_some_and(|o| o.of_others) => Whose::None,
            _ => self.some_of(start),
        }
    }

    /// The project whose block is around the word at `i`:
    /// `project(":a").with { name = "x" }`.
    fn of_the_block(&self, i: usize) -> Whose {
        if self.open.last().is_some_and(|o| o.of_others) {
            return Whose::None;
        }
        // A variable of the script comes first in Groovy.
        let own = self
            .tok(i)
            .is_some_and(|t| self.declared.contains(t.text.as_str()));
        if own && !self.kotlin {
            return Whose::None;
        }
        let blocks = self.open.iter().rev().filter(|o| o.block);
        for block in blocks.map(|o| o.at).take(NEAR) {
            if is_kept(self.toks, self.m, block) {
                return Whose::Any;
            }
            let Some(name) = self.callee(block) else {
                return Whose::Any;
            };
            let text = self.tok(name).map_or("", |t| t.text.as_str());
            if STATEMENTS.contains(&text) {
                continue;
            }
            // `with(project(":a")) {`
            if ["with", "configure"].contains(&text)
                && let Some(close) = self.close(name + 1)
                && close > name + 2
            {
                return self.named(name + 2, close + 1);
            }
            let (start, _) = chain_start(self.toks, self.m, name);
            return if start == name {
                self.named(name, block + 1)
            } else {
                match text {
                    "with" | "apply" | "run" | "tap" => self.named(start, name),
                    _ => self.some_of(name),
                }
            };
        }
        // Of the script itself it is no project.
        Whose::None
    }

    /// The name of what the block at `open` is called on.
    fn callee(&self, open: usize) -> Option<usize> {
        let last = open.checked_sub(1)?;
        let name = if self.is(last, ')') {
            let start = self.m.get(last).copied().filter(|o| *o < last)?;
            start.checked_sub(1)?
        } else {
            last
        };
        self.tok(name)
            .filter(|t| t.kind == Kind::Ident)
            .map(|_| name)
    }

    fn close(&self, open: usize) -> Option<usize> {
        let close = self.m.get(open).copied().filter(|_| self.is(open, '('))?;
        (close != NO_MATCH && close > open).then_some(close)
    }

    /// The projects that a closure or a loop around the token at `i` goes over.
    fn some_of(&self, i: usize) -> Whose {
        let line = self.tok(i).map(|t| t.line);
        let near = (i.saturating_sub(NEAR)..i).find(|k| self.tok(*k).map(|t| t.line) == line);
        // `for (p in rootProject.children) p.name = "x"`
        let on_the_line = || self.of_children(near?..i);
        let around = self.open.last().and_then(|o| o.children.clone());
        match around.or_else(on_the_line) {
            Some(starts) => Whose::Starts(starts),
            None => Whose::Any,
        }
    }

    /// How the paths start of the projects whose `children` are named among
    /// these tokens.
    fn of_children(&self, mut among: std::ops::Range<usize>) -> Option<String> {
        let at = among.find(|k| self.tok(*k).is_some_and(|t| t.is_id("children")))?;
        let (start, _) = chain_start(self.toks, self.m, at);
        let all = ":".to_string();
        Some(match self.toks.get(start..at) {
            // `project(":a").children`
            Some([project, open, path, close, dot])
                if project.is_id("project")
                    && open.is_p('(')
                    && close.is_p(')')
                    && dot.is_p('.') =>
            {
                literal(std::slice::from_ref(path)).map_or(all, |path| format!("{path}:"))
            }
            _ => all,
        })
    }
}

/// The text where it is one with nothing to be filled in.
fn literal(value: &[Tok]) -> Option<&str> {
    let [one] = value else {
        return None;
    };
    let plain = one.kind == Kind::Str
        && !(one.interp && one.text.contains('$'))
        && !one.text.contains(ESCAPED_DOLLAR);
    plain.then_some(one.text.as_str())
}

/// A text as far as nothing is filled in.
fn before_value(text: &Tok) -> &str {
    let end = [ESCAPED_DOLLAR, '$'].map(|c| text.text.find(c).unwrap_or(text.text.len()));
    let [escaped, value] = end;
    text.text
        .get(..escaped.min(value))
        .unwrap_or(text.text.as_str())
}

/// The folder that an expression names, from that of the settings:
/// `file("x")`, `new File(rootDir, "x")`, `rootDir.resolve("x")`.
fn folder(value: &[Tok]) -> Option<Dir> {
    let is_root = |of: &[Tok]| match of {
        [one] => one.is_id("rootDir") || one.is_id("settingsDir"),
        [root, dot, dir] => root.is_id("rootProject") && dot.is_p('.') && dir.is_id("projectDir"),
        _ => false,
    };
    let text = match value {
        [new, rest @ ..] if new.is_id("new") => return folder(rest),
        // `"x" as File`
        [text, to, file] if to.is_id("as") && file.is_id("File") => text,
        [file, open, text, close]
            if (file.is_id("file") || file.is_id("File")) && open.is_p('(') && close.is_p(')') =>
        {
            text
        }
        [file, open, root @ .., comma, text, close]
            if file.is_id("File")
                && open.is_p('(')
                && is_root(root)
                && comma.is_p(',')
                && close.is_p(')') =>
        {
            text
        }
        [root @ .., dot, resolve, open, text, close]
            if is_root(root)
                && dot.is_p('.')
                && resolve.is_id("resolve")
                && open.is_p('(')
                && close.is_p(')') =>
        {
            text
        }
        _ => return None,
    };
    path_of(text)
}

/// The path that a text is, from the folder of the settings.
fn path_of(text: &Tok) -> Option<Dir> {
    if text.kind != Kind::Str {
        return None;
    }
    let mut path = text.text.as_str();
    if text.interp {
        const ROOTS: &[&str] = &[
            "$rootDir/",
            "${rootDir}/",
            "$settingsDir/",
            "${settingsDir}/",
            "${rootProject.projectDir}/",
        ];
        let below = ROOTS.iter().find_map(|root| path.strip_prefix(root));
        path = below.unwrap_or(path);
    }
    if path.starts_with(['/', '$']) || path.contains(['\\', ESCAPED_DOLLAR]) {
        return None;
    }
    Some(match path.split_once('$').filter(|_| text.interp) {
        // What is filled in can lead up again.
        Some((before, after)) if !after.contains("..") => Dir::Starts(before.to_string()),
        Some(_) => return None,
        None => Dir::Is(path.to_string()),
    })
}

/// The script that settings apply by `from`, from their folder.
pub(crate) fn script_of_settings(from: &[Tok]) -> Option<String> {
    let dir = match from {
        [one] => path_of(one),
        from => folder(from),
    };
    match dir? {
        Dir::Is(path) => Some(path),
        Dir::Starts(_) | Dir::Either(_) => None,
    }
}

impl Layout {
    /// Any project can have another name and be in another folder.
    fn open(&mut self) {
        self.steps.push(Step::Names(ALL.to_string()));
        let dirs = Step::Dirs(ALL.to_string(), ALL.to_string());
        self.steps.push(dirs);
    }

    /// The projects of the build whose settings are in the folder `root`.
    pub(crate) fn projects(&self, root: &str) -> Projects {
        let mut all: Vec<Included> = vec![Included {
            by: ":".to_string(),
            at: Some(":".to_string()),
            around: 0,
            dir: Dir::Is(root.to_string()),
        }];
        let mut by_path: HashMap<String, usize> = HashMap::from([(":".to_string(), 0)]);
        let mut out = Projects {
            root: self.root.clone().flatten(),
            root_unread: self.root == Some(None),
            ..Projects::default()
        };
        let whole = |dir: &str| {
            if dir.is_empty() {
                ALL.to_string()
            } else {
                below(root, dir)
            }
        };
        let mut wide = 0;
        // Whether the name of some project is not known.
        let mut unnamed = false;
        for step in &self.steps {
            wide += usize::from(matches!(step, Step::Names(_) | Step::Dirs(..)));
            if wide > MAX_WIDE {
                out.places.push(ALL.to_string());
                break;
            }
            let path = match step {
                Step::Beside(name) => format!(":{name}"),
                Step::Include(path) | Step::Name(path, _) | Step::Dir(path, _) => path.clone(),
                Step::Names(starts) => {
                    let of = all.iter_mut().skip(1);
                    of.filter(|one| one.may_start(starts))
                        .for_each(|one| one.at = None);
                    by_path.retain(|path, _| path == ":" || !path.starts_with(starts.as_str()));
                    out.named.push(starts.clone());
                    unnamed = true;
                    continue;
                }
                Step::Dirs(starts, dir) => {
                    let of = all.iter_mut().skip(1);
                    of.filter(|one| one.may_start(starts))
                        .for_each(|one| one.dir = Dir::Starts(whole(dir)));
                    out.moved.push(starts.clone());
                    out.places.push(whole(dir));
                    continue;
                }
            };
            let is_new = !by_path.contains_key(&path);
            // One that is only named is included in some way that is not read.
            let Some(of) = include(&path, &mut all, &mut by_path) else {
                out.places.push(ALL.to_string());
                break;
            };
            // It can be one whose name is not known.
            let changes = matches!(step, Step::Name(..) | Step::Dir(..));
            if is_new && changes && unnamed {
                out.named.push(ALL.to_string());
            }
            match step {
                Step::Beside(name) => {
                    if let Some(one) = all.get_mut(of).filter(|_| is_new) {
                        one.dir = Dir::Is(below(root, &format!("../{name}")));
                    }
                }
                Step::Name(_, name) => {
                    by_path.remove(&path);
                    // Below the path that the one around it has by now.
                    let around = all.get(of).and_then(|one| all.get(one.around));
                    let above = around.and_then(|one| one.at.clone());
                    let at = above
                        .zip(name.as_ref())
                        .map(|(above, name)| format!("{}:{name}", above.trim_end_matches(':')));
                    if let Some(at) = &at {
                        by_path.insert(at.clone(), of);
                    }
                    unnamed |= at.is_none();
                    if let Some(one) = all.get_mut(of) {
                        one.at = at;
                    }
                }
                Step::Dir(_, dir) => {
                    if let Some(one) = all.get_mut(of) {
                        one.dir = match dir {
                            Dir::Is(dir) => Dir::Is(below(root, dir)),
                            Dir::Starts(dir) => Dir::Starts(whole(dir)),
                            Dir::Either(dirs) => match &one.dir {
                                Dir::Starts(_) => Dir::Starts(ALL.to_string()),
                                Dir::Is(old) => Dir::Either(
                                    (dirs.iter().map(|dir| below(root, dir)))
                                        .chain([old.clone()])
                                        .collect(),
                                ),
                                Dir::Either(old) => Dir::Either(
                                    (dirs.iter().map(|dir| below(root, dir)))
                                        .chain(old.iter().cloned())
                                        .collect(),
                                ),
                            },
                        };
                    }
                }
                Step::Include(_) | Step::Names(_) | Step::Dirs(..) => {}
            }
        }
        for (i, one) in all.iter().enumerate() {
            match &one.dir {
                Dir::Is(dir) => {
                    // Two projects can have one folder.
                    let of = out.of_dir.entry(dir.clone());
                    of.and_modify(|of| *of = None).or_insert(Some(i));
                }
                Dir::Starts(dir) => out.places.push(dir.clone()),
                Dir::Either(dirs) => {
                    for dir in dirs {
                        out.of_dir.insert(dir.clone(), None);
                    }
                }
            }
        }
        all.remove(0);
        let paths = (all.iter().enumerate()).filter_map(|(i, one)| Some((one.at.clone()?, i)));
        out.of_path = paths.collect();
        for (i, one) in all.iter().enumerate() {
            let of = out.by.entry(one.by.clone());
            of.and_modify(|of| *of = None).or_insert(Some(i));
        }

        out.all = all;
        out
    }

    /// Whether it says more than which projects there are.
    pub(crate) fn changes(&self) -> bool {
        let includes = |s: &Step| matches!(s, Step::Include(_));
        self.root.is_some() || !self.steps.iter().all(includes)
    }

    /// What a script says that these settings apply. What it changes is not
    /// followed.
    pub(crate) fn applies(&mut self, other: Option<&Layout>) {
        match other {
            Some(other) if !other.changes() => self.steps.extend(other.steps.iter().cloned()),
            _ => {
                self.open();
                self.root = Some(None);
            }
        }
    }
}

impl Included {
    /// Whether its path can start so.
    fn may_start(&self, starts: &str) -> bool {
        self.at.as_ref().is_none_or(|at| at.starts_with(starts))
    }
}

/// The folder `dir` of the build at `root`.
fn below(root: &str, dir: &str) -> String {
    join(root, dir).unwrap_or(OUTSIDE.to_string())
}

/// The project at `path`, with all that are around it. `None`: too many.
fn include(
    path: &str,
    all: &mut Vec<Included>,
    by_path: &mut HashMap<String, usize>,
) -> Option<usize> {
    if let Some(known) = by_path.get(path) {
        return Some(*known);
    }
    let mut above = 0;
    let mut at = String::new();
    for part in path.split(':').filter(|p| !p.is_empty()) {
        at = format!("{at}:{part}");
        if let Some(known) = by_path.get(&at) {
            above = *known;
            continue;
        }
        if all.len() > MAX_INCLUDED {
            return None;
        }
        let dir = match all.get(above).map(|one| &one.dir) {
            Some(Dir::Is(dir)) if dir == OUTSIDE => Dir::Is(dir.clone()),
            Some(Dir::Is(dir)) => Dir::Is(below(dir, part)),
            Some(Dir::Starts(dir)) => Dir::Starts(dir.clone()),
            Some(Dir::Either(dirs)) => {
                Dir::Either(dirs.iter().map(|dir| below(dir, part)).collect())
            }
            None => Dir::Starts(ALL.to_string()),
        };
        all.push(Included {
            by: at.clone(),
            at: Some(at.clone()),
            around: above,
            dir,
        });
        above = all.len() - 1;
        by_path.insert(at.clone(), above);
    }
    Some(above)
}

impl Projects {
    /// The project whose folder is `dir`, which is `path` where nothing says
    /// otherwise.
    pub(crate) fn of(&self, dir: &str, path: &str) -> Found<'_> {
        if self.places.iter().any(|starts| dir.starts_with(starts)) {
            return Found::Unknown;
        }
        match self.of_dir.get(dir) {
            // The root project is the first of them.
            Some(Some(i)) => match i.checked_sub(1).and_then(|i| self.all.get(i)) {
                Some(one) if one.at.is_some() => Found::One(one),
                _ => Found::Unknown,
            },
            Some(None) => Found::Unknown,
            None => {
                let starts = |all: &[String]| all.iter().any(|s| path.starts_with(s.as_str()));
                let taken = self.by.contains_key(path) || self.of_path.contains_key(path);
                // One around it that is not in the folder of its path, or has
                // another name, takes those below along or leaves them behind.
                let ends = path.match_indices(':').map(|(end, _)| end);
                let around = ends.filter_map(|end| self.by.get(path.get(..end)?));
                let mut around = around.map(|of| of.and_then(|i| self.all.get(i)));
                let moved = around.any(|one| {
                    one.is_none_or(|one| {
                        one.at.as_ref() != Some(&one.by) || !self.is_in_place(one, dir, path)
                    })
                });
                if starts(&self.named) || starts(&self.moved) || taken || moved {
                    Found::Unknown
                } else {
                    Found::Folder
                }
            }
        }
    }

    /// Whether `one`, which is around `path`, is in the folder of that name
    /// around `dir`.
    fn is_in_place(&self, one: &Included, dir: &str, path: &str) -> bool {
        let more = path.len().checked_sub(one.by.len());
        let end = more.and_then(|more| dir.len().checked_sub(more));
        end.and_then(|end| dir.get(..end))
            .is_some_and(|dir| one.dir == Dir::Is(dir.to_string()))
    }

    /// Whether the project at `path` can be the one in the folder `dir`.
    pub(crate) fn can_be(&self, path: &str, dir: &str) -> bool {
        let one = self.of_path.get(path).and_then(|i| self.all.get(*i));
        !matches!(one, Some(Included { dir: Dir::Is(of), .. }) if of != dir)
    }

    /// What the script of the folder `dir` looks like the one of.
    pub(crate) fn guess(&self, dir: &str) -> Option<&Included> {
        let i = self.of_dir.get(dir).copied().flatten()?;
        self.all.get(i.checked_sub(1)?)
    }

    /// The project that is included by `path`, or `Some(None)` where there are
    /// several.
    fn included(&self, path: &str) -> Option<Option<&Included>> {
        let one = self.by.get(path)?;
        Some(one.and_then(|i| self.all.get(i)))
    }

    /// Whether the folder of the project at `path` is known, or no settings
    /// name it.
    pub(crate) fn is_placed(&self, path: &str) -> bool {
        let one = self.of_path.get(path).and_then(|i| self.all.get(*i));
        let one = one.map(Some).or_else(|| self.included(path));
        one.is_none_or(|one| one.is_some_and(|one| matches!(one.dir, Dir::Is(_))))
    }

    /// Whether a project surely has the path `at`, if there is one.
    pub(crate) fn is_a_path(&self, at: &str) -> bool {
        let other = || {
            self.included(at)
                .is_none_or(|one| one.is_some_and(|one| one.at.is_some()))
        };
        self.of_path.contains_key(at)
            || (other() && !self.named.iter().any(|starts| at.starts_with(starts)))
    }
}

#[cfg(test)]
mod tests {
    use super::super::gradle::{lex, matching};
    use super::super::gradle_rules::conditions;
    use super::*;

    fn projects(settings: &str, kotlin: bool) -> Projects {
        let toks = lex(settings, kotlin, 8);
        let m = matching(&toks);
        let sometimes = conditions(&toks, &m, kotlin);
        layout(&toks, &m, &sometimes, kotlin).projects("")
    }

    /// Path and folder of each project, `?` for what is not known.
    fn all(settings: &str, kotlin: bool) -> String {
        let of = projects(settings, kotlin).all;
        let texts = of.iter().map(|one| {
            let dir = match &one.dir {
                Dir::Is(dir) if dir == OUTSIDE => "outside".to_string(),
                Dir::Is(dir) => dir.clone(),
                Dir::Starts(dir) => format!("{dir}?"),
                Dir::Either(dirs) => dirs.join("|"),
            };
            format!("{}@{dir}", one.at.as_deref().unwrap_or("?"))
        });
        texts.collect::<Vec<_>>().join(" ")
    }

    /// The projects of a build. By Gradle 7.6, 8.14 and 9.2, as `gradle
    /// projects` has them.
    #[test]
    fn settings_say_which_projects_there_are() {
        for (settings, want) in [
            ("include 'a:b'", ":a@a :a:b@a/b"),
            ("include(':a:', 'c')", ":a@a :c@c"),
            // Those below it keep their paths.
            ("include 'a:b'\nproject(':a').name = 'z'", ":z@a :a:b@a/b"),
            (
                "include 'a:b'\nproject(':a').name = 'z'\nproject(':a:b').name = 'y'",
                ":z@a :z:y@a/b",
            ),
            (
                "include 'a'\nproject(':a').name = 'z'\ninclude 'z:q'",
                ":z@a :z:q@a/q",
            ),
            (
                "include 'a'\nproject(':a').name = 'z'\ninclude 'a'",
                ":z@a :a@a",
            ),
            // One that is moved leaves those there are where they are.
            (
                "include 'a:b'\nproject(':a').projectDir = file('x')",
                ":a@x :a:b@a/b",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file('x')\ninclude 'a:b'",
                ":a@x :a:b@x/b",
            ),
            (
                "include 'a'\nproject(':a').name = 'q'\nproject(':q').projectDir = file('x')",
                ":q@x",
            ),
            (
                "include 'a'\nproject(':a').name = 'q'\nproject(':q').name = 'r'",
                ":r@a",
            ),
            ("include 'a'\nfindProject(':a')?.name = 'q'", ":q@a"),
            ("include 'a'\nproject(':a').setName('q')", ":q@a"),
            ("include 'a'\nproject(':a').with { name = 'q' }", ":q@a"),
            (
                "include 'a'\nproject(':a').with { projectDir = file('x') }",
                ":a@x",
            ),
            ("include 'a'\nwith(project(':a')) { name = 'q' }", ":q@a"),
            (
                "include 'a'\nproject(':a').projectDir = new File('x')",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').projectDir = 'x' as File",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').projectDir = new File(settingsDir, './x/y')",
                ":a@x/y",
            ),
            (
                "include 'a'\nproject(':a').projectDir = new File(rootProject.projectDir, 'x')",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file(\"$rootDir/x\")",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file(\"${rootDir}/x\")",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').projectDir = rootDir.resolve('x')",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').setProjectDir(file('x'))",
                ":a@x",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file('../x')",
                ":a@outside",
            ),
            ("includeFlat 'x'", ":x@outside"),
            // What is computed.
            ("include 'a', 'b'\nproject(':a').name = 'x' + y", "?@a :b@b"),
            ("include 'a', 'b'\nproject(':a').name = \"$x\"", "?@a :b@b"),
            (
                "include 'a', 'b'\nproject(':a').projectDir = x",
                ":a@? :b@b",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file(\"x/$y\")",
                ":a@x?",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file(\"x/$y/../z\")",
                ":a@?",
            ),
            ("include 'a'\nproject(':a').projectDir = file('/x')", ":a@?"),
            ("include 'a', 'b'\nproject(\":a$x\").name = 'z'", "?@a :b@b"),
            (
                "include 'a', 'b'\nproject(\":a$x\").projectDir = file('z')",
                ":a@z? :b@b",
            ),
            ("include 'a', 'b'\nproject(x).name = 'z'", "?@a ?@b"),
            (
                "include 'a', 'b'\nrootProject.children.each { it.name = 'z' }",
                "?@a ?@b",
            ),
            (
                "include 'a:c', 'b'\nproject(':a').children.each { it.name = 'z' }",
                ":a@a ?@a/c :b@b",
            ),
            (
                "include 'a'\nfor (p in rootProject.children) { p.name = 'z' }",
                "?@a",
            ),
            ("include 'a'\nrootProject.projectDir = file('x')", ":a@?"),
            ("include 'a'\ndef f(p) { p.name = 'z' }", "?@a"),
            // One that may be so.
            ("include 'a'\nif (x) project(':a').name = 'z'", "?@a"),
            (
                "include 'a'\nif (x) project(':a').projectDir = file('z')",
                ":a@z|a",
            ),
            ("include 'a'\nif (x) { project(':a').name = 'z' }", "?@a"),
            // Behind the same condition as the project it is certain.
            (
                "if (x) {\n include 'a'\n project(':a').name = 'z'\n}",
                ":z@a",
            ),
            (
                "if (x) {\n include 'a'\n project(':a').projectDir = file('z')\n}",
                ":a@z",
            ),
            (
                "if (x) {\n include 'a'\n if (y) project(':a').name = 'z'\n}",
                "?@a",
            ),
            (
                "if (x) {\n include 'a'\n if (y) return\n project(':a').name = 'z'\n}",
                "?@a",
            ),
            (
                "if (x) {\n include 'a'\n if (y) { return }\n project(':a').name = 'z'\n}",
                "?@a",
            ),
            // That is something else.
            ("include 'a'\nif (project(':a').name == 'z') { }", ":a@a"),
            ("include 'a'\nif (p.name =~ /x/) { }", ":a@a"),
            ("include 'a'\nmaven(name: 'x')", ":a@a"),
            (
                "include 'a'\npluginManagement { repositories { maven { name = 'x' } } }",
                ":a@a",
            ),
            ("include 'a'\ndef name = 'x'\nname = 'y'", ":a@a"),
            ("include 'a'\ndef file = file('x')", ":a@a"),
            (
                "include 'a'\npluginManagement { repositories.each { it.name = 'x' } }",
                ":a@a",
            ),
            // A variable comes before what the closure is run on.
            (
                "include 'a'\ndef name = 'x'\nproject(':a').with { name = 'y' }",
                ":a@a",
            ),
            // The script says itself what these are.
            ("include 'a'\ndef file(x) { x }", "?@?"),
            ("include 'a'\ndef rootDir = x", "?@?"),
            ("fileTree('x') { include '**/a.gradle' }", ""),
        ] {
            assert_eq!(all(settings, false), want, "{settings}");
        }
        for (settings, want) in [
            (
                "include(\"a\")\nproject(\":a\").apply { name = \"q\" }",
                ":q@a",
            ),
            (
                "include(\"a\")\nproject(\":a\").projectDir = File(rootDir, \"x\")",
                ":a@x",
            ),
            ("include(\"a\")\nproject(\":a\")!!.name = \"q\"", ":q@a"),
            (
                "include(\"a\")\nrootProject.children.forEach { it.name = \"q\" }",
                "?@a",
            ),
            ("include(\"a\")\nmaven(name = \"x\")", ":a@a"),
            (
                "include(\"a\")\nproject(\":a\").apply { f(name = \"x\") }",
                ":a@a",
            ),
            ("include(\"a\")\nfun include(x: String) = 1", "?@?"),
        ] {
            assert_eq!(all(settings, true), want, "{settings}");
        }
    }

    /// The name of the root project, and whether one is given that is not read.
    #[test]
    fn settings_name_the_root_project() {
        for (settings, want) in [
            ("rootProject.name = 'a'", (Some("a"), false)),
            (
                "rootProject.name = 'a'\nrootProject.name = 'b'",
                (Some("b"), false),
            ),
            ("getRootProject().name = 'a'", (Some("a"), false)),
            ("rootProject.name = a", (None, true)),
            ("if (x) rootProject.name = 'a'", (None, true)),
            ("x.name = 'a'", (None, true)),
            ("include 'a'\nproject(\":$x\").name = 'a'", (None, false)),
            ("include 'a'", (None, false)),
            (
                "rootProject.name = 'a'\nfor (p in rootProject.children) p.name = 'z'",
                (Some("a"), false),
            ),
            (
                "rootProject.name = 'a'\nrootProject.children.each { p ->\n if (x) {\n p.name = 'z'\n }\n}",
                (Some("a"), false),
            ),
        ] {
            let of = projects(settings, false);
            assert_eq!((of.root.as_deref(), of.root_unread), want, "{settings}");
        }
    }

    /// Which project the script of a folder is of: `=` for the one that the
    /// folder names, `?` where that is not known.
    #[test]
    fn a_folder_has_the_project_that_the_settings_put_there() {
        let of = |settings: &str, dir: &str| {
            let path = format!(":{}", dir.replace('/', ":"));
            match projects(settings, false).of(dir, &path) {
                Found::One(one) => one.at.clone().unwrap_or_default(),
                Found::Folder => "=".to_string(),
                Found::Unknown => "?".to_string(),
            }
        };
        let moved = "include 'a', 'b'\nproject(':a').projectDir = file('x')\n";
        let starts = "include 'b'\nproject(\":a-$x\").projectDir = file(\"x/$y\")\n";
        let named = "include 'a:c', 'b'\nproject(':a').name = 'z'\n";
        for (settings, dir, want) in [
            ("include 'a'", "a", ":a"),
            // Included in a way that is not read.
            ("include 'a'", "c", "="),
            (moved, "x", ":a"),
            (moved, "b", ":b"),
            (moved, "a", "?"),
            (moved, "a/c", "?"),
            (moved, "x/c", "="),
            (moved, "c", "="),
            (starts, "b", ":b"),
            (starts, "x/q", "?"),
            (starts, "a-1", "?"),
            (starts, "c", "="),
            (named, "a", ":z"),
            (named, "a/c", ":a:c"),
            (named, "a/d", "?"),
            (named, "z", "?"),
            // Two in one folder.
            (
                "include 'a', 'b'\nproject(':b').projectDir = file('a')",
                "a",
                "?",
            ),
            (
                "include 'a', 'b'\nif (x) project(':b').projectDir = file('a')",
                "a",
                "?",
            ),
            (
                "include 'a', 'b'\nif (x) project(':b').projectDir = file('a')",
                "b",
                "?",
            ),
            ("include 'a', 'b'\nproject(':b').projectDir = x", "a", "?"),
            ("include 'a'\nproject(\":$x\").name = 'z'", "c", "?"),
            // It can be `:a` that is meant.
            (
                "include 'a'\nproject(':a').name = x\nproject(':b').name = 'c'",
                "d",
                "?",
            ),
            (
                "include 'a', 'b'\nproject(':a').name = x\nproject(':b').name = 'c'",
                "d",
                "=",
            ),
        ] {
            assert_eq!(of(settings, dir), want, "{settings} {dir}");
        }
        let of = projects(moved, false);
        assert!(of.can_be(":a", "x") && !of.can_be(":a", "a") && of.can_be(":c", "c"));
        assert!(of.is_a_path(":a") && of.is_a_path(":c") && of.is_placed(":a"));
        let of = projects("include 'a'\nproject(':a').name = x", false);
        assert!(!of.is_a_path(":a"));
        let of = projects("include 'a', 'b'\nproject(':a').projectDir = x", false);
        assert!(!of.is_placed(":a") && of.is_placed(":b"));
    }

    /// Settings with more projects than are kept, or cut off anywhere, are read
    /// to an end.
    #[test]
    fn settings_of_any_length_are_read() {
        let many: String = (0..MAX_INCLUDED + 10)
            .map(|i| format!("include 'a{i}'\n"))
            .collect();
        let of = projects(&many, false);
        assert_eq!(of.of("a1", ":a1"), Found::Unknown);
        let wide = "project(\":q$x\").name = 'z'\n".repeat(MAX_WIDE + 1);
        let of = projects(&format!("include 'a'\n{wide}"), false);
        assert_eq!(of.of("a", ":a"), Found::Unknown);
        let text = "include 'a:b'\nproject(\":a\").with { name = 'x' }\nif (x) project(':b').projectDir = new File(rootDir, \"$y/z\")\n";
        for end in 0..=text.len() {
            for kotlin in [false, true] {
                let _ = all(text.get(..end).unwrap_or_default(), kotlin);
            }
        }
    }
}
