//! Which projects the settings of a Gradle build make: their paths, their
//! names and their folders.
//!
//! `include ":a:b"` makes `:a` and `:a:b`, each in the folder of its name
//! below that of the one around it. `project(":a").name = "x"` gives it
//! another name and with it another path, but leaves the paths of those that
//! are below it. `project(":a").projectDir = file("x")` moves it, and only it.
//! The last part of a path always is the name of the project.
//!
//! Loops over what is written out, functions of the script and variables that
//! are given a text once are followed (`gradle_unroll.rs`), and so are loops
//! over the `children` of a project and the scripts that settings apply.
//! Nothing else is evaluated. A name or a folder that is not read leaves that
//! of the project open, and where it is not known which project is meant, those
//! of all of them. A project that is named in plain text stays known beside
//! one that is included by a computed path.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use super::gradle::{
    ESCAPED_DOLLAR, Kind, NO_MATCH, Tok, call_args, lex, logical_end, matching, stmt_start,
};
use super::gradle_rules::conditions;
use super::gradle_scripts::{chain_start, is_kept};
use super::gradle_unroll::{Written, after_a_head, in_call, value_at, written_out};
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

/// Which of several projects are meant: all of them, or the one with a name,
/// or all but that one.
type Meant = Option<(String, bool)>;

/// What a project is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Given {
    Name,
    Dir,
    Script,
}

/// A text that can have the name of a project in it.
type Template = Vec<Part>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Text(String),
    /// The name of the project that it is for.
    Name,
    Unread,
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
    /// One that is included by a computed path, which starts so, has a name
    /// that is not known. It is none of those that are named in plain text.
    AnotherName(String),
    /// The same of its folder, which starts so.
    AnotherDir(String, String),
    /// There is a project with such a path for each folder in this one, and it
    /// is in that. The name is the one of the folder.
    Scan(String, Template),
    /// Its script has this name.
    Script(String, String),
    /// Each project right below the one at that path that is meant gets this
    /// name.
    EachName(String, Meant, Template),
    /// Each of them gets this folder.
    EachDir(String, Meant, Template),
    /// The script of each of them has this name.
    EachScript(String, Meant, Template),
    /// Something is included by a path that is not read but for its start.
    Unread(String),
    /// Another script is applied, and whether a condition decides on that.
    /// `None`: which one is not known.
    Apply(Option<String>, bool),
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
    /// The name of its script, where the settings give it one.
    pub script: Option<String>,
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
    /// How the paths start that are included and not read.
    unread: Vec<String>,
    /// They say more than is followed, and nothing of them is known.
    lost: bool,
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

/// How deep scripts apply one another and loops over projects stand in one
/// another, and the most scripts and statements that are read for one build.
const MAX_APPLIED: usize = 8;
const MAX_READ: usize = 256;
const MAX_STEPS: usize = 100_000;

/// How each path and how each folder starts.
const ALL: &str = "";

/// Stands for a folder outside of the snapshot.
const OUTSIDE: &str = "\u{0}";

/// Stands for the folder of the script, from which `file("x")` counts. That of
/// the settings it is for `File("x")`.
const HERE: &str = "\u{E002}/";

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
    /// Each one right below that path, or those of them that are meant.
    Each(String, Meant),
    /// One that is included by a computed path, which starts so.
    Another(String),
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
    /// The loop that it is the block of.
    each: Option<Each>,
    /// What it calls each of the files in a folder, and that folder.
    files: Option<(String, String)>,
}

/// A loop over the projects right below another one.
struct Each {
    /// The path of that.
    around: String,
    /// What the loop calls each of them.
    name: String,
    /// Which of them it is for.
    meant: Meant,
    /// Whether a condition decides if it is run at all.
    maybe: bool,
    /// The same for each token of its block, where it is run.
    sometimes: Vec<bool>,
}

struct Reader<'t> {
    toks: &'t [Tok],
    m: &'t [usize],
    kotlin: bool,
    /// The open brackets.
    open: Vec<Open>,
    /// What each block includes: where that opens, and the path as it stands
    /// ([`Reader::written`]).
    included: HashSet<(usize, String)>,
    /// The blocks that something in them can leave.
    left: HashSet<usize>,
    /// Names that the script declares.
    declared: HashSet<&'t str>,
    /// For each token, whether a condition decides if it is run.
    sometimes: &'t [bool],
    /// From here on the script says again what it can say at any time
    /// ([`Written::late`]).
    late: usize,
}

/// Read what a settings script says of its projects.
pub(crate) fn layout(toks: &[Tok], kotlin: bool) -> Layout {
    let Written { toks, late } = written_out(toks, kotlin);
    let m = matching(&toks);
    let sometimes = conditions(&toks, &m, kotlin);
    let mut out = Layout::default();
    let mut reader = Reader {
        toks: &toks,
        m: &m,
        kotlin,
        open: Vec::new(),
        included: HashSet::new(),
        left: HashSet::new(),
        declared: (toks.windows(2))
            .filter(|w| DECLARES.contains(&w[0].text.as_str()) && w[1].kind == Kind::Ident)
            .map(|w| w[1].text.as_str())
            .collect(),
        sometimes: &sometimes,
        late,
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
            each: None,
            files: None,
        };
        if let Some(name) = self.callee(i).filter(|_| block) {
            let named = self.tok(name).map_or("", |t| t.text.as_str());
            open.of_others |= OF_OTHERS.contains(&named);
            let (start, _) = chain_start(self.toks, self.m, name);
            let chain = start..i.min(start + NEAR);
            open.children = self.of_children(chain).or(open.children);
            open.each = self.loop_at(name, i);
            open.files = self.files_at(name, i);
        }
        self.open.push(open);
    }

    /// The loop that `name` starts and whose block opens at `open`, where it is
    /// one over the projects right below another one:
    /// `rootProject.children.each { p ->`, `for (p in rootProject.children) {`.
    fn loop_at(&self, name: usize, open: usize) -> Option<Each> {
        let close = self.m.get(open).copied().filter(|c| *c != NO_MATCH)?;
        let (start, _) = chain_start(self.toks, self.m, name);
        let callee = self.tok(name)?;
        let around = self.open.iter().filter(|o| o.each.is_some()).count();
        if !["for", "each", "forEach"].contains(&callee.text.as_str()) || around > MAX_APPLIED {
            return None;
        }
        let (of, called, from) = self.looped(name, open)?;
        let (of, meant) = self.filtered(of);
        let [of @ .., dot, children] = of else {
            return None;
        };
        if !(dot.is_p('.') && children.is_id("children")) {
            return None;
        }
        let around = match self.of_chain(of)? {
            Whose::Root => ":".to_string(),
            Whose::One(path) => path,
            _ => return None,
        };
        let body = self.toks.get(from..close)?;
        let of_body = conditions(body, &matching(body), self.kotlin);
        Some(Each {
            around,
            name: called,
            meant,
            maybe: self.is_maybe(start),
            sometimes: vec![false; from - open]
                .into_iter()
                .chain(of_body)
                .collect(),
        })
    }

    /// `rootProject.children.findAll { it.name == "x" }` without the filter, and
    /// which projects that leaves.
    fn filtered<'a>(&self, of: &'a [Tok]) -> (&'a [Tok], Meant) {
        let m = matching(of);
        let open = of
            .len()
            .checked_sub(1)
            .and_then(|last| m.get(last).copied());
        let Some(open) = open.filter(|open| *open != NO_MATCH && *open > 2) else {
            return (of, None);
        };
        let is_filter = of.get(open - 1).is_some_and(|t| {
            t.kind == Kind::Ident
                && ["findAll", "filter", "find", "first", "single"].contains(&t.text.as_str())
        });
        let mut inner = of.get(open + 1..of.len() - 1).unwrap_or_default();
        let mut called = "it";
        if let [name, minus, more, rest @ ..] = inner
            && minus.is_p('-')
            && more.is_p('>')
        {
            (called, inner) = (&name.text, rest);
        }
        match meant(inner, called) {
            Some(meant) if is_filter && of[open].is_p('{') => {
                (of.get(..open - 2).unwrap_or_default(), Some(meant))
            }
            _ => (of, None),
        }
    }

    /// What the loop that `name` starts and whose block opens at `open` goes
    /// over, what it calls each of them, and where its statements start.
    fn looped(&self, name: usize, open: usize) -> Option<(&[Tok], String, usize)> {
        if self.tok(name)?.is_id("for") {
            let head = self.toks.get(name + 2..open.checked_sub(1)?)?;
            let at = head.iter().position(|t| t.is_id("in") || t.is_p(':'))?;
            let called = head.get(at.checked_sub(1)?)?;
            return Some((head.get(at + 1..)?, called.text.clone(), open + 1));
        }
        let (start, _) = chain_start(self.toks, self.m, name);
        let of = self.toks.get(start..name.checked_sub(1)?)?;
        // `{ p ->`, `{ ProjectDescriptor p ->`
        let mut near = open + 1..open + 5;
        Some(
            match near.find(|k| self.is(*k, '-') && self.is(*k + 1, '>')) {
                Some(at) => (of, self.tok(at - 1)?.text.clone(), at + 2),
                None => (of, "it".to_string(), open + 1),
            },
        )
    }

    /// The files that such a loop goes over, where they are those in a folder:
    /// `file("x").eachDir { d ->`, `File(rootDir, "x").listFiles()!!.forEach {`.
    fn files_at(&self, name: usize, open: usize) -> Option<(String, String)> {
        let (of, called, _) = self.looped(name, open)?;
        let on_the_way = |t: &Tok| {
            ["listFiles", "walk", "walkTopDown"].contains(&t.text.as_str()) && t.kind == Kind::Ident
        };
        let scans = self.tok(name)?.text.starts_with("eachDir") || of.iter().any(on_the_way);
        // The folder is what the chain starts with.
        let of = match of {
            [new, rest @ ..] if new.is_id("new") => rest,
            of => of,
        };
        let end = matching(of).get(1).copied().filter(|c| *c != NO_MATCH)?;
        let folder = self.folder(of.get(..=end)?, None).filter(|_| scans)?;
        match rendered(&folder, None) {
            Dir::Is(dir) => Some((called, format!("{dir}/"))),
            Dir::Starts(_) | Dir::Either(_) => None,
        }
    }

    /// Whether a condition decides if the token at `i` is run. In a loop over
    /// projects: for one of them.
    fn is_maybe(&self, i: usize) -> bool {
        let mut loops = (self.open.iter().rev()).filter_map(|o| Some((o.at, o.each.as_ref()?)));
        match loops.next() {
            Some((at, each)) => {
                let here = i.checked_sub(at).and_then(|k| each.sometimes.get(k));
                each.maybe || here.copied().unwrap_or(true)
            }
            None => self.sometimes.get(i).copied().unwrap_or(true),
        }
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
            // What is said a second time includes and applies nothing new.
            "include" | "includeFlat" | "apply" if i >= self.late => {}
            "apply" => self.applies(i, out),
            call @ ("include" | "includeFlat") => {
                let Some((args, _)) = call_args(self.toks, self.m, i) else {
                    return;
                };
                let block = self.block();
                let paths: Vec<_> = args.iter().map(|a| (block, self.written(a))).collect();
                self.included.extend(paths);
                if call == "include" {
                    let unread = args.iter().filter(|a| literal(a).is_none());
                    let starts = unread.map(|a| match self.template(a, None).first() {
                        Some(Part::Text(text)) => format!(":{}", text.trim_start_matches(':')),
                        _ => ":".to_string(),
                    });
                    out.steps.extend(starts.map(Step::Unread));
                }
                for text in args.iter().filter_map(|a| literal(a)) {
                    let text = text.trim_matches(':').to_string();
                    if text.contains('*') {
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
            "name" | "projectDir" | "buildFileName" => {
                // Neither `name == "x"` nor `name =~ /x/`.
                let assigned = self.is(i + 1, '=') && !self.is(i + 2, '=') && !self.is(i + 2, '~');
                if !assigned || declared || self.is_an_argument(i) {
                    return;
                }
                let end = logical_end(self.toks, self.m, i + 2, true);
                let value = self.toks.get(i + 2..end).unwrap_or_default();
                self.gives(i, given(name), value, out);
            }
            "setName" | "setProjectDir" | "setBuildFileName" => {
                if let Some((args, _)) = call_args(self.toks, self.m, i) {
                    let value = args.first().map_or(&[][..], Vec::as_slice);
                    self.gives(i, given(name), value, out);
                }
            }
            _ => {}
        }
    }

    /// Read `apply from: "x.gradle"` and `apply { from("x.gradle") }`.
    fn applies(&self, i: usize, out: &mut Layout) {
        // What is run on something else than the settings.
        const OF_PROJECTS: &[&str] = &[
            "gradle",
            "allprojects",
            "subprojects",
            "rootProject",
            "beforeProject",
            "afterProject",
            "projectsLoaded",
            "projectsEvaluated",
            "buildscript",
        ];
        let of_a_project = |o: &Open| {
            let chain = self.callee(o.at).map(|name| {
                let (start, _) = chain_start(self.toks, self.m, name);
                self.toks.get(start..=name).unwrap_or_default()
            });
            let of = |t: &Tok| t.kind == Kind::Ident && OF_PROJECTS.contains(&t.text.as_str());
            chain.unwrap_or_default().iter().any(of)
        };
        let mut blocks = self.open.iter().filter(|o| o.block);
        if blocks.any(|o| o.of_others || of_a_project(o)) {
            return;
        }
        let opens = self.is(i + 1, '{') || self.is(i + 1, '(');
        let close = self.m.get(i + 1).copied();
        let end = match close.filter(|end| opens && *end != NO_MATCH) {
            Some(end) => end,
            None => logical_end(self.toks, self.m, i + 1, true),
        };
        let args = self.toks.get(i + 1..end).unwrap_or_default();
        let Some(from) = args.iter().position(|t| t.is_id("from")) else {
            return;
        };
        let mut value = args.get(from + 1..).unwrap_or_default();
        if let [colon, rest @ ..] = value
            && (colon.is_p(':') || colon.is_p('='))
        {
            value = rest;
        }
        // Up to the next argument.
        let mut depth = 0usize;
        let ends = value.iter().position(|t| {
            if t.is_p('(') {
                depth += 1;
            } else if t.is_p(')') {
                depth = depth.saturating_sub(1);
            }
            depth == 0 && t.is_p(',')
        });
        value = value.get(..ends.unwrap_or(value.len())).unwrap_or_default();
        value = in_call(value, &[""]).unwrap_or(value);
        let file = self
            .folder(value, None)
            .or_else(|| self.path(value, None, HERE));
        let file = match file.map(|file| rendered(&file, None)) {
            Some(Dir::Is(file)) => Some(file),
            _ => None,
        };
        out.steps.push(Step::Apply(file, self.is_maybe(i)));
    }

    /// The path that an expression says, without the first `:`: `"$x.name"`,
    /// `"${x.name}"` and `x.name` are the same.
    fn written(&self, path: &[Tok]) -> String {
        let mut out = String::new();
        for t in path.iter().filter(|t| !t.is_p('+')) {
            let mut rest = t.text.as_str();
            while let Some((before, after)) = rest.split_once('$') {
                let (value, more) = value_at(after, self.kotlin).unwrap_or(("", after));
                out.push_str(before);
                out.push_str(value);
                rest = more;
            }
            out.push_str(rest);
        }
        out.trim_matches(':').to_string()
    }

    /// The folder and the path of `project(":x:${d.name}").projectDir = d`, where
    /// `d` is each file in that folder.
    fn scanned(&self, start: usize, end: usize, value: &[Tok]) -> Option<(String, Template)> {
        let [file] = value else {
            return None;
        };
        let mut blocks = self.open.iter().rev().filter_map(|o| o.files.as_ref());
        let (_, folder) = blocks.find(|(name, _)| file.is_id(name))?;
        let open = (start..end).find(|k| self.is(*k, '('))?;
        let close = self.m.get(open).copied().filter(|c| *c < end)?;
        let path = self.template(self.toks.get(open + 1..close)?, Some(value));
        let known = path.contains(&Part::Name) && !path.contains(&Part::Unread);
        known.then(|| (folder.clone(), path))
    }

    /// Whether the word at `i` names an argument: `maven(name = "x")`.
    fn is_an_argument(&self, i: usize) -> bool {
        let starts = i
            .checked_sub(1)
            .is_some_and(|k| self.is(k, '(') || self.is(k, ','));
        starts && self.open.last().is_some_and(|o| self.is(o.at, '('))
    }

    fn gives(&self, i: usize, what: Given, value: &[Tok], out: &mut Layout) {
        let (start, _) = chain_start(self.toks, self.m, i);
        // What the project is called where it is given that.
        let mut end = i.saturating_sub(1);
        while end > start && ['?', '!'].iter().any(|c| self.is(end - 1, *c)) {
            end -= 1;
        }
        let of = self.toks.get(start..end).filter(|of| !of.is_empty());
        let whose = if start == i {
            self.of_the_block(i)
        } else {
            self.named(start, i)
        };
        // `findProject(":a")?.name = ...` is so wherever there is one. Behind the
        // condition that it is included by it is so for certain.
        let maybe = self.is_maybe(start) && !self.is_included_here(start, i);
        let given = match what {
            Given::Name | Given::Script => Some(self.template(value, of)),
            Given::Dir => self.folder(value, of),
        };
        let given = given.unwrap_or_else(|| vec![Part::Unread]);
        if what == Given::Dir
            && matches!(whose, Whose::Another(_))
            && let Some((folder, path)) = self.scanned(start, i, value)
        {
            out.steps.push(Step::Scan(folder, path));
        }
        let all = ALL.to_string();
        // How the folder of one starts whose name is not known.
        let starts = |given: &Template| match rendered(given, None) {
            Dir::Is(dir) | Dir::Starts(dir) => dir,
            Dir::Either(_) => ALL.to_string(),
        };
        // `if (it.name == "x") {` in the loop over them.
        let (whose, maybe) = match whose {
            Whose::Each(around, None) if maybe => match self.meant_here(start) {
                Some(meant) => (Whose::Each(around, Some(meant)), false),
                None => (Whose::Each(around, None), true),
            },
            whose => (whose, maybe),
        };
        out.steps.push(match (whose, what) {
            (Whose::None, _) => return,
            // Where it is not read the script is looked for under its own name.
            (Whose::One(path), Given::Script) => {
                let own = path.rsplit(':').next();
                match plain_name(&given, own).filter(|_| !maybe) {
                    Some(name) => Step::Script(path, name),
                    None => return,
                }
            }
            (Whose::Each(around, meant), Given::Script) if !maybe => {
                Step::EachScript(around, meant, given)
            }
            (_, Given::Script) => return,
            (Whose::Root, Given::Name) => {
                out.root = Some(plain_name(&given, None).filter(|_| !maybe));
                return;
            }
            // Those of all the others move with it.
            (Whose::Root, Given::Dir) => Step::Dirs(all.clone(), all),
            (Whose::One(path), Given::Name) => {
                // The last part of its path is its name.
                let own = path.rsplit(':').next();
                let name = plain_name(&given, own).filter(|_| !maybe);
                Step::Name(path, name)
            }
            (Whose::One(path), Given::Dir) => {
                let dir = match rendered(&given, path.rsplit(':').next()) {
                    // It can be in the one that it was in, too.
                    Dir::Is(dir) if maybe => Dir::Either(vec![dir]),
                    dir if !maybe => dir,
                    _ => Dir::Starts(all),
                };
                Step::Dir(path, dir)
            }
            (Whose::Each(around, meant), Given::Name) if !maybe => {
                Step::EachName(around, meant, given)
            }
            (Whose::Each(around, meant), Given::Dir) if !maybe => {
                Step::EachDir(around, meant, given)
            }
            (Whose::Each(around, _), what) => {
                let below = format!("{}:", around.trim_end_matches(':'));
                if what == Given::Name {
                    Step::Names(below)
                } else {
                    Step::Dirs(below, starts(&given))
                }
            }
            (Whose::Another(path), Given::Name) => Step::AnotherName(path),
            (Whose::Another(path), Given::Dir) => Step::AnotherDir(path, starts(&given)),
            (Whose::Starts(path), Given::Name) => Step::Names(path),
            (Whose::Starts(path), Given::Dir) => Step::Dirs(path, starts(&given)),
            (Whose::Any, Given::Name) => {
                out.root = Some(None);
                Step::Names(all)
            }
            (Whose::Any, Given::Dir) => Step::Dirs(all.clone(), all),
        });
    }

    /// Which projects of the loop around it the statement at `i` is for, where
    /// that is said right around it: `if (it.name == "x") {`.
    fn meant_here(&self, i: usize) -> Option<(String, bool)> {
        let mut blocks = self.open.iter().rev().filter(|o| o.block);
        let mut block = blocks.next()?;
        // Without a block of its own it follows the condition.
        let mut close = i.checked_sub(1)?;
        if block.each.is_none() {
            close = block.at.checked_sub(1)?;
            block = blocks.next()?;
        }
        let each = block.each.as_ref()?;
        let open = self.m.get(close).copied().filter(|o| *o < close)?;
        let head = open.checked_sub(1)?;
        let is_if = self.is(close, ')') && self.tok(head).is_some_and(|t| t.is_id("if"));
        let meant = meant(self.toks.get(open + 1..close)?, &each.name)?;
        // Nothing else decides on it.
        let surely = stmt_start(self.toks, head)
            && !after_a_head(self.toks, self.m, head)
            && !self.is_maybe(head)
            && self.open.last().is_some_and(|o| !self.left.contains(&o.at));
        (is_if && surely && each.meant.is_none()).then_some(meant)
    }

    /// The innermost block that is open, or [`NO_MATCH`] for the script itself.
    fn block(&self) -> usize {
        let block = self.open.iter().rev().find(|o| o.block);
        block.map_or(NO_MATCH, |o| o.at)
    }

    /// Whether the project that the statement from `start` on names is included
    /// in the same block, `include ":a"` before `project(":a").name = "x"`, and
    /// nothing in it leaves out one of them alone.
    fn is_included_here(&self, start: usize, end: usize) -> bool {
        let block = self.block();
        let near = self.toks.get(start..end).unwrap_or_default();
        let path = near.iter().take(NEAR).position(|t| t.is_p('('));
        let close = path.and_then(|open| self.m.get(start + open).copied());
        let path = path.zip(close.filter(|close| *close < end));
        let Some(path) = path.and_then(|(open, close)| self.toks.get(start + open + 1..close))
        else {
            return false;
        };
        self.included.contains(&(block, self.written(path)))
            && stmt_start(self.toks, start)
            && !self.left.contains(&block)
    }

    /// The project that the chain from `start` to the name at `end` is, as in
    /// `settings.project(":a").name`.
    fn named(&self, start: usize, end: usize) -> Whose {
        let mut last = end.saturating_sub(1);
        while last > start && ['?', '!'].iter().any(|c| self.is(last - 1, *c)) {
            last -= 1;
        }
        let of = self.toks.get(start..last).unwrap_or_default();
        match self.of_chain(of) {
            Some(whose) => whose,
            None if self.open.last().is_some_and(|o| o.of_others) => Whose::None,
            None => self.some_of(start),
        }
    }

    /// The project that an expression names. `None`: it is not read.
    fn of_chain(&self, of: &[Tok]) -> Option<Whose> {
        self.of_chain_in(of, &self.open)
    }

    /// The same in the blocks `open`.
    fn of_chain_in(&self, mut of: &[Tok], open: &[Open]) -> Option<Whose> {
        while let [first, _, rest @ ..] = of
            && (first.is_id("settings") || first.is_id("this"))
        {
            of = rest;
        }
        match of {
            [root] if root.is_id("rootProject") => Some(Whose::Root),
            [one] => match self.each_named(open, &one.text) {
                Some((around, meant)) => Some(Whose::Each(around, meant)),
                None => self.handed(open, &one.text),
            },
            of => {
                if let Some(path) = in_call(of, &["project", "findProject"]) {
                    return Some(self.of_path(path));
                }
                if in_call(of, &["getRootProject"]).is_some() {
                    return Some(Whose::Root);
                }
                // `rootProject.children.find { it.name == "x" }`
                let (rest, meant) = self.filtered(of);
                let [around @ .., dot, children] = rest else {
                    return None;
                };
                let (name, _) = meant.filter(|(_, is)| *is)?;
                if !(dot.is_p('.') && children.is_id("children")) {
                    return None;
                }
                match self.of_chain_in(around, open)? {
                    Whose::Root => Some(Whose::One(format!(":{name}"))),
                    Whose::One(path) => Some(Whose::One(format!("{path}:{name}"))),
                    _ => None,
                }
            }
        }
    }

    /// The project that `project(<path>)` is.
    fn of_path(&self, path: &[Tok]) -> Whose {
        let parts = self.template(path, None);
        match &parts[..] {
            [Part::Text(path)] if path == ":" => return Whose::Root,
            [Part::Text(path)] if path.starts_with(':') => return Whose::One(path.clone()),
            _ => {}
        }
        // `project(":a-$it")`: the root project is none of them.
        let Some(Part::Text(starts)) = parts.first().filter(|_| parts.len() > 1) else {
            return Whose::Any;
        };
        if !starts.starts_with(':') {
            return Whose::Any;
        }
        // `include "a-$it"` beside it.
        if (self.included).contains(&(self.block(), self.written(path))) {
            Whose::Another(starts.clone())
        } else {
            Whose::Starts(starts.clone())
        }
    }

    /// The project that the closure around it calls `name`:
    /// `project(":a").with { it.name = "x" }`.
    fn handed(&self, open: &[Open], name: &str) -> Option<Whose> {
        let at = open.iter().rposition(|o| o.block)?;
        let (around, block) = (open.get(..at)?, open.get(at)?);
        let callee = self.callee(block.at)?;
        let on = ["with", "tap", "also", "let"].contains(&self.tok(callee)?.text.as_str());
        let mut near = block.at + 1..block.at + 4;
        let arrow = near.find(|k| self.is(*k, '-') && self.is(*k + 1, '>'));
        let called = arrow.map_or("it", |at| self.tok(at - 1).map_or("", |t| t.text.as_str()));
        let (start, _) = chain_start(self.toks, self.m, callee);
        let mut end = callee
            .checked_sub(1)
            .filter(|end| on && called == name && *end > start)?;
        while end > start && ['?', '!'].iter().any(|c| self.is(end - 1, *c)) {
            end -= 1;
        }
        // What it is called on is read around the block.
        match self.of_chain_in(self.toks.get(start..end)?, around)? {
            whose @ (Whose::Root | Whose::One(_)) => Some(whose),
            _ => None,
        }
    }

    /// The path around those that a loop calls `name`.
    fn each_named(&self, open: &[Open], name: &str) -> Option<(String, Meant)> {
        for open in open.iter().rev().filter(|o| o.block).take(NEAR) {
            if let Some(each) = open.each.as_ref().filter(|each| each.name == name) {
                return Some((each.around.clone(), each.meant.clone()));
            }
            let callee = self.callee(open.at).and_then(|k| self.tok(k));
            let callee = callee.map_or("", |t| t.text.as_str());
            // A closure has an `it` of its own.
            if name == "it" && !STATEMENTS.contains(&callee) {
                return None;
            }
        }
        None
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
        // `project(":a").children`
        let of = self.toks.get(start..at.saturating_sub(1).max(start));
        let path = of.and_then(|of| in_call(of, &["project"]));
        let path = path.and_then(literal).unwrap_or_default();
        Some(format!("{}:", path.trim_end_matches(':')))
    }

    /// The parts of an expression for a text: `"x-$it.name"`, `"x-" + p.name`.
    /// `of`: what the project is called there that it is for.
    fn template(&self, value: &[Tok], of: Option<&[Tok]>) -> Template {
        let mut out = Template::new();
        let mut depth = 0usize;
        for term in value.split(|t| {
            if ['(', '[', '{'].iter().any(|c| t.is_p(*c)) {
                depth += 1;
            } else if [')', ']', '}'].iter().any(|c| t.is_p(*c)) {
                depth = depth.saturating_sub(1);
            }
            depth == 0 && t.is_p('+')
        }) {
            match term {
                [text] if text.kind == Kind::Str => self.filled(text, of, &mut out),
                term if self.is_name(term, of) => add(&mut out, Part::Name),
                _ => add(&mut out, Part::Unread),
            }
        }
        out
    }

    /// Whether an expression is the name of the project `of`. Where that is not
    /// said it is the one of the block.
    fn is_name(&self, value: &[Tok], of: Option<&[Tok]>) -> bool {
        match (value, of) {
            ([name], None) => name.is_id("name") && !self.declared.contains("name"),
            ([on @ .., dot, name], Some(of)) => {
                let same = |(a, b): (&Tok, &Tok)| a.kind == b.kind && a.text == b.text;
                dot.is_p('.')
                    && name.is_id("name")
                    && on.len() == of.len()
                    && on.iter().zip(of).all(same)
            }
            _ => false,
        }
    }

    /// The parts of a text.
    fn filled(&self, text: &Tok, of: Option<&[Tok]>, out: &mut Template) {
        let whole = text.text.replace(ESCAPED_DOLLAR, "$");
        if !text.interp {
            return add(out, Part::Text(whole));
        }
        let mut rest = text.text.as_str();
        while let Some((before, after)) = rest.split_once('$') {
            add(out, Part::Text(before.replace(ESCAPED_DOLLAR, "$")));
            let Some((value, more)) = value_at(after, self.kotlin) else {
                add(out, Part::Unread);
                return;
            };
            let value = lex(value, self.kotlin, 4);
            // The folder that all is counted from anyway.
            let is_root = is_root(&value) && *out == [Part::Text(String::new())];
            if let Some(below) = more.strip_prefix('/').filter(|_| is_root) {
                out.clear();
                add(out, Part::Text(ROOT.to_string()));
                rest = below;
                continue;
            }
            let known = self.is_name(&value, of);
            add(out, if known { Part::Name } else { Part::Unread });
            rest = more;
        }
        add(out, Part::Text(rest.replace(ESCAPED_DOLLAR, "$")));
    }

    /// The folder that an expression names, from that of the settings:
    /// `file("x")`, `new File(rootDir, "x")`, `rootDir.resolve("x")`.
    fn folder(&self, value: &[Tok], of: Option<&[Tok]>) -> Option<Template> {
        match value {
            [one] => {
                let mut blocks = self.open.iter().rev().filter_map(|o| o.files.as_ref());
                let (_, dir) = blocks.find(|(name, _)| one.is_id(name))?;
                Some(vec![Part::Text(dir.clone()), Part::Unread])
            }
            [new, rest @ ..] if new.is_id("new") => self.folder(rest, of),
            // `"x" as File`
            [text, to, file] if to.is_id("as") && file.is_id("File") => {
                self.path(std::slice::from_ref(text), of, "")
            }
            value => {
                if let Some(path) = in_call(value, &["file"]) {
                    return self.path(path, of, HERE);
                }
                if let Some(inner) = in_call(value, &["File"]) {
                    return match inner.iter().position(|t| t.is_p(',')) {
                        Some(comma) => {
                            let known = is_root(inner.get(..comma)?);
                            let path = self.path(inner.get(comma + 1..)?, of, "");
                            path.filter(|_| known)
                        }
                        None => self.path(inner, of, ""),
                    };
                }
                // `rootDir.resolve("x")`
                let call = value.iter().position(|t| t.is_id("resolve"))?;
                let [root @ .., dot] = value.get(..call)? else {
                    return None;
                };
                let known = dot.is_p('.') && is_root(root);
                let path = in_call(value.get(call..)?, &["resolve"])?;
                self.path(path, of, "").filter(|_| known)
            }
        }
    }

    /// The path that an expression for a text is, which counts from `from`.
    fn path(&self, value: &[Tok], of: Option<&[Tok]>, from: &str) -> Option<Template> {
        let mut parts = self.template(value, of);
        let whole = |part: &Part| matches!(part, Part::Text(t) if t.contains('\\'));
        if parts.iter().any(whole) {
            return None;
        }
        match parts.first_mut()? {
            Part::Text(first) => match first.strip_prefix(ROOT) {
                Some(below) => *first = below.to_string(),
                None if first.starts_with('/') => return None,
                None => *first = format!("{from}{first}"),
            },
            Part::Name => parts.insert(0, Part::Text(from.to_string())),
            // It can be a whole path.
            Part::Unread => return None,
        }
        // What is filled in can lead up again.
        let known = parts.iter().position(|p| *p == Part::Unread);
        let after = known.and_then(|k| parts.get(k..)).unwrap_or_default();
        let up = |part: &Part| matches!(part, Part::Text(t) if t.contains(".."));
        (!after.iter().any(up)).then_some(parts)
    }
}

/// What the assignment to a name gives a project.
fn given(name: &str) -> Given {
    match name {
        "name" | "setName" => Given::Name,
        "projectDir" | "setProjectDir" => Given::Dir,
        _ => Given::Script,
    }
}

/// Which projects meet `it.name == "x"` or `it.name != "x"`.
fn meant(cond: &[Tok], it: &str) -> Option<(String, bool)> {
    match cond {
        [on, dot, name, eq, is, text]
            if on.is_id(it) && dot.is_p('.') && name.is_id("name") && is.is_p('=') =>
        {
            let text = literal(std::slice::from_ref(text))?.to_string();
            (eq.is_p('=') || eq.is_p('!')).then(|| (text, eq.is_p('=')))
        }
        _ => None,
    }
}

/// Stands for the folder of the settings at the start of a path.
const ROOT: &str = "\u{E003}/";

/// Add a part to a text.
fn add(out: &mut Template, part: Part) {
    match (out.last_mut(), part) {
        (Some(Part::Text(last)), Part::Text(more)) => last.push_str(&more),
        (Some(_), Part::Text(more)) if more.is_empty() => {}
        (_, part) => out.push(part),
    }
}

/// The folder that a text is for the project `name`.
fn rendered(of: &Template, name: Option<&str>) -> Dir {
    let mut out = String::new();
    for part in of {
        match (part, name) {
            (Part::Text(text), _) => out.push_str(text),
            (Part::Name, Some(name)) => out.push_str(name),
            (Part::Name, None) | (Part::Unread, _) => return Dir::Starts(out),
        }
    }
    Dir::Is(out)
}

/// The name that a text is for the project `own`.
fn plain_name(of: &Template, own: Option<&str>) -> Name {
    match rendered(of, own) {
        Dir::Is(name) => Some(name),
        Dir::Starts(_) | Dir::Either(_) => None,
    }
}

/// Whether an expression is the folder of the settings.
fn is_root(of: &[Tok]) -> bool {
    match of {
        [one] => one.is_id("rootDir") || one.is_id("settingsDir"),
        [root, dot, dir] => {
            let of = [root.text.as_str(), dir.text.as_str()];
            let known = [
                ["rootProject", "projectDir"],
                ["settings", "rootDir"],
                ["settings", "settingsDir"],
            ];
            dot.is_p('.') && known.contains(&of)
        }
        _ => false,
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

impl Dir {
    /// The same with what counts from the folder of the script put below
    /// `folder`.
    fn of_a_script(&self, folder: &str) -> Dir {
        let whole = |dir: &String| match dir.strip_prefix(HERE) {
            Some(dir) if folder.is_empty() => dir.to_string(),
            Some(dir) => format!("{folder}/{dir}"),
            None => dir.clone(),
        };
        match self {
            Dir::Is(dir) => Dir::Is(whole(dir)),
            Dir::Starts(dir) => Dir::Starts(whole(dir)),
            Dir::Either(all) => Dir::Either(all.iter().map(whole).collect()),
        }
    }
}

/// The scripts that are read for the settings of one build.
struct Applied<'g> {
    /// What the script says that has this path, from the folder of the
    /// settings.
    get: &'g dyn Fn(&str) -> Option<Rc<Layout>>,
    left: usize,
}

impl Layout {
    /// Any project can have another name and be in another folder.
    fn open(&mut self) {
        self.steps.push(Step::Names(ALL.to_string()));
        let dirs = Step::Dirs(ALL.to_string(), ALL.to_string());
        self.steps.push(dirs);
    }

    /// The same with what the scripts say that it applies, each at its place.
    /// `get`: what the script with a path says, which starts at the folder of
    /// the settings.
    pub(crate) fn whole(&self, get: &dyn Fn(&str) -> Option<Rc<Layout>>) -> Layout {
        let mut out = Layout {
            steps: Vec::with_capacity(self.steps.len()),
            root: self.root.clone(),
        };
        let mut applied = Applied {
            get,
            left: MAX_READ,
        };
        self.put_in(&mut out, &mut applied, "", 0);
        out
    }

    /// The same where it is not known whether the script is run at all. What it
    /// says of the projects that it includes itself is so wherever there are any.
    fn perhaps(&self) -> Layout {
        let mut own: HashSet<&str> = HashSet::new();
        let mut steps: Vec<Step> = Vec::with_capacity(self.steps.len());
        let below = |around: &str| format!("{}:", around.trim_end_matches(':'));
        for step in &self.steps {
            if let Step::Include(path) = step {
                own.insert(path);
            }
            steps.push(match step {
                Step::Name(path, _) if !own.contains(path.as_str()) => {
                    Step::Name(path.clone(), None)
                }
                Step::Dir(path, dir) if !own.contains(path.as_str()) => {
                    let dir = match dir {
                        Dir::Is(dir) => Dir::Either(vec![dir.clone()]),
                        Dir::Starts(_) => Dir::Starts(ALL.to_string()),
                        Dir::Either(dirs) => Dir::Either(dirs.clone()),
                    };
                    Step::Dir(path.clone(), dir)
                }
                Step::EachName(around, ..) => Step::Names(below(around)),
                Step::EachDir(around, ..) => Step::Dirs(below(around), ALL.to_string()),
                Step::Script(..) | Step::EachScript(..) => continue,
                Step::Apply(file, _) => Step::Apply(file.clone(), true),
                step => step.clone(),
            });
        }
        Layout {
            steps,
            root: self.root.as_ref().map(|_| None),
        }
    }

    fn put_in(&self, out: &mut Layout, applied: &mut Applied<'_>, folder: &str, depth: usize) {
        for step in &self.steps {
            if out.steps.len() > MAX_STEPS {
                out.is_open();
                return;
            }
            match step {
                Step::Apply(file, maybe) => {
                    let file = file.as_ref().map(|file| {
                        let file = Dir::Is(file.clone()).of_a_script(folder);
                        match file {
                            Dir::Is(file) => join("", &file).unwrap_or(file),
                            Dir::Starts(file) => file,
                            Dir::Either(_) => String::new(),
                        }
                    });
                    applied.left = applied.left.saturating_sub(1);
                    let more = depth < MAX_APPLIED && applied.left > 0;
                    let of = file.as_ref().filter(|_| more);
                    let of = of.and_then(|file| Some((file, (applied.get)(file)?)));
                    let Some((file, of)) = of else {
                        out.open();
                        out.root = Some(None);
                        continue;
                    };
                    let of = if *maybe { Rc::new(of.perhaps()) } else { of };
                    if of.root.is_some() {
                        out.root.clone_from(&of.root);
                    }
                    let folder = file.rsplit_once('/').map_or("", |(folder, _)| folder);
                    of.put_in(out, applied, folder, depth + 1);
                }
                Step::Dir(path, dir) => {
                    let dir = dir.of_a_script(folder);
                    out.steps.push(Step::Dir(path.clone(), dir));
                }
                Step::Dirs(path, dir) => {
                    let dir = starts_from(dir, folder);
                    out.steps.push(Step::Dirs(path.clone(), dir));
                }
                Step::AnotherDir(path, dir) => {
                    let dir = starts_from(dir, folder);
                    out.steps.push(Step::AnotherDir(path.clone(), dir));
                }
                Step::Scan(dir, path) => {
                    let dir = starts_from(dir, folder);
                    out.steps.push(Step::Scan(dir, path.clone()));
                }
                Step::EachDir(path, meant, dir) => {
                    let mut dir = dir.clone();
                    if let Some(Part::Text(first)) = dir.first_mut() {
                        *first = starts_from(first, folder);
                    }
                    out.steps
                        .push(Step::EachDir(path.clone(), meant.clone(), dir));
                }
                step => out.steps.push(step.clone()),
            }
        }
    }

    /// The projects of the build whose settings are in the folder `root`.
    /// `folders`: those that have a script of a project.
    pub(crate) fn projects(&self, root: &str, folders: &BTreeSet<String>) -> Projects {
        let mut all: Vec<Included> = vec![Included {
            by: ":".to_string(),
            at: Some(":".to_string()),
            around: 0,
            dir: Dir::Is(root.to_string()),
            script: None,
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
        // What it is where nothing is known but how it starts.
        let place = |dir: &Dir| match dir {
            Dir::Is(dir) => Dir::Is(below(root, dir)),
            Dir::Starts(dir) => Dir::Starts(whole(dir)),
            Dir::Either(dirs) => Dir::Either(dirs.iter().map(|dir| below(root, dir)).collect()),
        };
        let mut wide = 0;
        // Whether the name of some project is not known.
        let mut unnamed = false;
        for step in &self.steps {
            let several = !matches!(
                step,
                Step::Beside(_) | Step::Include(_) | Step::Name(..) | Step::Dir(..)
            );
            // Each of those looks at all projects or folders.
            wide += usize::from(several && !matches!(step, Step::Script(..) | Step::Unread(_)));
            if wide > MAX_WIDE {
                out.lost = true;
                break;
            }
            let path = match step {
                Step::Beside(name) => format!(":{name}"),
                Step::Include(path)
                | Step::Name(path, _)
                | Step::Dir(path, _)
                | Step::Script(path, _) => path.clone(),
                Step::Scan(folder, path) => {
                    let folder = format!("{}/", below(root, folder.trim_end_matches('/')));
                    let right_below = (folders.range(folder.clone()..))
                        .map_while(|dir| Some((dir, dir.strip_prefix(&folder)?)))
                        .filter(|(_, name)| !name.contains('/'));
                    for (dir, name) in right_below {
                        let Dir::Is(path) = rendered(path, Some(name)) else {
                            continue;
                        };
                        let path = format!(":{}", path.trim_matches(':'));
                        let is_new = !by_path.contains_key(&path);
                        let of = include(&path, &mut all, &mut by_path);
                        out.lost |= of.is_none();
                        if let Some(one) = of.and_then(|of| all.get_mut(of)) {
                            // One that is named in plain text too can be left
                            // out of the loop.
                            one.dir = match &one.dir {
                                Dir::Is(old) if !is_new => {
                                    Dir::Either(vec![dir.clone(), old.clone()])
                                }
                                Dir::Either(_) | Dir::Starts(_) if !is_new => {
                                    Dir::Starts(ALL.to_string())
                                }
                                _ => Dir::Is(dir.clone()),
                            };
                        }
                    }
                    continue;
                }
                Step::Unread(starts) => {
                    if starts != ":" && !out.unread.contains(starts) && out.unread.len() < MAX_WIDE
                    {
                        out.unread.push(starts.clone());
                    }
                    continue;
                }
                _ => {
                    out.for_several(step, &mut all, &mut by_path, &place, &mut unnamed);
                    continue;
                }
            };
            let is_new = !by_path.contains_key(&path);
            // One that is only named is included in some way that is not read.
            let Some(of) = include(&path, &mut all, &mut by_path) else {
                out.lost = true;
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
                    let at = renamed(&all, of, name.as_deref());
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
                        one.dir = match (place(dir), &one.dir) {
                            (Dir::Either(_), Dir::Starts(_)) => Dir::Starts(ALL.to_string()),
                            (Dir::Either(mut dirs), Dir::Is(old)) => {
                                dirs.push(old.clone());
                                Dir::Either(dirs)
                            }
                            (Dir::Either(mut dirs), Dir::Either(old)) => {
                                dirs.extend(old.iter().cloned());
                                Dir::Either(dirs)
                            }
                            (dir, _) => dir,
                        };
                    }
                }
                Step::Script(_, name) => {
                    if let Some(one) = all.get_mut(of) {
                        one.script = Some(name.clone());
                    }
                }
                _ => {}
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
        // Each of them is looked at for each folder.
        out.places.sort_unstable();
        out.places.dedup();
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
        let includes = |s: &Step| {
            use Step::{EachScript, Include, Script, Unread};
            matches!(s, Include(_) | Unread(_) | Script(..) | EachScript(..))
        };
        self.root.is_some() || !self.steps.iter().all(includes)
    }

    /// Something else can change every project.
    pub(crate) fn is_open(&mut self) {
        self.open();
        self.root = Some(None);
    }
}

/// How a folder starts, with what counts from that of the script put below
/// `folder`.
fn starts_from(dir: &str, folder: &str) -> String {
    match Dir::Starts(dir.to_string()).of_a_script(folder) {
        Dir::Starts(dir) | Dir::Is(dir) => dir,
        Dir::Either(_) => ALL.to_string(),
    }
}

/// The path of the project `of` with the name `name`, below the one that the
/// project around it has by now.
fn renamed(all: &[Included], of: usize, name: Option<&str>) -> Name {
    let around = all.get(of).and_then(|one| all.get(one.around))?;
    let above = around.at.as_ref()?.trim_end_matches(':');
    Some(format!("{above}:{}", name?))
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
            script: None,
        });
        above = all.len() - 1;
        by_path.insert(at.clone(), above);
    }
    Some(above)
}

impl Projects {
    /// Follow a statement that is for more than one project.
    fn for_several(
        &mut self,
        step: &Step,
        all: &mut [Included],
        by_path: &mut HashMap<String, usize>,
        place: &dyn Fn(&Dir) -> Dir,
        unnamed: &mut bool,
    ) {
        let begins = |dir: &str| match place(&Dir::Starts(dir.to_string())) {
            Dir::Starts(dir) => dir,
            Dir::Is(_) | Dir::Either(_) => ALL.to_string(),
        };
        // Those right below a project that are meant, with their names.
        let children = |all: &[Included], around: &str, meant: &Meant| -> Vec<(usize, Name)> {
            let of = by_path.get(around).copied();
            let right_below = |(i, one): &(usize, &Included)| *i > 0 && Some(one.around) == of;
            let name = |at: &Name| Some(at.as_ref()?.rsplit(':').next()?.to_string());
            let all = all.iter().enumerate().filter(right_below);
            let all = all.map(|(i, one)| (i, name(&one.at)));
            all.filter(|(_, name)| match (meant, name) {
                (Some((text, is)), Some(name)) => (name == text) == *is,
                _ => true,
            })
            .collect()
        };
        let below = |around: &str| format!("{}:", around.trim_end_matches(':'));
        match step {
            Step::Names(starts) => {
                let of = all.iter_mut().skip(1);
                of.filter(|one| one.may_start(starts))
                    .for_each(|one| one.at = None);
                by_path.retain(|path, _| path == ":" || !path.starts_with(starts.as_str()));
                self.named.push(starts.clone());
                *unnamed = true;
            }
            Step::Dirs(starts, dir) => {
                let of = all.iter_mut().skip(1);
                of.filter(|one| one.may_start(starts))
                    .for_each(|one| one.dir = Dir::Starts(begins(dir)));
                self.moved.push(starts.clone());
                self.places.push(begins(dir));
            }
            Step::AnotherName(starts) => {
                self.named.push(starts.clone());
                *unnamed = true;
            }
            Step::AnotherDir(starts, dir) => {
                self.moved.push(starts.clone());
                self.places.push(begins(dir));
            }
            Step::EachName(around, meant, name) => {
                let of = children(all, around, meant);
                let names: Vec<Name> = (of.iter())
                    .map(|(i, own)| {
                        // Of one whose name is not known it is not known
                        // whether it is meant either.
                        own.as_ref()?;
                        let name = plain_name(name, own.as_deref());
                        renamed(all, *i, name.as_deref())
                    })
                    .collect();
                let was: HashSet<usize> = of.iter().map(|(i, _)| *i).collect();
                by_path.retain(|_, i| !was.contains(i));
                for ((i, _), at) in of.into_iter().zip(names) {
                    *unnamed |= at.is_none();
                    if let Some(at) = &at {
                        by_path.insert(at.clone(), i);
                    }
                    if let Some(one) = all.get_mut(i) {
                        one.at = at;
                    }
                }
                self.named.push(below(around));
            }
            Step::EachDir(around, meant, dir) => {
                for (i, own) in children(all, around, meant) {
                    if let Some(one) = all.get_mut(i) {
                        one.dir = match (&own, meant) {
                            (None, Some(_)) => Dir::Starts(ALL.to_string()),
                            _ => place(&rendered(dir, own.as_deref())),
                        };
                    }
                }
                self.moved.push(below(around));
                let starts = match rendered(dir, None) {
                    Dir::Is(dir) | Dir::Starts(dir) => dir,
                    Dir::Either(_) => ALL.to_string(),
                };
                self.places.push(begins(&starts));
            }
            Step::EachScript(around, meant, script) => {
                for (i, own) in children(all, around, meant) {
                    let name = own.and_then(|own| plain_name(script, Some(&own)));
                    if let Some(one) = all.get_mut(i).filter(|_| name.is_some()) {
                        one.script = name;
                    }
                }
            }
            // What is applied has been put in its place.
            Step::Include(_)
            | Step::Beside(_)
            | Step::Name(..)
            | Step::Dir(..)
            | Step::Scan(..)
            | Step::Script(..)
            | Step::Unread(_)
            | Step::Apply(..) => {}
        }
    }

    /// The project whose folder is `dir`, which is `path` where nothing says
    /// otherwise.
    pub(crate) fn of(&self, dir: &str, path: &str) -> Found<'_> {
        if self.lost {
            return Found::Unknown;
        }
        match self.of_dir.get(dir) {
            // The root project is the first of them.
            Some(Some(i)) => match i.checked_sub(1).and_then(|i| self.all.get(i)) {
                Some(one) if one.at.is_some() => Found::One(one),
                _ => Found::Unknown,
            },
            Some(None) => Found::Unknown,
            None if self.places.iter().any(|starts| dir.starts_with(starts)) => Found::Unknown,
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

    /// The folders that a project can be in, and how those start where more is
    /// not known.
    pub(crate) fn folders(&self) -> (impl Iterator<Item = &str>, impl Iterator<Item = &str>) {
        let known = self.all.iter().flat_map(|one| match &one.dir {
            Dir::Is(dir) => std::slice::from_ref(dir),
            Dir::Either(dirs) => dirs,
            Dir::Starts(_) => &[],
        });
        let starts = self.places.iter().filter(|starts| *starts != ALL);
        (known.map(String::as_str), starts.map(String::as_str))
    }

    /// Whether a project at `path` can be included by a path that is not read
    /// but for its start.
    pub(crate) fn may_include(&self, path: &str) -> bool {
        self.unread.iter().any(|starts| path.starts_with(starts))
    }

    /// Whether one that these settings include can be in the folder `dir`.
    pub(crate) fn has(&self, dir: &str) -> bool {
        self.of_dir.get(dir).is_some_and(|of| *of != Some(0))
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

    /// Whether the folder of the project at `path` is known. One that no
    /// settings name is in that of its path, unless some are elsewhere.
    pub(crate) fn is_placed(&self, path: &str) -> bool {
        let one = self.of_path.get(path).and_then(|i| self.all.get(*i));
        let one = one.map(Some).or_else(|| self.included(path));
        match one {
            Some(one) => one.is_some_and(|one| matches!(one.dir, Dir::Is(_))),
            None => {
                let mut open = self.moved.iter().chain(&self.named);
                !self.lost && !open.any(|starts| path.starts_with(starts))
            }
        }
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
    use super::*;

    fn projects(settings: &str, kotlin: bool) -> Projects {
        let toks = lex(settings, kotlin, 8);
        layout(&toks, kotlin)
            .whole(&|_| None)
            .projects("", &BTreeSet::new())
    }

    /// Path and folder of each project, `?` for what is not known.
    fn all(settings: &str, kotlin: bool) -> String {
        texts(&projects(settings, kotlin))
    }

    /// Note where the projects are not those that are wanted.
    fn differ(bad: &mut Vec<String>, settings: &str, is: String, want: &str) {
        if is != want {
            bad.push(format!("{settings}\n  is   {is}\n  want {want}"));
        }
    }

    fn texts(of: &Projects) -> String {
        let texts = of.all.iter().map(|one| {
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
        let mut bad = Vec::new();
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
                "include 'a', 'b'\nrootProject.children.each { it.name = z }",
                "?@a ?@b",
            ),
            (
                "include 'a:c', 'b'\nproject(':a').children.each { it.name = z }",
                ":a@a ?@a/c :b@b",
            ),
            (
                "include 'a'\nfor (p in rootProject.children) { p.name = z }",
                "?@a",
            ),
            ("include 'a'\nrootProject.projectDir = file('x')", ":a@?"),
            // One that is not called does nothing, and one that is handed on may.
            ("include 'a'\ndef f(p) { p.name = 'z' }", ":a@a"),
            (
                "include 'a'\ndef f(p) { p.name = 'z' }\nx.each(this.&f)",
                "?@a",
            ),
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
            differ(&mut bad, settings, all(settings, false), want);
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
                "include(\"a\")\nrootProject.children.forEach { it.name = q }",
                "?@a",
            ),
            ("include(\"a\")\nmaven(name = \"x\")", ":a@a"),
            (
                "include(\"a\")\nproject(\":a\").apply { f(name = \"x\") }",
                ":a@a",
            ),
            ("include(\"a\")\nfun include(x: String) = 1", "?@?"),
        ] {
            differ(&mut bad, settings, all(settings, true), want);
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// The same of settings that apply scripts.
    fn all_with(settings: &str, kotlin: bool, applied: &[(&str, &str)]) -> String {
        let get = |path: &str| {
            let (_, text) = applied.iter().find(|(name, _)| *name == path)?;
            Some(Rc::new(layout(&lex(text, kotlin, 8), kotlin)))
        };
        let of = layout(&lex(settings, kotlin, 8), kotlin).whole(&get);
        texts(&of.projects("", &BTreeSet::new()))
    }

    /// Loops over what is written out, functions and variables. By Gradle 7.6,
    /// 8.14 and 9.2.
    #[test]
    fn settings_that_say_it_in_loops_and_functions_are_read() {
        let mut bad = Vec::new();
        for (settings, want) in [
            // Loops over a list.
            (
                "include 'x-bom'\n['a','b'].each { include \"x-$it\"; project(\":x-$it\").projectDir = file(\"mods/x-$it\") }",
                ":x-bom@x-bom :x-a@mods/x-a :x-b@mods/x-b",
            ),
            ("['a', 'b'].each { m -> include m }", ":a@a :b@b"),
            ("['a', 'b'].each { String m -> include m }", ":a@a :b@b"),
            ("(['a', 'b']).each { include it }", ":a@a :b@b"),
            ("(['a', 'b'] as Set).each { include it }", ":a@a :b@b"),
            ("for (m in ['a', 'b']) include m", ":a@a :b@b"),
            ("for (String m : ['a', 'b']) { include m }", ":a@a :b@b"),
            ("def all = ['a', 'b']\nall.each { include it }", ":a@a :b@b"),
            (
                "List<String> all = ['a', 'b']\nfor (m in all) { include m }",
                ":a@a :b@b",
            ),
            (
                "String[] all = ['a', 'b']\nfor (m in all) { include m }",
                ":a@a :b@b",
            ),
            ("'a,b'.split(',').each { include it }", ":a@a :b@b"),
            ("'a b'.tokenize().each { include it }", ":a@a :b@b"),
            ("(1..2).each { include \"m$it\" }", ":m1@m1 :m2@m2"),
            (
                "['a', 'b'].collect { \"x-$it\" }.each { include it }",
                ":x-a@x-a :x-b@x-b",
            ),
            (
                "['a', 'b'].findAll { it != 'a' }.each { include it }",
                ":b@b",
            ),
            ("(['a'] + ['b']).toList().each { include it }", ":a@a :b@b"),
            ("['a', 'b'].toSet().sort().each { include it }", ":a@a :b@b"),
            ("include(*['a', 'b'])", ":a@a :b@b"),
            ("include(['a', 'b'] as String[])", ":a@a :b@b"),
            ("def all = ['a', 'b']\ninclude all as String[]", ":a@a :b@b"),
            (
                "def all = ['a', 'b']\ninclude all.toArray(new String[0])",
                ":a@a :b@b",
            ),
            ("def all = ['a', 'b']\ninclude(*all)", ":a@a :b@b"),
            ("[].each { include it }\ninclude 'a'", ":a@a"),
            ("[:].each { include it.key }\ninclude 'a'", ":a@a"),
            // Loops over a map.
            (
                "[a: 'x/1', 'b': 'x/2'].each { k, v -> include k; project(\":$k\").projectDir = file(v) }",
                ":a@x/1 :b@x/2",
            ),
            (
                "[a: 'x/1'].each { include it.key; project(\":${it.key}\").projectDir = file(it.value) }",
                ":a@x/1",
            ),
            (
                "def of = [a: 'x/1']\nfor (e in of) { include e.key; project(':' + e.key).projectDir = file(e.value + 'n') }",
                ":a@x/1n",
            ),
            // What is done with the name.
            (
                "['a:b'].each { include it; project(\":$it\").projectDir = file(it.replace(':', '-')) }",
                ":a@a :a:b@a-b",
            ),
            ("['A'].each { include it.toLowerCase() }", ":a@a"),
            (
                "['a'].each { include(\"${it}-${it.toUpperCase()}\") }",
                ":a-A@a-A",
            ),
            (
                "['a'].each { def d = \"m/$it\"; include it; project(\":$it\").projectDir = file(d) }",
                ":a@m/a",
            ),
            // Conditions on it.
            (
                "['a', 'b'].each { include it; if (it == 'a') { project(\":$it\").projectDir = file('x') } else { project(\":$it\").projectDir = file('y') } }",
                ":a@x :b@y",
            ),
            ("['a', 'b'].each { if (it != 'a') include it }", ":b@b"),
            ("['a', 'b'].each { if (!(it == 'a')) include it }", ":b@b"),
            (
                "['xa', 'b'].each { if (it.startsWith('x')) include it }",
                ":xa@xa",
            ),
            (
                "['ax', 'b'].each { if (it.endsWith('x')) include it }",
                ":ax@ax",
            ),
            (
                "['axa', 'b'].each { if (it.contains('x')) include it }",
                ":axa@axa",
            ),
            (
                "['a', 'b', 'c'].each { if (it == 'b') return\n include it }",
                ":a@a :c@c",
            ),
            (
                "for (m in ['a', 'b', 'c']) { if (m == 'b') continue\n include m }",
                ":a@a :c@c",
            ),
            (
                "for (m in ['a', 'b', 'c']) { if (m == 'b') { continue }\n include m }",
                ":a@a :c@c",
            ),
            ("if (true) ['a', 'b'].each { include it }", ":a@a :b@b"),
            ("if (false) { include 'a' } else include 'b'", ":b@b"),
            // One loop in another, and a closure with an `it` of its own.
            (
                "['a', 'b'].each { x -> ['1', '2'].each { include \"$x$it\" } }",
                ":a1@a1 :a2@a2 :b1@b1 :b2@b2",
            ),
            (
                "['a'].each { include it; project(\":$it\").with { it.name = 'z' } }",
                ":z@a",
            ),
            // Functions.
            (
                "def mod(n, d) { include n; project(\":$n\").projectDir = file(d) }\nmod('a', 'x')\nmod 'b', 'y'",
                ":a@x :b@y",
            ),
            (
                "void mod(String n, String d = 'x') {\n include(n)\n project(\":$n\").projectDir = file(d)\n}\nmod('a')",
                ":a@x",
            ),
            (
                "def mod = { n -> include n }\nmod('a')\nmod('b')",
                ":a@a :b@b",
            ),
            (
                "def nm(p) { p.name = 'q-' + p.name }\ninclude 'a', 'b'\nnm(project(':a'))",
                ":q-a@a :b@b",
            ),
            (
                "def nm(p) { p.name = \"q-${p.name}\" }\ninclude 'a', 'b'\nif (true) nm(project(':a'))",
                ":q-a@a :b@b",
            ),
            (
                "def mod(n) { include n }\n['a', 'b'].each { mod(it) }",
                ":a@a :b@b",
            ),
            ("def none() { include 'a' }\nnone()", ":a@a"),
            // Variables.
            (
                "def n = 'a'\ninclude n\ninclude \"${n}-x\"",
                ":a@a :a-x@a-x",
            ),
            (
                "include 'a'\ndef p = project(':a')\np.projectDir = file('x')\np.name = 'z'",
                ":z@x",
            ),
            (
                "include 'a'\ndef r = rootProject\nr.children.each { it.name = 'z-' + it.name }",
                ":z-a@a",
            ),
            // Said at the end, wherever it stands.
            (
                "gradle.settingsEvaluated { project(':a').projectDir = file('x') }\ninclude 'a'",
                ":a@x",
            ),
        ] {
            differ(&mut bad, settings, all(settings, false), want);
        }
        for (settings, want) in [
            (
                "listOf(\"a\", \"b\").forEach { include(\"x-$it\") }",
                ":x-a@x-a :x-b@x-b",
            ),
            ("setOf(\"a\").forEach { m -> include(m) }", ":a@a"),
            ("arrayOf(\"a\").forEach { include(it) }", ":a@a"),
            ("for (m in listOf(\"a\", \"b\")) include(m)", ":a@a :b@b"),
            ("for (i in 1..2) { include(\"m$i\") }", ":m1@m1 :m2@m2"),
            (
                "val all: List<String> = listOf(\"a\", \"b\")\nall.forEach { include(it) }",
                ":a@a :b@b",
            ),
            (
                "val all = listOf(\"a\", \"b\")\ninclude(*all.toTypedArray())",
                ":a@a :b@b",
            ),
            ("listOf(\"a\", \"b\").forEach(::include)", ":a@a :b@b"),
            (
                "listOf(\"a\").map { \"x-$it\" }.forEach { include(it) }",
                ":x-a@x-a",
            ),
            (
                "listOf(\"a\", \"b\").filter { it == \"a\" }.forEach { include(it) }",
                ":a@a",
            ),
            (
                "mapOf(\"a\" to \"x/1\").forEach { (n, d) -> include(n); project(\":$n\").projectDir = file(d) }",
                ":a@x/1",
            ),
            (
                "for ((n, d) in mapOf(\"a\" to \"x/1\")) { include(n); project(\":$n\").projectDir = file(d) }",
                ":a@x/1",
            ),
            (
                "fun mod(n: String, d: String = \"x\") { include(n); project(\":$n\").projectDir = file(d) }\nmod(\"a\")\nmod(\"b\", d = \"y\")\nmod(d = \"z\", n = \"c\")",
                ":a@x :b@y :c@z",
            ),
            (
                "listOf(\"a\").forEach { include(it); project(\":$it\").apply { name = \"q-$it\" } }",
                ":q-a@a",
            ),
            (
                "listOf(\"p.a\").forEach { include(it.removePrefix(\"p.\")) }\nlistOf(\"b.s\").forEach { include(it.removeSuffix(\".s\")) }",
                ":a@a :b@b",
            ),
            (
                "listOf(\"x:a\").forEach { include(it.substringAfterLast(\":\")); include(it.substringBeforeLast(\":\")) }",
                ":a@a :x@x",
            ),
        ] {
            differ(&mut bad, settings, all(settings, true), want);
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// What is not written out stays open, and leaves alone what is.
    #[test]
    fn settings_that_are_not_read_leave_open_what_they_can_change() {
        let mut bad = Vec::new();
        for (settings, want) in [
            // A list that is changed, or not known.
            ("def all = ['a']\nall << 'b'\nall.each { include it }", ""),
            ("def all = ['a']\nall = x\nall.each { include it }", ""),
            ("def n = 'a'\nn += 'b'\ninclude n", ""),
            ("def n = 'a'\nn = 'b'\ninclude n", ""),
            ("['a', x].each { include it }", ":a@a"),
            ("['a', 'b'].findAll { x(it) }.each { include it }", ""),
            ("include(*x)", ""),
            // The value is another one behind the condition.
            (
                "include 'a', 'b'\n['a', 'b'].each { if (x) return\n project(\":$it\").projectDir = file('y') }",
                ":a@y? :b@y?",
            ),
            (
                "include 'a', 'b'\n['a'].each { if (x) project(\":$it\").projectDir = file('y') }",
                ":a@y|a :b@b",
            ),
            (
                "include 'a', 'b'\nx.each { project(\":$it\").projectDir = file(\"y/$it\") }",
                ":a@y? :b@y?",
            ),
            // One that is included by the same words is another one.
            (
                "include 'a', 'b'\nx.each { include it; project(\":$it\").projectDir = file(\"y/$it\") }",
                ":a@a :b@b",
            ),
            (
                "include 'a', 'b'\nx.each { include it.name; project(\":$it.name\").name = 'z' }",
                ":a@a :b@b",
            ),
            (
                "include 'a'\ninclude \"m-$x\"\nproject(\":m-$x\").projectDir = y",
                ":a@a",
            ),
            // A function that is called in itself, or handed on, or left early.
            (
                "def f(p) { p.children.each { f(it) }\n p.name = 'z' }\ninclude 'a'\nf(project(':a'))",
                "?@a",
            ),
            (
                "def f(p) { if (x) return\n p.name = 'z' }\ninclude 'a'\nf(project(':a'))",
                "?@a",
            ),
            (
                "def f(p) { p.name = 'z' }\ninclude 'a'\ndef g = f(project(':a'))",
                "?@a",
            ),
            (
                "def f(p) { p.name = 'z' }\ndef f(p, q) { p.name = q }\ninclude 'a'\nf(project(':a'))",
                "?@a",
            ),
            // Defined above of what it changes.
            (
                "def f(p) { p.projectDir = file('x') }\ninclude 'a'\nrootProject.children.each { f(it) }",
                ":a@x",
            ),
            (
                "def f(p) { p.projectDir = file('x') }\ninclude 'a'\ny.each { f(it) }",
                ":a@?",
            ),
            (
                "gradle.projectsLoaded { it.rootProject.children.each { p -> p.name = 'z' } }\ninclude 'a'",
                "?@a",
            ),
        ] {
            differ(&mut bad, settings, all(settings, false), want);
        }
        // What is open is so behind it too.
        let of = projects(
            "include 'a'\ninclude \"m-$x\"\nproject(\":m-$x\").projectDir = file(\"y/$x\")",
            false,
        );
        assert_eq!(of.of("a", ":a"), Found::One(&of.all[0]));
        assert_eq!(of.of("y/b", ":y:b"), Found::Unknown);
        assert_eq!(of.of("m-b", ":m-b"), Found::Unknown);
        assert_eq!(of.of("n", ":n"), Found::Folder);
        assert!(of.may_include(":m-b") && !of.may_include(":n"));
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// Loops over the children of a project go by the name of each. By Gradle
    /// 7.6, 8.14 and 9.2.
    #[test]
    fn each_child_gets_what_a_loop_gives_it() {
        let mut bad = Vec::new();
        for (settings, want) in [
            (
                "include 'a', 'b'\nrootProject.children.each { it.projectDir = file(\"mods/$it.name\") }",
                ":a@mods/a :b@mods/b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { p -> p.projectDir = new File(rootDir, 'm-' + p.name) }",
                ":a@m-a :b@m-b",
            ),
            (
                "include 'a', 'b'\nfor (p in rootProject.children) { p.name = \"${p.name}-x\" }",
                ":a-x@a :b-x@b",
            ),
            (
                "include 'a', 'b'\nfor (p in rootProject.children) p.name = 'x-' + p.name",
                ":x-a@a :x-b@b",
            ),
            (
                "include 'a', 'b'\nsettings.rootProject.children.each { ProjectDescriptor p -> p.setName('x-' + p.name) }",
                ":x-a@a :x-b@b",
            ),
            // Only those right below it, and what is included before.
            (
                "include 'a:b'\nrootProject.children.each { it.name = 'x-' + it.name }",
                ":x-a@a :a:b@a/b",
            ),
            (
                "include 'a:b'\nproject(':a').children.each { it.name = 'x-' + it.name }",
                ":a@a :a:x-b@a/b",
            ),
            (
                "include 'a'\nrootProject.children.each { it.name = 'x-' + it.name }\ninclude 'b'",
                ":x-a@a :b@b",
            ),
            (
                "include 'a'\nrootProject.children.each { it.name = 'x-' + it.name }\nproject(':x-a').projectDir = file('y')",
                ":x-a@y",
            ),
            (
                "include 'a'\nrootProject.children.each { project(\":$it.name\").projectDir = file('y') }",
                ":a@y?",
            ),
            // Some of them.
            (
                "include 'a', 'b'\nrootProject.children.each { if (it.name == 'a') it.projectDir = file('x') }",
                ":a@x :b@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (it.name != 'a') { it.projectDir = file('x') } }",
                ":a@a :b@x",
            ),
            (
                "include 'a', 'b'\nrootProject.children.findAll { it.name == 'a' }.each { it.name = 'z' }",
                ":z@a :b@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.findAll { p -> p.name != 'a' }.each { it.name = 'z' }",
                ":a@a :z@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.find { it.name == 'a' }.projectDir = file('x')",
                ":a@x :b@b",
            ),
            // What decides on it is not read.
            (
                "include 'a', 'b'\nrootProject.children.each { if (y) it.projectDir = file('x') }",
                ":a@x? :b@x?",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (y) return\n it.name = 'z' }",
                "?@a ?@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (y) return\n if (it.name == 'a') it.name = 'z' }",
                "?@a ?@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (it.name == 'a' && y) it.name = 'z' }",
                "?@a ?@b",
            ),
            (
                "include 'a', 'b'\nif (y) rootProject.children.each { it.name = 'z' }",
                "?@a ?@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.findAll { y }.each { it.name = 'z' }",
                "?@a ?@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { it.projectDir = file(\"m/${it.name}/$y\") }",
                ":a@m/a? :b@m/b?",
            ),
            // One whose name is not known may be meant.
            (
                "include 'a', 'b'\nproject(':a').name = y\nrootProject.children.each { if (it.name == 'z') it.projectDir = file('x') }",
                "?@? :b@b",
            ),
            (
                "include 'a', 'b'\nproject(':a').name = y\nrootProject.children.each { it.name = 'z-' + it.name }",
                "?@a :z-b@b",
            ),
        ] {
            differ(&mut bad, settings, all(settings, false), want);
        }
        for (settings, want) in [
            (
                "include(\"a\")\nrootProject.children.forEach { it.name = \"x-${it.name}\" }",
                ":x-a@a",
            ),
            (
                "include(\"a\")\nrootProject.children.forEach { p -> p.projectDir = File(rootDir, \"m/${p.name}\") }",
                ":a@m/a",
            ),
            (
                "include(\"a\", \"b\")\nrootProject.children.first { it.name == \"a\" }.name = \"z\"",
                ":z@a :b@b",
            ),
            (
                "include(\"a\", \"b\")\nrootProject.children.filter { it.name == \"a\" }.forEach { it.name = \"z\" }",
                ":z@a :b@b",
            ),
        ] {
            differ(&mut bad, settings, all(settings, true), want);
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// Scripts that settings apply are read where they are applied, and a file
    /// counts from the folder of the script. By Gradle 7.6, 8.14 and 9.2.
    #[test]
    fn a_script_that_is_applied_counts_at_its_place() {
        let mut bad = Vec::new();
        let includes = ("inc.gradle", "include 'a', 'b'");
        let moves = (
            "inc.gradle",
            "rootProject.children.each { it.projectDir = new File(rootDir, \"mods/$it.name\") }",
        );
        for (settings, applied, want) in [
            (
                "apply from: 'inc.gradle'\nrootProject.children.each { it.projectDir = file(\"mods/$it.name\") }",
                &[includes][..],
                ":a@mods/a :b@mods/b",
            ),
            (
                "include 'a'\napply from: 'inc.gradle'\ninclude 'c'",
                &[moves],
                ":a@mods/a :c@c",
            ),
            ("apply from: file('inc.gradle')", &[includes], ":a@a :b@b"),
            (
                "apply from: \"$rootDir/inc.gradle\"",
                &[includes],
                ":a@a :b@b",
            ),
            ("apply { from 'inc.gradle' }", &[includes], ":a@a :b@b"),
            ("apply(from: 'inc.gradle')", &[includes], ":a@a :b@b"),
            ("apply(from: 'inc.gradle', to: x)", &[includes], ":a@a :b@b"),
            (
                "apply from: new File(rootDir, 'inc.gradle')",
                &[includes],
                ":a@a :b@b",
            ),
            (
                "apply(from: new File(rootDir, 'inc.gradle'), to: x)",
                &[includes],
                ":a@a :b@b",
            ),
            (
                "['inc'].each { apply from: \"${it}.gradle\" }",
                &[includes],
                ":a@a :b@b",
            ),
            // The folder of the script, and that of the settings.
            (
                "apply from: 'g/i.gradle'",
                &[(
                    "g/i.gradle",
                    "include 'a', 'b', 'c'\nproject(':a').projectDir = file('x')\nproject(':b').projectDir = new File('x')\nproject(':c').projectDir = file(\"$rootDir/y\")",
                )],
                ":a@g/x :b@x :c@y",
            ),
            (
                "apply from: 'g/i.gradle'",
                &[
                    ("g/i.gradle", "apply from: 'j.gradle'"),
                    ("g/j.gradle", "include 'a'"),
                ],
                ":a@a",
            ),
            (
                "apply from: 'g/i.gradle'",
                &[(
                    "g/i.gradle",
                    "include 'a'\nrootProject.children.each { it.projectDir = file(\"x/$it.name\") }",
                )],
                ":a@g/x/a",
            ),
            // One that is not found, or that applies itself.
            (
                "include 'a'\napply from: 'no.gradle'\ninclude 'b'",
                &[includes],
                "?@? :b@b",
            ),
            (
                "include 'a'\napply from: x\ninclude 'b'",
                &[includes],
                "?@? :b@b",
            ),
            (
                "apply from: 'inc.gradle'",
                &[("inc.gradle", "include 'a'\napply from: 'inc.gradle'")],
                "?@?",
            ),
            // Under a condition.
            (
                "include 'c'\nif (x) apply from: 'inc.gradle'",
                &[includes],
                ":c@c :a@a :b@b",
            ),
            (
                "include 'a'\nif (x) { apply from: 'inc.gradle' }",
                &[moves],
                ":a@?",
            ),
            (
                "include 'a', 'b'\nif (x) { apply from: 'inc.gradle' }",
                &[(
                    "inc.gradle",
                    "include 'c'\nproject(':c').projectDir = file('x')\nproject(':a').projectDir = file('y')\nproject(':b').name = 'z'",
                )],
                ":a@y|a ?@b :c@x",
            ),
            // That is for projects, and says nothing of the settings.
            (
                "include 'a'\ngradle.allprojects { apply from: 'no.gradle' }",
                &[],
                ":a@a",
            ),
            ("include 'a'\napply plugin: 'x'", &[], ":a@a"),
        ] {
            differ(&mut bad, settings, all_with(settings, false, applied), want);
        }
        let kotlin = [(
            "inc.gradle.kts",
            "include(\"a\")\nproject(\":a\").projectDir = file(\"x\")",
        )];
        assert_eq!(
            all_with("apply(from = \"inc.gradle.kts\")", true, &kotlin),
            ":a@x"
        );
        // Its name for the root project counts too, and is not known under a
        // condition.
        let root = |settings: &str| {
            let get = |_: &str| {
                Some(Rc::new(layout(
                    &lex("rootProject.name = 'z'", false, 8),
                    false,
                )))
            };
            let of = layout(&lex(settings, false, 8), false).whole(&get);
            let of = of.projects("", &BTreeSet::new());
            (of.root.clone(), of.root_unread)
        };
        assert_eq!(root("apply from: 'x'"), (Some("z".to_string()), false));
        assert_eq!(root("if (y) apply from: 'x'"), (None, true));
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// Each folder of a folder can be a project. By Gradle 7.6, 8.14 and 9.2.
    #[test]
    fn the_folders_of_a_folder_are_projects() {
        let mut bad = Vec::new();
        let folders = ["scan/a", "scan/b", "scan/b/c", "scanned", "other"];
        let folders: BTreeSet<String> = folders.iter().map(|f| (*f).to_string()).collect();
        let of = |settings: &str, kotlin: bool| {
            let of = layout(&lex(settings, kotlin, 8), kotlin);
            of.whole(&|_| None).projects("", &folders)
        };
        for (settings, want) in [
            (
                "file('scan').eachDir { include it.name; project(\":$it.name\").projectDir = it }",
                ":a@scan/a :b@scan/b",
            ),
            (
                "file('scan').eachDir { d -> include \"x-${d.name}\"\n project(\":x-${d.name}\").projectDir = d }",
                ":x-a@scan/a :x-b@scan/b",
            ),
            (
                "new File(rootDir, 'scan').listFiles().each { include it.name; project(\":$it.name\").projectDir = it }",
                ":a@scan/a :b@scan/b",
            ),
            (
                "for (d in file('scan').listFiles()) { include d.name; project(\":$d.name\").projectDir = d }",
                ":a@scan/a :b@scan/b",
            ),
            // One that is named in plain text too.
            (
                "include 'a'\nfile('scan').eachDir { include it.name; project(\":$it.name\").projectDir = it }",
                ":a@scan/a|a :b@scan/b",
            ),
            (
                "include 'a'\nproject(':a').projectDir = y\nfile('scan').eachDir { include it.name; project(\":$it.name\").projectDir = it }",
                ":a@? :b@scan/b",
            ),
            // It is included elsewhere.
            (
                "include 'q'\nfile('scan').eachDir { project(\":$it.name\").projectDir = it }",
                ":q@scan?",
            ),
            // The name is not that of the folder.
            (
                "file('scan').eachDir { include x(it); project(\":\" + x(it)).projectDir = it }",
                "",
            ),
        ] {
            differ(&mut bad, settings, texts(&of(settings, false)), want);
        }
        let kotlin = "file(\"scan\").listFiles()!!.forEach { include(it.name); project(\":${it.name}\").projectDir = it }";
        assert_eq!(texts(&of(kotlin, true)), ":a@scan/a :b@scan/b");
        // Where others are it is known how their folders start.
        let some = of(
            "file('scan').eachDir { include x(it); project(\":\" + x(it)).projectDir = it }",
            false,
        );
        assert_eq!(some.of("scan/a", ":scan:a"), Found::Unknown);
        assert_eq!(some.of("a", ":a"), Found::Unknown);
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// What is close to a form that is followed, and says something else. Those
    /// that Gradle runs are by 7.6, 8.14 and 9.2.
    #[test]
    fn what_looks_like_a_known_form_is_told_from_it() {
        let mut bad = Vec::new();
        for (settings, want) in [
            // Loops over projects in one another.
            (
                "include 'a'\nrootProject.children.each { x { p -> it.name = 'z' } }",
                "?@a",
            ),
            (
                "include 'a', 'b'\nif (y)\n rootProject.children.each { if (it.name == 'a') { it.name = 'z' } }",
                "?@a ?@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (y)\n if (it.name == 'a') { it.name = 'z' } }",
                "?@a ?@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (it.name == 'a') { if (y) return\n it.name = 'z' } }",
                "?@a ?@b",
            ),
            (
                "include 'a'\nrootProject.children.each { it.name = 'z-' + it.parent.name }",
                "?@a",
            ),
            // The `+` in brackets is not one of the text.
            (
                "include 'a'\nproject(':a').projectDir = file('x/' + y('b') + '/../z')",
                ":a@?",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file(y('b' + 'c') + '/x')",
                ":a@?",
            ),
            ("include 'a'\nit.with { it.with { it.name = 'z' } }", "?@a"),
            (
                "include 'a'\nproject(':a').with { it.with { it.name = 'z' } }",
                ":z@a",
            ),
            ("include \"a\\$b\"", ""),
            ("include ''", ""),
            (
                "include 'a'\nproject(':a').projectDir = file('x/' + y('a', v + '../c' + w))",
                ":a@x?",
            ),
            (
                "include 'a'\nrootProject.children.each { p -> p.with { p.name = 'z' } }",
                ":z@a",
            ),
            // A closure that is kept can be run on any of them.
            (
                "include 'a'\ndef f = { name = 'z' }\nproject(':a').with(f)",
                "?@a",
            ),
            // Beside one that is not included in the loop.
            (
                "include 'a'\nx.each { project(\":$it\").projectDir = file(\"m/$it\") }",
                ":a@m?",
            ),
            // When the settings are read, and surely.
            (
                "include 'a'\nif (y) gradle.settingsEvaluated { project(':a').name = 'z' }",
                "?@a ?@a",
            ),
            (
                "if (y) { }\ngradle.settingsEvaluated { project(':a').name = 'z' }\ninclude 'a'",
                ":z@a",
            ),
            (
                "settings.gradle.projectsLoaded { it.rootProject.children.each { p -> p.name = 'z' } }\ninclude 'a'",
                "?@a",
            ),
            // Statements and classes are no functions.
            (
                "include 'a'\nif (y) { x() }\nelse if (v) { project(':a').name = 'q' }\nif (w) { x() }",
                "?@a",
            ),
            (
                "include 'a'\nnew x(y) { z { project(':a').name = 'q' } }",
                "?@a",
            ),
            ("private void mod(String n) { include n }\nmod('a')", ":a@a"),
            (
                "private static def mod(n) { project(\":$n\").name = 'z' }\ninclude 'a'\nmod('a')",
                ":z@a",
            ),
            // A script can have its own `include` and `project`.
            (
                "def include(x) { settings.include(\"m-$x\") }\ninclude 'a'",
                ":m-a@m-a",
            ),
            // Texts that only look like what is known.
            ("'a.b'.split('.').each { include it }", ""),
            ("'ab'.split('').each { include it }", ""),
            ("[\"$y\": 'x'].each { k, v -> include k }", ""),
            ("['a'].each { include 'x$it' }", ":x$it@x$it"),
            ("['ab'].each { include it.replace('a', 'b', 'c') }", ""),
            ("include 'x' + 'b'.toUpperCase()", ""),
            ("['a'].each { include \"$it.1\" }", ":a.1@a.1"),
            (
                "['a', 'b'].each { include 'return'\n if (it == 'a') return\n include it }",
                ":return@return :b@b",
            ),
            (
                "['a', 'b'].each { include 'x'; x { return }\n include it }",
                ":x@x",
            ),
            // What is given another value, or handed to something that can.
            ("['a'].each { m -> m = 'b'; include m }", ""),
            ("['a'].each { m -> m += 'b'; include m }", ""),
            ("def a = 'x'\ndef b = 'y'\nb = 'z'\ninclude a", ":x@x"),
            ("def a = 'x'\ndef b = 'y'\nb += 'z'\ninclude a", ":x@x"),
            ("def a = 'x'\ny.a = 'z'\ninclude a", ":x@x"),
            ("def all = ['a']\nx(all)\nall.each { include it }", ""),
            (
                "def all = ['a']\ndef more = all\nall.each { include it }",
                "",
            ),
            // The name is that of the function in a text alone.
            (
                "def mod(n) { include n; project(\":$n\").name = 'z' }\nmod('a')\nx '$mod'",
                ":z@a",
            ),
            (
                "def mod(n) { include n; project(\":$n\").name = 'z' }\nmod('a')\nx \"${mod(y)}\"",
                "?@a",
            ),
            ("def mod(n) { include n }\nmod('a', 'b')", ""),
            ("if (!false) include 'a'", ":a@a"),
            ("if (!(false)) include 'a'", ":a@a"),
            (
                "if (!false == y) include 'a'\nproject(':a').name = 'z'",
                ":z@a",
            ),
            ("include 'a'\nif (!y) { project(':a').name = 'z' }", "?@a"),
        ] {
            differ(&mut bad, settings, all(settings, false), want);
        }
        for (settings, want) in [
            (
                "include(\"a\")\nproject(\":a\").apply { val name = \"x\" }",
                ":a@a",
            ),
            (
                "include(\"a\")\nval name = \"x\"\nproject(\":a\").apply { name = \"y\" }",
                ":y@a",
            ),
            ("listOf(\"a\").forEach { m: String -> include(m) }", ":a@a"),
            ("mapOf(n to \"x\").forEach { (k, d) -> include(k) }", ""),
            ("listOf(\"b\").forEach(::includeFlat)", ":b@outside"),
            (
                "listOf(\"a\").forEach { m -> val m = \"b\"\n include(m) }",
                "",
            ),
            (
                "fun mod(n: String) { include(n); project(\":$n\").name = \"z\" }\nmod(\"mod\")",
                ":z@mod",
            ),
            (
                "listOf(\"a\").forEach { m -> val m: String = \"b\"\n include(m) }",
                "",
            ),
        ] {
            differ(&mut bad, settings, all(settings, true), want);
        }
        // Loops over projects are followed only so deep.
        let deep = |n: usize| {
            let (open, close) = ("rootProject.children.each {\n".repeat(n), "}".repeat(n));
            all(&format!("include 'a'\n{open} it.name = 'z' {close}"), false)
        };
        assert_eq!(
            (deep(2).as_str(), deep(MAX_APPLIED + 4).as_str()),
            (":z@a", "?@a")
        );
        // Of an inner closure it is still known that it is no root project.
        let of = projects(
            "include 'a'\nrootProject.name = 'r'\nrootProject.children.each { p -> x { p.name = 'z' } }",
            false,
        );
        assert_eq!((of.root.as_deref(), of.root_unread), (Some("r"), false));
        // Names that are not known leave open only what they can be.
        let of = projects("include 'a'\nproject(':a').name = y\ninclude 'b'", false);
        assert_eq!(of.of("c", ":c"), Found::Folder);
        let of = projects("include 'a'\nproject(':b').name = 'c'", false);
        assert_eq!(of.of("d", ":d"), Found::Folder);
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// Each token of a form counts: with another one in its place the script does
    /// not say the same any more. Listed are those that make no difference.
    #[test]
    fn each_token_of_a_form_counts() {
        let folders: BTreeSet<String> = ["scan/a".to_string()].into();
        let say = |toks: &[Tok], kotlin: bool| {
            let get = |path: &str| {
                let text = if path == "i.gradle" {
                    "include 'b'"
                } else {
                    ""
                };
                Some(Rc::new(layout(&lex(text, false, 8), false)))
            };
            let of = layout(toks, kotlin).whole(&get).projects("", &folders);
            (texts(&of), of.root.clone(), of.root_unread)
        };
        let mut bad = Vec::new();
        for (kotlin, settings, want) in [
            (false, "include 'a'\nproject(':a').name = 'z'", "include0"),
            (
                false,
                "include 'a'\nproject(':a').projectDir = file('x')",
                "include0",
            ),
            (
                false,
                "include 'a'\nproject(':a').projectDir = new File(rootDir, 'x')",
                "include0",
            ),
            (
                false,
                "include 'a'\nproject(':a').projectDir = new File(rootProject.projectDir, 'x')",
                "include0",
            ),
            (
                false,
                "include 'a'\nproject(':a').projectDir = 'x' as File",
                "include0",
            ),
            (
                false,
                "include 'a'\nproject(':a').projectDir = rootDir.resolve('x')",
                "include0",
            ),
            (false, "include 'a'\nproject(':a').setName('z')", "include0"),
            (false, "getRootProject().name = 'a'", ""),
            (false, "rootProject.name = 'a'", ""),
            (false, "settings.rootProject.name = 'a'", ".1"),
            (
                false,
                "include 'a'\nproject(':a').with { it.name = 'z' }",
                "include0 .10",
            ),
            (
                false,
                "include 'a'\nproject(':a').with { p -> p.name = 'z' }",
                "include0 .13",
            ),
            (
                false,
                "include 'a'\nwith(project(':a')) { name = 'z' }",
                "include0",
            ),
            (
                false,
                "include 'a:b'\nproject(':a').children.each { it.name = 'z-' + it.name }",
                "",
            ),
            (
                false,
                "include 'a', 'b'\nrootProject.children.each { it.name = 'z-' + it.name }",
                "",
            ),
            (
                false,
                "include 'a', 'b'\nrootProject.children.each { p -> p.name = \"z-${p.name}\" }",
                "",
            ),
            (
                false,
                "include 'a', 'b'\nfor (p in rootProject.children) { p.name = 'z-' + p.name }",
                "{12",
            ),
            (
                false,
                "include 'a', 'b'\nrootProject.children.findAll { it.name == 'a' }.each { it.name = 'z' }",
                "",
            ),
            (
                false,
                "include 'a', 'b'\nrootProject.children.findAll { q -> q.name != 'a' }.each { it.name = 'z' }",
                "",
            ),
            (
                false,
                "include 'a', 'b'\nrootProject.children.find { it.name == 'a' }.name = 'z'",
                "",
            ),
            (
                false,
                "include 'a', 'b'\nrootProject.children.each { if (it.name == 'a') { it.name = 'z' } }",
                "",
            ),
            (
                false,
                "file('scan').eachDir { include it.name; project(\":$it.name\").projectDir = it }",
                "",
            ),
            (
                false,
                "for (d in file('scan').listFiles()) { include d.name; project(\":$d.name\").projectDir = d }",
                ".8 (10",
            ),
            (
                false,
                "new File(rootDir, 'scan').listFiles().each { d -> include d.name; project(\":$d.name\").projectDir = d }",
                "new0 each12",
            ),
            (false, "apply from: 'i.gradle'", ""),
            (false, "apply(from: 'i.gradle')", ""),
            (false, "apply { from('i.gradle') }", "{1"),
            (false, "apply from: file('i.gradle')", ""),
            (false, "['a', 'b'].each { include it }", ""),
            (false, "['a', 'b'].each { m -> include m }", ""),
            (false, "(['a', 'b'] as Set).each { include it }", "Set7"),
            (false, "include(['a', 'b'] as String[])", "String8"),
            (false, "include(*['a', 'b'])", ""),
            (false, "includeFlat(*['a', 'b'])", ""),
            (false, "for (m in ['a', 'b']) { include m }", "{10"),
            (false, "for (m in ['a', 'b']) include m", ""),
            (false, "'a,b'.split(',').each { include it }", ""),
            (false, "'a b'.tokenize().each { include it }", ""),
            (false, "(1..2).each { include \"m$it\" }", ""),
            (
                false,
                "['a', 'b'].collect { 'x' + it }.each { include it }",
                "",
            ),
            (
                false,
                "['a', 'b'].findAll { it == 'a' }.each { include it }",
                "b3",
            ),
            (false, "(['a'] + ['b']).toList().each { include it }", ""),
            (
                false,
                "[a: 'x'].each { k, v -> include k; project(\":$k\").projectDir = file(v) }",
                "include13 k14 ;15",
            ),
            (
                false,
                "[a: 'x'].each { include it.key; project(\":${it.key}\").projectDir = file(it.value) }",
                "include8 it9 .10 key11 ;12",
            ),
            (false, "['a:b'].each { include it.replace(':', '-') }", ""),
            (false, "['A'].each { include it.toLowerCase() }", ""),
            (false, "['a', 'b'].each { if (it == 'a') include it }", "b3"),
            (
                false,
                "['a', 'b'].each { if (it != 'a') { include it } }",
                "{15",
            ),
            (
                false,
                "['a', 'b'].each { if (!(it == 'a')) include it }",
                "",
            ),
            (
                false,
                "['a', 'b'].each { if (it.startsWith('a')) include it else include it + 'x' }",
                "b3 include17 it18 else19",
            ),
            (
                false,
                "['a', 'b'].each { if (it == 'a') return\n include it }",
                "",
            ),
            (
                false,
                "def f(n, d = 'x') { include n; project(\":$n\").projectDir = file(d) }\nf('a')\nf('b', 'y')",
                "def0 include10 n11 ;12",
            ),
            (false, "def f = { n -> include n }\nf('a')", "def0"),
            (false, "def n = 'a'\ninclude n", ""),
            (false, "def all = ['a', 'b']\nall.each { include it }", ""),
            (false, "def all = ['a', 'b']\ninclude(*all)", ""),
            (
                false,
                "def all = ['a', 'b']\nfor (m in all) { include m }",
                "{14",
            ),
            (
                false,
                "include 'a'\ndef p = project(':a')\np.name = 'z'",
                "include0",
            ),
            (
                false,
                "gradle.settingsEvaluated { project(':a').name = 'z' }\ninclude 'a'",
                "include13",
            ),
            (true, "listOf(\"a\", \"b\").forEach { include(it) }", ""),
            (true, "listOf(\"a\", \"b\").forEach(::include)", ""),
            (
                true,
                "listOf(\"p.a\").forEach { include(it.removePrefix(\"p.\")) }",
                "",
            ),
            (
                true,
                "mapOf(\"a\" to \"x\").forEach { (n, d) -> include(n); project(\":$n\").projectDir = file(d) }",
                "include16 (17 n18 ;20",
            ),
            (
                true,
                "for ((n, d) in mapOf(\"a\" to \"x\")) { include(n); project(\":$n\").projectDir = file(d) }",
                ",4 include16 (17 n18 ;20",
            ),
            (
                true,
                "fun f(n: String, d: String = \"x\") { include(n); project(\":$n\").projectDir = file(d) }\nf(\"a\")\nf(d = \"y\", n = \"b\")",
                "fun0 String5 String9 include14 (15 n16 ;18",
            ),
            (
                true,
                "val all: List<String> = listOf(\"a\", \"b\")\nall.forEach { include(it) }",
                "List3 <4 String5 >6",
            ),
            (
                true,
                "val all = listOf(\"a\", \"b\")\ninclude(*all.toTypedArray())",
                "",
            ),
            (
                true,
                "include(\"a\")\nproject(\":a\")!!.name = \"z\"",
                "include0 (1 )3",
            ),
            (true, "apply(from = \"i.gradle\")", ""),
        ] {
            let toks = lex(settings, kotlin, 8);
            let is = say(&toks, kotlin);
            let mut same = Vec::new();
            for (k, t) in toks.iter().enumerate() {
                let mut toks = toks.clone();
                let text = if t.kind == Kind::Punct { "%" } else { "zz" };
                toks[k] = Tok {
                    text: text.to_string(),
                    interp: false,
                    ..t.clone()
                };
                if say(&toks, kotlin) == is {
                    same.push(format!("{}{k}", t.text));
                }
            }
            differ(&mut bad, settings, same.join(" "), want);
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// The script of a project can have another name. By Gradle 7.6, 8.14 and
    /// 9.2.
    #[test]
    fn settings_name_the_script_of_a_project() {
        let mut bad = Vec::new();
        let scripts = |settings: &str| {
            let of = projects(settings, false).all;
            let of = of.iter().map(|one| one.script.clone().unwrap_or_default());
            of.collect::<Vec<_>>().join(" ")
        };
        for (settings, want) in [
            (
                "include 'a', 'b'\nproject(':a').buildFileName = 'x.gradle'",
                "x.gradle ",
            ),
            (
                "include 'a', 'b'\nproject(':a').setBuildFileName('x.gradle')",
                "x.gradle ",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { it.buildFileName = \"${it.name}.gradle\" }",
                "a.gradle b.gradle",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { if (it.name == 'a') it.buildFileName = 'x.gradle' }",
                "x.gradle ",
            ),
            (
                "include 'a'\nif (x) project(':a').buildFileName = 'x.gradle'",
                "",
            ),
            ("include 'a'\nproject(':a').buildFileName = x", ""),
        ] {
            differ(&mut bad, settings, scripts(settings), want);
        }
        assert!(
            !layout(
                &lex("include 'a'\nproject(':a').buildFileName = 'x'", false, 8),
                false
            )
            .changes()
        );
        assert!(bad.is_empty(), "{}", bad.join("\n"));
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
            // One that is named in plain text stays known.
            ("include 'a', 'b'\nproject(':b').projectDir = x", "a", ":a"),
            ("include 'a', 'b'\nproject(':b').projectDir = x", "c", "?"),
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
        let of = projects(&"include 'a'\n".repeat(MAX_INCLUDED + 10), false);
        assert_eq!(of.of("a", ":a"), Found::One(&of.all[0]));
        // What is written out has an end too, and so has what is applied.
        let row = |n: usize| {
            let names: Vec<String> = (0..n).map(|i| format!("'a{i}'")).collect();
            format!("[{}]", names.join(", "))
        };
        let loops = format!(
            "{0}.each {{ x -> {0}.each {{ include \"$x-$it\" }} }}",
            row(600)
        );
        assert!(projects(&loops, false).all.is_empty());
        let applied = |settings: &str, script: &str| {
            let get = |_: &str| Some(Rc::new(layout(&lex(script, false, 8), false)));
            let of = layout(&lex(settings, false, 8), false).whole(&get);
            let of = of.projects("", &BTreeSet::new());
            of.of("a", ":a") == Found::Unknown
        };
        let twice = |n: usize| "apply from: 'x'\n".repeat(n);
        assert!(!applied(&twice(3), "include 'a'"));
        assert!(applied(&twice(MAX_READ + 1), "include 'a'"));
        let long = "include 'a'\n".repeat(MAX_STEPS / 100);
        assert!(!applied(&twice(50), &long) && applied(&twice(110), &long));
        // Brackets and closures in one another.
        let deep = format!("{}'a'{}", "(".repeat(5000), ")".repeat(5000));
        let _ = all(&deep, false);
        let deep = format!(
            "['a'].each {{ m -> {}include m{} }}",
            "x { y -> ".repeat(100),
            "}".repeat(100)
        );
        assert_eq!(all(&deep, false), "");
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
